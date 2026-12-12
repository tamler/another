//! Optional, local-only inputs to the daemon's alert dispatcher.
mod github;
mod receipts;

use another_core::alerts::{AlertStore, Observation, ALERTS_DIR};
use another_core::Store;
use serde::Deserialize;
use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Config {
    lane_roots: Vec<PathBuf>,
    repositories: Vec<String>,
}

pub(crate) fn load(home: &Path) -> Result<Option<Config>, &'static str> {
    let path = home.join(ALERTS_DIR).join("sources.json");
    let metadata = match path.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("cannot inspect sources.json"),
        Ok(m) => m,
    };
    const MAX: u64 = 64 * 1024;
    if !metadata.is_file() || metadata.len() > MAX {
        return Err("sources.json must be a regular file of at most 64 KiB");
    }
    let mut bytes = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(MAX + 1).read_to_end(&mut bytes))
        .map_err(|_| "cannot read sources.json")?;
    if bytes.len() as u64 > MAX {
        return Err("sources.json exceeds 64 KiB");
    }
    let mut config: Config = serde_json::from_slice(&bytes).map_err(|_| "invalid sources.json")?;
    for root in &mut config.lane_roots {
        if !root.is_absolute() || !root.is_dir() || root.is_symlink() {
            return Err("lane_roots must contain absolute directories without symlinks");
        }
        *root = root
            .canonicalize()
            .map_err(|_| "cannot resolve a lane root")?;
    }
    for repo in &mut config.repositories {
        let valid = |s: &str| {
            (1..=100).contains(&s.len())
                && !s.starts_with('-')
                && !matches!(s, "." | "..")
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
        };
        if !repo
            .split_once('/')
            .is_some_and(|(owner, name)| valid(owner) && valid(name))
        {
            return Err("repositories must use OWNER/REPO");
        }
        repo.make_ascii_lowercase();
    }
    config.repositories.sort();
    config.repositories.dedup();
    config.lane_roots.sort();
    config.lane_roots.dedup();
    Ok(Some(config))
}

#[derive(Default)]
pub(crate) struct Sources {
    lanes: BTreeMap<PathBuf, receipts::State>,
    github: Option<tokio::task::JoinHandle<()>>,
}

impl Sources {
    pub fn poll(&mut self, store: &Store, home: &Path) {
        let config = match load(home) {
            Ok(Some(config)) => config,
            Ok(None) => {
                self.lanes.clear();
                return;
            }
            Err(problem) => {
                self.lanes.clear();
                tracing::warn!(problem, "alert sources disabled");
                return;
            }
        };
        self.lanes
            .retain(|root, _| config.lane_roots.contains(root));
        let mut samples = Vec::new();
        for root in config.lane_roots {
            let state = self.lanes.entry(root.clone()).or_default();
            samples.extend(receipts::poll(&root, state));
        }
        if !samples.is_empty()
            && AlertStore::open(home)
                .and_then(|db| db.observe(store, samples))
                .is_err()
        {
            // Retry stable samples after a failed transaction.
            self.lanes.clear();
            tracing::warn!("could not record lane observations");
        }
        if config.repositories.is_empty()
            || self.github.as_ref().is_some_and(|job| !job.is_finished())
        {
            return;
        }
        let store = store.clone();
        let home = home.to_owned();
        self.github = Some(tokio::task::spawn_blocking(move || {
            for repo in config.repositories {
                if poll_repo(&store, &home, &repo).is_err() {
                    tracing::warn!("cannot read or save the GitHub source checkpoint");
                }
            }
        }));
    }
}

fn poll_repo(store: &Store, home: &Path, repo: &str) -> anyhow::Result<()> {
    let db = AlertStore::open(home)?;
    let saved = db.github_state(repo)?;
    let mut state = saved
        .as_deref()
        .map(serde_json::from_str)
        .transpose()?
        .unwrap_or_default();
    let samples = github::poll(repo, store.now(), &mut state);
    db.observe(store, samples)?;
    let next = serde_json::to_string(&state)?;
    if saved.as_deref() != Some(&next) {
        db.save_github_state(repo, &next)?;
    }
    Ok(())
}
