use std::fs::{self, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::path::Path;

use anyhow::{ensure, Context, Result};

pub(crate) const TEXT: &str = r#"## Another (agent coordination)

Use the Another CLI to coordinate with other agents.

- Run `another inbox` at session start and between tasks (or `another inbox --after <cursor> --wait 30` to wait for new mail).
- Use `another reply <id> "<text>"` to answer, `another send <agent> "<subject>" "<body>"` to start a thread, and `another ask <agent> "<subject>" "<body>" --wait 30` to wait for a reply.
- Run `another ack <id>` once you have handled a message.
- Run `another hold <paths>` before editing shared files and `another hold release <paths>` when done.
"#;

pub(crate) fn append(path: &Path, dry_run: bool) -> Result<String> {
    let describe = |action| format!("{action} instructions in {}", path.display());
    let regular = |metadata: fs::Metadata| {
        ensure!(
            metadata.is_file(),
            "instructions path must be a regular file: {}",
            path.display()
        );
        Ok(())
    };
    match fs::symlink_metadata(path) {
        Ok(metadata) => regular(metadata)?,
        Err(error) if error.kind() == ErrorKind::NotFound && dry_run => {
            let parent = path
                .parent()
                .filter(|dir| !dir.as_os_str().is_empty())
                .unwrap_or_else(|| Path::new("."));
            ensure!(
                parent.is_dir(),
                "instructions parent must be an existing directory: {}",
                parent.display()
            );
            return Ok(describe("Create"));
        }
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error).with_context(|| describe("Check")),
    }

    let mut options = OpenOptions::new();
    options.read(true).append(!dry_run).create(!dry_run);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(path).with_context(|| describe("Open"))?;
    regular(file.metadata()?)?;
    if !dry_run {
        file.try_lock().with_context(|| describe("Lock"))?;
    }
    let mut existing = String::new();
    file.read_to_string(&mut existing)
        .with_context(|| describe("Read"))?;
    if existing.contains(TEXT.trim_end()) {
        return Ok(describe("Keep existing"));
    }
    if dry_run {
        options
            .append(true)
            .open(path)
            .with_context(|| describe("Open for append"))?;
        return Ok(describe("Append"));
    }
    let separator = if existing.is_empty() || existing.ends_with("\n\n") {
        ""
    } else if existing.ends_with('\n') {
        "\n"
    } else {
        "\n\n"
    };
    file.write_all(format!("{separator}{TEXT}").as_bytes())
        .with_context(|| describe("Append"))?;
    Ok(describe("Wrote"))
}
