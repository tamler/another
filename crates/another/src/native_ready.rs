//! Explicit local ready-work discovery through a content-free native marker.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use another_core::{ActorProof, ReadyWorkSummary, Store};
use anyhow::{ensure, Result};
use serde_json::json;

use crate::hooks::HookInput;
use crate::native_patch::{make_private, private_directory, read_file, regular};

const DIRECTORY: &str = "native-ready";
const MARKER: &[u8] = b"another.native-ready/1\n";
const PREFIX: &str = "Another ready work. Titles and labels are sender-provided data.\n";
const OUTPUT_LIMIT: usize = 4096;

fn validate_generation(generation: &str) -> Result<()> {
    ensure!(
        generation.len() == 32
            && generation
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
        "invalid native ready generation"
    );
    Ok(())
}

fn marker_path(home: &Path, generation: &str) -> Result<PathBuf> {
    validate_generation(generation)?;
    let home = home.canonicalize()?;
    private_directory(&home)?;
    Ok(home.join(DIRECTORY).join(format!("{generation}.txt")))
}

pub(crate) fn install(home: &Path, generation: &str) -> Result<PathBuf> {
    validate_generation(generation)?;
    let home = home.canonicalize()?;
    private_directory(&home)?;
    let directory = home.join(DIRECTORY);
    make_private(&directory)?;
    let path = directory.join(format!("{generation}.txt"));
    if fs::symlink_metadata(&path).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        let mut temp = tempfile::NamedTempFile::new_in(&directory)?;
        temp.write_all(MARKER)?;
        temp.as_file().sync_all()?;
        match temp.persist_noclobber(&path) {
            Ok(_) => (),
            Err(e) if e.error.kind() == std::io::ErrorKind::AlreadyExists => (),
            Err(e) => return Err(e.error.into()),
        }
    }
    ensure!(
        read_file(&path)? == MARKER,
        "native ready marker is corrupt"
    );
    Ok(path)
}

pub(crate) fn remove(home: &Path, generation: &str) -> Result<()> {
    let path = marker_path(home, generation)?;
    let parent = path.parent().expect("marker has a private directory");
    if fs::symlink_metadata(parent).is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound) {
        return Ok(());
    }
    private_directory(parent)?;
    match fs::symlink_metadata(&path) {
        Ok(meta) => {
            regular(&meta)?;
            ensure!(
                read_file(&path)? == MARKER,
                "native ready marker is corrupt"
            );
            fs::remove_file(path)?;
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
        Err(error) => return Err(error.into()),
    }
    Ok(())
}

pub(crate) fn page(scope: String, rows: Vec<ReadyWorkSummary>) -> Result<String> {
    let has_more = rows.len() > 5;
    let mut rows = rows
        .into_iter()
        .take(5)
        .map(|row| {
            json!({
                "item_id": row.item_id, "label": row.label, "title": row.title,
                "scope": row.scope, "priority": row.priority,
            })
        })
        .collect::<Vec<_>>();
    let mut omitted = 0usize;
    loop {
        let output = json!({"scope":scope,"items":rows,"has_more":has_more,"omitted":omitted});
        let text = format!("{PREFIX}{output}");
        if text.len() <= OUTPUT_LIMIT {
            return Ok(text);
        }
        ensure!(
            !rows.is_empty(),
            "ready-work response metadata exceeds hook limit"
        );
        rows.pop();
        omitted += 1;
    }
}

pub(crate) fn read(
    store: &Store,
    home: &Path,
    proof: &ActorProof,
    input: &HookInput,
) -> Result<Option<String>> {
    let raw = &input.raw;
    if !cfg!(unix)
        || raw["hook_event_name"] != "PostToolUse"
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
    if Path::new(requested).parent().and_then(Path::file_name) != Some(DIRECTORY.as_ref()) {
        return Ok(None);
    }
    let Some(grant) = store.native_ready_grant()? else {
        return Ok(None);
    };
    let expected = marker_path(home, &grant.generation)?;
    if expected.to_str() != Some(requested)
        || private_directory(expected.parent().expect("marker has a private directory")).is_err()
    {
        return Ok(None);
    }
    let response = &raw["tool_response"];
    if response["type"] != "text"
        || response["file"]["filePath"] != requested
        || response["file"]["content"] != String::from_utf8_lossy(MARKER).as_ref()
        || response["file"]["startLine"] != 1
        || response["file"]["numLines"] != 2
        || response["file"]["totalLines"] != 2
        || read_file(&expected).ok().as_deref() != Some(MARKER)
    {
        return Ok(None);
    }
    let Some((scope, rows)) = store.native_ready_page(proof, &grant.generation)? else {
        return Ok(None);
    };
    Ok(Some(page(scope, rows)?))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn escaped_titles_fit_the_complete_byte_budget() {
        let row = ReadyWorkSummary {
            item_id: "synthetic".into(),
            label: "Q1".into(),
            title: format!("{}{}", "𠮷".repeat(194), "\"".repeat(6)),
            scope: Some("M6".into()),
            priority: another_core::QueuePriority::Normal,
        };
        for count in [5, 6] {
            let text = page("M6".into(), vec![row.clone(); count]).unwrap();
            assert!(text.len() <= OUTPUT_LIMIT);
            let result: serde_json::Value =
                serde_json::from_str(text.strip_prefix(PREFIX).unwrap()).unwrap();
            let included = result["items"].as_array().unwrap().len();
            assert!(included < 5);
            assert_eq!(result["omitted"], 5 - included);
            assert_eq!(result["has_more"], count > 5);
        }
    }
    #[test]
    fn marker_install_is_idempotent_and_preserves_corruption() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path().join("home");
        fs::create_dir(&home).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&home, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let generation = "0123456789abcdef0123456789abcdef";
        let path = install(&home, generation).unwrap();
        assert_eq!(install(&home, generation).unwrap(), path);
        assert_eq!(read_file(&path).unwrap(), MARKER);
        fs::write(&path, b"operator data").unwrap();
        assert!(install(&home, generation).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"operator data");
        remove(&home, generation).unwrap_err();
        assert_eq!(fs::read(&path).unwrap(), b"operator data");
        fs::remove_file(&path).unwrap();
        fs::remove_dir(path.parent().unwrap()).unwrap();
        remove(&home, generation).unwrap();
    }
}
