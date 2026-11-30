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
    ensure!(
        generation.len() == 32 && generation.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid inbox generation"
    );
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

#[derive(Deserialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Idle {},
    Inbox { attempt: String },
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
    if let Request::Inbox { attempt } = &parsed {
        ensure!(
            (1..=64).contains(&attempt.len())
                && attempt
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-'),
            "invalid inbox attempt"
        );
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
    Ok(Some(format!("Another inbox setup. To read your unread mail, use apply_patch to update just request_path. Replace its entire current line with {{\"op\":\"inbox\",\"attempt\":\"YOUR_FRESH_ID\"}} using a fresh alphanumeric ID. Your mail arrives in the tool response.\n{info}")))
}

pub(crate) struct ReadCall<'a> {
    patch: CodexPatch<'a>,
    generation: String,
    pub admission: String,
    call: &'a str,
}

pub(crate) fn admission_id(call: &str, patch: CodexPatch<'_>) -> Result<String> {
    let hash =
        another_core::crypto::sha256_hex(&serde_json::to_vec(&(call, patch.path, patch.raw))?);
    Ok(format!("inbox-patch/{hash}"))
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
        let (Ok(old), Ok(Request::Inbox { attempt })) = (request(previous), request(patch.content))
        else {
            return Ok(None);
        };
        if matches!(old, Request::Inbox {attempt: prior} if prior == attempt) {
            return Ok(None);
        }
        let Some(generation) = store.codex_inbox_generation()? else {
            return Ok(None);
        };
        let Ok(dir) = directory(home, &generation, proof, false) else {
            return Ok(None);
        };
        if dir.join("request.json").to_str() != Some(patch.path) {
            return Ok(None);
        }
        Ok(Some(Self {
            patch,
            generation,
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
        store.begin_codex_inbox_edit(
            proof,
            &self.generation,
            self.call,
            &self.admission,
            self.patch.path,
        )?;
        Ok(())
    }

    pub fn confirmed(&self, raw: &serde_json::Value) -> bool {
        self.patch.confirmed(self.call, raw)
            && read_file(Path::new(self.patch.path))
                .is_ok_and(|bytes| bytes == self.patch.content.as_bytes())
    }

    pub fn post(&self, store: &Store, proof: &ActorProof) -> Result<Option<String>> {
        store
            .consume_codex_inbox(
                proof,
                &self.generation,
                self.call,
                &self.admission,
                self.patch.path,
            )?
            .map(crate::native_inbox::page)
            .transpose()
    }
}
