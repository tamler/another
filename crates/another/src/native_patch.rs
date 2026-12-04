//! The bounded single-file patch form observed in stock Codex, and local file checks.
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use crate::hooks::{Client, HookInput};
use anyhow::{ensure, Result};
use serde_json::Value;

pub(crate) const LIMIT: usize = 16 * 1024;

pub(crate) fn private_directory(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_dir(), "native mail requires a private directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or memory preconditions.
        ensure!(
            meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
            "native mail directory must be private to its owner"
        );
    }
    Ok(())
}

pub(crate) fn make_private(path: &Path) -> Result<()> {
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    if let Err(error) = builder.create(path) {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(error.into());
        }
    }
    private_directory(path)
}

pub(crate) fn regular(meta: &fs::Metadata) -> Result<()> {
    ensure!(meta.is_file(), "native mail requires regular files");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or memory preconditions.
        ensure!(
            meta.uid() == unsafe { libc::geteuid() } && meta.nlink() == 1,
            "native mail files must be owned and have exactly one link inside the private directory"
        );
    }
    Ok(())
}

pub(crate) fn read_file(path: &Path) -> Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    regular(&file.metadata()?)?;
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= LIMIT, "native mail file exceeds 16 KiB");
    Ok(bytes)
}

#[derive(Clone, Copy)]
pub(crate) struct CodexPatch<'a> {
    pub path: &'a str,
    pub previous: Option<&'a str>,
    pub content: &'a str,
    pub raw: &'a str,
}

impl<'a> CodexPatch<'a> {
    pub fn parse(client: Client, input: &'a HookInput) -> Option<Self> {
        if !cfg!(unix) || client != Client::Codex || input.raw["tool_name"] != "apply_patch" {
            return None;
        }
        let args = input.raw["tool_input"].as_object()?;
        if args.len() != 1 {
            return None;
        }
        let patch = args.get("command")?.as_str()?;
        if patch.contains('\r') {
            return None;
        }
        let body = patch
            .strip_suffix('\n')
            .unwrap_or(patch)
            .strip_prefix("*** Begin Patch\n")?
            .strip_suffix("*** End Patch")?;
        let (header, lines) = body.split_once('\n')?;
        let (path, previous, addition) = if let Some(path) = header.strip_prefix("*** Add File: ") {
            (path, None, lines)
        } else {
            let path = header.strip_prefix("*** Update File: ")?;
            let change = lines.strip_prefix("@@\n-")?;
            let boundary = change.find('\n')? + 1;
            (path, Some(&change[..boundary]), &change[boundary..])
        };
        let content = addition.strip_prefix('+')?;
        if content.strip_suffix('\n')?.contains('\n') {
            return None;
        }
        Some(Self {
            path,
            previous,
            content,
            raw: patch,
        })
    }

    pub fn confirmed(&self, native: &str, raw: &Value) -> bool {
        let kind = if self.previous.is_some() { "M" } else { "A" };
        let expected = format!("Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess. Updated the following files:\n{kind} {}\n", self.path);
        raw["hook_event_name"] == "PostToolUse"
            && raw["tool_use_id"] == native
            && raw["tool_response"].as_str() == Some(&expected)
    }
}

pub(crate) fn targets_directory(home: &Path, directory: &str, targets: &[String]) -> bool {
    if !cfg!(unix) {
        return false;
    }
    let root: PathBuf = crate::hooks::resolve_existing(&home.join(directory));
    targets
        .iter()
        .any(|target| Path::new(target).starts_with(&root))
}
