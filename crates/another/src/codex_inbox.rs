//! A content-free request file for the authenticated Codex actor.
use std::io::Write;
use std::path::{Path, PathBuf};

use another_core::{ActorProof, RegisteredActor, Store};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use serde_json::json;

use crate::native_patch::{make_private, private_directory, read_file, CodexPatch};

pub(crate) const DIRECTORY: &str = "native-codex-inbox";
const IDLE: &str = "{\"op\":\"idle\"}\n";

pub(crate) fn enable(store: &Store, home: &Path) -> Result<String> {
    ensure!(cfg!(unix), "native Codex inbox requires Unix");
    private_directory(home)?;
    make_private(&home.join(DIRECTORY))?;
    Ok(store.enable_codex_inbox()?)
}

fn directory(home: &Path, generation: &str, proof: &ActorProof, create: bool) -> Result<PathBuf> {
    ensure!(valid_generation(generation), "invalid inbox generation");
    ensure!(
        !proof.actor_id.is_empty()
            && proof
                .actor_id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
            && proof.session_epoch > 0,
        "invalid inbox actor"
    );
    private_directory(home)?;
    let root = home.canonicalize()?.join(DIRECTORY);
    private_directory(&root)?;
    let gen_dir = root.join(generation);
    let dir = gen_dir.join(format!("{}-{}", proof.actor_id, proof.session_epoch));
    for path in [&gen_dir, &dir] {
        if create {
            make_private(path)?;
        } else {
            private_directory(path)?;
        }
    }
    Ok(dir)
}

fn valid_generation(generation: &str) -> bool {
    generation.len() == 32
        && generation
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Idle {},
    Inbox { attempt: String },
    Ready { attempt: String, generation: String },
}

impl Request {
    fn attempt(&self) -> Option<&str> {
        match self {
            Self::Idle {} => None,
            Self::Inbox { attempt } | Self::Ready { attempt, .. } => Some(attempt),
        }
    }
}

fn request(line: &str) -> Result<Request> {
    let body = line
        .strip_suffix('\n')
        .context("inbox request needs one complete line")?;
    ensure!(
        line.len() <= 256 && !body.contains(['\n', '\r']),
        "invalid inbox request line"
    );
    let parsed: Request = serde_json::from_str(body)?;
    if let Some(attempt) = parsed.attempt() {
        ensure!(
            (1..=64).contains(&attempt.len())
                && attempt
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "invalid inbox attempt"
        );
    }
    if let Request::Ready { generation, .. } = &parsed {
        ensure!(valid_generation(generation), "invalid ready generation");
    }
    Ok(parsed)
}

pub(crate) fn setup(store: &Store, home: &Path, actor: &RegisteredActor) -> Result<Option<String>> {
    if !cfg!(unix) {
        return Ok(None);
    }
    let Some(generation) = store.codex_inbox_generation()? else {
        return Ok(None);
    };
    let dir = directory(home, &generation, &actor.proof, true)?;
    let path = dir.join("request.json");
    if std::fs::symlink_metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(IDLE.as_bytes())?;
        match file.persist_noclobber(&path) {
            Ok(_) => (),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.error.into()),
        }
    }
    let line = String::from_utf8(read_file(&path)?)?;
    request(&line)?;
    let info =
        json!({"agent":actor.actor.name,"request_path":path,"current":line.trim_end_matches('\n')});
    let mut setup = format!(
        "Another inbox setup. To read your unread mail, use apply_patch to update just request_path. Replace its entire current line with {{\"op\":\"inbox\",\"attempt\":\"YOUR_FRESH_ID\"}} using a fresh alphanumeric ID. Your mail arrives in the tool response.\n{info}"
    );
    if let Some(ready_generation) = store
        .codex_native_ready_grant()
        .ok()
        .flatten()
        .map(|grant| grant.generation)
    {
        setup.push_str(&format!(
            "\nTo explicitly discover ready work, use apply_patch on the same request_path with {{\"op\":\"ready\",\"attempt\":\"YOUR_FRESH_ID\",\"generation\":\"{ready_generation}\"}}. Use a fresh alphanumeric ID. The response contains only scoped ready-work summaries."
        ));
    }
    Ok(Some(setup))
}

enum Target {
    Inbox,
    Ready { generation: String },
}

pub(crate) struct ReadCall<'a> {
    patch: CodexPatch<'a>,
    inbox_generation: String,
    target: Target,
    pub admission: String,
    call: &'a str,
}

pub(crate) fn admission_id(call: &str, patch: CodexPatch<'_>) -> Result<String> {
    let hash =
        another_core::crypto::sha256_hex(&serde_json::to_vec(&(call, patch.path, patch.raw))?);
    let prefix = if matches!(request(patch.content), Ok(Request::Ready { .. })) {
        "ready-patch"
    } else {
        "inbox-patch"
    };
    Ok(format!("{prefix}/{hash}"))
}

fn reuses_attempt(previous: &Request, next: &Request) -> bool {
    previous.attempt().is_some() && previous.attempt() == next.attempt()
}

impl<'a> ReadCall<'a> {
    pub fn recognize(
        store: &Store,
        home: &Path,
        proof: &ActorProof,
        patch: Option<CodexPatch<'a>>,
        call: Option<&'a str>,
    ) -> Result<Option<Self>> {
        let (Some(patch), Some(call)) = (patch, call) else {
            return Ok(None);
        };
        if !Path::new(patch.path).ends_with("request.json") {
            return Ok(None);
        }
        let Some(previous) = patch.previous else {
            return Ok(None);
        };
        let (Ok(old), Ok(new)) = (request(previous), request(patch.content)) else {
            return Ok(None);
        };
        if new.attempt().is_none() {
            return Ok(None);
        }
        if reuses_attempt(&old, &new) {
            return Ok(None);
        }
        let target = match new {
            Request::Inbox { .. } => Target::Inbox,
            Request::Ready { generation, .. } => {
                let Some(grant) = store.codex_native_ready_grant()? else {
                    return Ok(None);
                };
                if grant.generation != generation {
                    return Ok(None);
                }
                Target::Ready { generation }
            }
            Request::Idle {} => return Ok(None),
        };
        let Some(inbox_generation) = store.codex_inbox_generation()? else {
            return Ok(None);
        };
        let Ok(dir) = directory(home, &inbox_generation, proof, false) else {
            return Ok(None);
        };
        if dir.join("request.json").to_str() != Some(patch.path) {
            return Ok(None);
        }
        Ok(Some(Self {
            patch,
            inbox_generation,
            target,
            admission: admission_id(call, patch)?,
            call,
        }))
    }

    pub fn pre(&self, store: &Store, proof: &ActorProof, targets: &[String]) -> Result<()> {
        ensure!(
            targets == [self.patch.path]
                && Some(read_file(Path::new(self.patch.path))?.as_slice())
                    == self.patch.previous.map(str::as_bytes),
            "inbox edit must match current request"
        );
        match &self.target {
            Target::Inbox => store.begin_codex_inbox_edit(
                proof,
                &self.inbox_generation,
                self.call,
                &self.admission,
                self.patch.path,
            )?,
            Target::Ready { generation } => store.begin_codex_ready_edit(
                proof,
                &self.inbox_generation,
                generation,
                self.call,
                &self.admission,
                self.patch.path,
            )?,
        };
        Ok(())
    }

    pub fn confirmed(&self, raw: &serde_json::Value) -> bool {
        self.patch.confirmed(self.call, raw)
            && read_file(Path::new(self.patch.path))
                .is_ok_and(|bytes| bytes == self.patch.content.as_bytes())
    }

    pub fn post(&self, store: &Store, proof: &ActorProof) -> Result<Option<String>> {
        match &self.target {
            Target::Inbox => store
                .consume_codex_inbox(
                    proof,
                    &self.inbox_generation,
                    self.call,
                    &self.admission,
                    self.patch.path,
                )?
                .map(crate::native_inbox::page)
                .transpose(),
            Target::Ready { generation } => store
                .consume_codex_ready(
                    proof,
                    &self.inbox_generation,
                    generation,
                    self.call,
                    &self.admission,
                    self.patch.path,
                )?
                .map(|(scope, rows)| crate::native_ready::page(scope, rows))
                .transpose(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GENERATION: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn ready_request_requires_lowercase_generation_and_valid_attempt() {
        let ready = format!(
            "{{\"op\":\"ready\",\"attempt\":\"attempt-2\",\"generation\":\"{GENERATION}\"}}\n"
        );
        assert!(matches!(request(&ready), Ok(Request::Ready { .. })));
        assert!(request(&ready.replace(GENERATION, "0123456789ABCDEF0123456789ABCDEF")).is_err());
        assert!(request(&ready.replace(GENERATION, "0123456789abcdef")).is_err());
        assert!(request(&ready.replace("attempt-2", "")).is_err());
        assert!(request(&ready.replace("attempt-2", &"a".repeat(65))).is_err());
    }

    #[test]
    fn ready_request_rejects_extra_duplicate_and_multiline_fields() {
        let ready =
            format!("{{\"op\":\"ready\",\"attempt\":\"a1\",\"generation\":\"{GENERATION}\"}}\n");
        let extra = format!(
            "{{\"op\":\"ready\",\"attempt\":\"a1\",\"generation\":\"{GENERATION}\",\"scope\":\"M6\"}}\n"
        );
        let duplicate = format!(
            "{{\"op\":\"ready\",\"attempt\":\"a1\",\"attempt\":\"a2\",\"generation\":\"{GENERATION}\"}}\n"
        );
        assert!(request(&extra).is_err());
        assert!(request(&duplicate).is_err());
        assert!(request(&(ready + "{}\n")).is_err());
    }

    #[test]
    fn attempt_reuse_is_rejected_across_inbox_and_ready_requests() {
        let inbox = request("{\"op\":\"inbox\",\"attempt\":\"same\"}\n").unwrap();
        let ready = request(&format!(
            "{{\"op\":\"ready\",\"attempt\":\"same\",\"generation\":\"{GENERATION}\"}}\n"
        ))
        .unwrap();
        assert!(reuses_attempt(&inbox, &ready));
        assert!(reuses_attempt(&ready, &inbox));
        let next_ready = request(&format!(
            "{{\"op\":\"ready\",\"attempt\":\"next\",\"generation\":\"{GENERATION}\"}}\n"
        ))
        .unwrap();
        assert!(!reuses_attempt(&ready, &next_ready));
    }

    #[test]
    fn admission_namespace_tracks_the_new_request_operation() {
        let ready_line =
            format!("{{\"op\":\"ready\",\"attempt\":\"a1\",\"generation\":\"{GENERATION}\"}}\n");
        let ready = CodexPatch {
            path: "/home/native-codex-inbox/request.json",
            previous: None,
            content: &ready_line,
            raw: "native-ready-patch",
        };
        let hash = another_core::crypto::sha256_hex(
            &serde_json::to_vec(&("call-1", ready.path, ready.raw)).unwrap(),
        );
        assert_eq!(
            admission_id("call-1", ready).unwrap(),
            format!("ready-patch/{hash}")
        );

        let inbox = CodexPatch {
            content: "{\"op\":\"inbox\",\"attempt\":\"a1\"}\n",
            ..ready
        };
        assert!(admission_id("call-1", inbox)
            .unwrap()
            .starts_with("inbox-patch/"));
    }
}
