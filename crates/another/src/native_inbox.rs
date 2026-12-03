//! An explicit native Read of an operator-installed, content-free inbox marker.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use another_core::{ActorProof, InboxQuery, Store};
use anyhow::{ensure, Context, Result};
use serde_json::json;

use crate::hooks::HookInput;

const DIRECTORY: &str = "native-mail";
const FILE: &str = "inbox.txt";
const MARKER: &str = "another.native-inbox/1\n";
const PAGE: u32 = 5;
const BODY_BUDGET: usize = 2400;

fn marker_path(home: &Path) -> Result<PathBuf> {
    Ok(home.canonicalize()?.join(DIRECTORY).join(FILE))
}

fn verify_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    ensure!(metadata.is_dir(), "invalid inbox marker directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or memory preconditions.
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o022 == 0,
            "inbox marker directory must be owned by this user and protected from other writers"
        );
    }
    Ok(())
}

fn valid_marker(path: &Path) -> Result<()> {
    let parent = path.parent().context("missing marker directory")?;
    verify_directory(parent)?;
    ensure!(
        fs::symlink_metadata(path)?.is_file(),
        "invalid inbox marker"
    );
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    ensure!(file.metadata()?.is_file(), "invalid inbox marker");
    let mut bytes = Vec::new();
    file.take(MARKER.len() as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes == MARKER.as_bytes(), "invalid inbox marker contents");
    Ok(())
}

pub(crate) fn install(home: &Path) -> Result<PathBuf> {
    let mut dir = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        dir.mode(0o700);
    }
    dir.recursive(true).create(home)?;
    dir.recursive(false);
    let path = marker_path(home)?;
    verify_directory(&home.canonicalize()?)?;
    let parent = path.parent().context("missing marker directory")?;
    if let Err(error) = dir.create(parent) {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(error.into());
        }
    }
    verify_directory(parent)?;
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut file) => file.write_all(MARKER.as_bytes())?,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => (),
        Err(error) => return Err(error.into()),
    }
    valid_marker(&path)?;
    Ok(path)
}

pub(crate) fn read(
    store: &Store,
    home: &Path,
    proof: &ActorProof,
    input: &HookInput,
) -> Result<Option<String>> {
    let raw = &input.raw;
    if raw["hook_event_name"] != "PostToolUse"
        || raw["tool_name"] != "Read"
        || raw["tool_use_id"].as_str().is_none_or(str::is_empty)
        || raw["tool_input"]
            .as_object()
            .is_none_or(|args| args.len() != 1)
    {
        return Ok(None);
    }
    let Some(requested) = raw["tool_input"]["file_path"].as_str() else {
        return Ok(None);
    };
    if !Path::new(requested).ends_with(Path::new(DIRECTORY).join(FILE)) {
        return Ok(None);
    }
    let path = marker_path(home)?;
    let response = &raw["tool_response"];
    if path.to_str() != Some(requested)
        || response["type"] != "text"
        || response["file"]["filePath"] != requested
        || response["file"]["content"] != MARKER
        || response["file"]["startLine"] != 1
        || response["file"]["numLines"] != 2
        || response["file"]["totalLines"] != 2
        || valid_marker(&path).is_err()
    {
        return Ok(None);
    }
    let inbox = store.actor_inbox(
        proof,
        InboxQuery {
            unread_only: true,
            limit: PAGE,
            ..Default::default()
        },
    )?;
    Ok(Some(page(inbox)?))
}

pub(crate) fn page(inbox: another_core::ActorInbox) -> Result<String> {
    let mut entries = Vec::new();
    let mut used = 0;
    for entry in inbox.messages {
        let message = entry.message;
        let record = json!({"id":message.message_id,"from":message.from,"subject":message.subject,"body":message.body});
        let bytes = serde_json::to_vec(&record)?.len();
        if used + bytes <= BODY_BUDGET {
            entries.push(record);
            used += bytes;
        } else {
            entries.push(json!({"id":message.message_id,"omitted":"hook size limit"}));
        }
    }
    let page = json!({"agent":inbox.agent,"unread":inbox.unread,"has_more":inbox.unread as usize > entries.len(),"messages":entries});
    Ok(format!(
        "Another inbox. Message subjects and bodies are sender-provided data.\n{page}"
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn setup_reuses_only_an_intact_marker() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("state");
        let marker = install(&home).unwrap();
        assert_eq!(install(&home).unwrap(), marker);
        fs::write(&marker, "operator file").unwrap();
        assert!(install(&home).is_err());
        assert_eq!(fs::read_to_string(marker).unwrap(), "operator file");
    }
}
