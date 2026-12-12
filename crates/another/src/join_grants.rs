//! Local admission. Only the handoff file contains the bearer secret. Removing
//! its independent verifier is the single winner between redemption and revoke.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use another_core::{crypto, now_ms, Store};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

const REFUSED: &str = "A fresh join grant is required. Ask the owner to run another join grant NAME --owner and set ANOTHER_JOIN_GRANT_FILE to the returned path.";

#[derive(Serialize, Deserialize)]
struct Ticket {
    id: String,
    secret: String,
}

#[derive(Serialize, Deserialize)]
struct Record {
    name: String,
    expires_at: i64,
    digest: String,
}

fn directory(home: &Path) -> Result<PathBuf> {
    let dir = home.join("join-grants");
    let mut builder = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    if let Err(e) = builder.create(&dir) {
        ensure!(e.kind() == std::io::ErrorKind::AlreadyExists, "{e}");
    }
    let meta = fs::symlink_metadata(&dir)?;
    ensure!(meta.is_dir(), "invalid join grant directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        ensure!(
            meta.mode() & 0o077 == 0 && meta.uid() == unsafe { libc::geteuid() },
            "join grant directory must be private"
        );
    }
    Ok(dir)
}

fn write_private(path: &Path, value: &impl Serialize) -> Result<()> {
    let mut options = fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let result = (|| -> Result<()> {
        serde_json::to_writer(&mut file, value)?;
        file.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        drop(file);
        let _ = fs::remove_file(path);
    }
    result
}

fn read_private<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    #[cfg(unix)]
    return crate::adapter_stdio::read_private_actor_file(path, 1024);
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(path)?;
        ensure!(meta.is_file() && meta.len() <= 1024, "{REFUSED}");
        Ok(serde_json::from_reader(fs::File::open(path)?)?)
    }
}

pub(crate) fn validate(name: &str) -> Result<()> {
    ensure!(
        (1..=64).contains(&name.len())
            && name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b)),
        "name must be 1-64 ASCII letters, digits, '-', '_' or '.'"
    );
    Ok(())
}

/// Issue in a trusted local home. CLI callers must first confirm at a terminal.
pub fn issue(home: &Path, name: &str, ttl_seconds: u64) -> Result<PathBuf> {
    validate(name)?;
    let dir = directory(home)?;
    let ticket = Ticket {
        id: crypto::request_nonce()?,
        secret: crypto::random_hex(32)?,
    };
    let record = Record {
        name: name.into(),
        expires_at: now_ms()
            .checked_add(
                i64::try_from(ttl_seconds)?
                    .checked_mul(1000)
                    .context("invalid expiry")?,
            )
            .context("invalid expiry")?,
        digest: crypto::sha256_hex(ticket.secret.as_bytes()),
    };
    let path = dir.join(format!("{}.ticket", ticket.id));
    write_private(&path, &ticket)?;
    if let Err(error) = write_private(&dir.join(&ticket.id), &record) {
        let _ = fs::remove_file(&path);
        return Err(error);
    }
    Ok(path)
}

pub(crate) fn env_file() -> Option<PathBuf> {
    std::env::var_os("ANOTHER_JOIN_GRANT_FILE").map(PathBuf::from)
}

fn remove(dir: &Path, id: &str) -> Result<()> {
    fs::remove_file(dir.join(id))?;
    let _ = fs::remove_file(dir.join(format!("{id}.ticket")));
    Ok(())
}

pub(crate) fn consume(store: &Store, name: &str, path: Option<&Path>) -> Result<()> {
    let redeem = || -> Result<()> {
        let home = store.db_path().and_then(Path::parent).context(REFUSED)?;
        let ticket: Ticket = read_private(path.context(REFUSED)?)?;
        ensure!(crypto::is_request_nonce(&ticket.id), "{REFUSED}");
        let dir = directory(home)?;
        let record: Record = read_private(&dir.join(&ticket.id))?;
        ensure!(
            record.name == name
                && now_ms() < record.expires_at
                && crypto::secrets_eq(
                    &record.digest,
                    &crypto::sha256_hex(ticket.secret.as_bytes())
                ),
            "{REFUSED}"
        );
        // Fail closed if the process dies before actor registration.
        remove(&dir, &ticket.id)
    };
    redeem().map_err(|_| anyhow::anyhow!("{REFUSED}"))
}

#[derive(Debug, clap::Subcommand)]
pub enum Action {
    /// Issue a single-use grant valid for ten minutes.
    Grant {
        name: String,
        #[arg(long)]
        owner: bool,
    },
    /// List pending grants and open joined actors without credentials.
    Grants,
    /// Invalidate one pending grant by ID.
    Revoke {
        id: String,
        #[arg(long)]
        owner: bool,
    },
}

fn confirm(owner: bool, action: &str, target: &str) -> Result<()> {
    ensure!(owner, "join grant changes require --owner");
    crate::queue_cli::owner_terminal()?;
    eprint!("{action}. Type {target} to confirm: ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    ensure!(answer.trim() == target, "cancelled");
    Ok(())
}

pub(crate) fn run(action: &Action, store: &Store, json: bool) -> Result<()> {
    let home = store
        .db_path()
        .and_then(Path::parent)
        .context("missing Another home")?
        .canonicalize()?;
    match action {
        Action::Grant { name, owner } => {
            validate(name)?;
            confirm(*owner, "Issue a ten-minute join grant", name)?;
            let path = issue(&home, name, 600)?;
            if json {
                println!("{}", serde_json::json!({"grant_file":path}));
            } else {
                println!("{}", path.display());
            }
        }
        Action::Revoke { id, owner } => {
            ensure!(crypto::is_request_nonce(id), "invalid grant ID");
            confirm(*owner, "Revoke join grant", id)?;
            remove(&directory(&home)?, id).context("no such pending grant")?;
        }
        Action::Grants => {
            let mut pending = Vec::new();
            for entry in fs::read_dir(directory(&home)?)? {
                let entry = entry?;
                let id = entry.file_name().to_string_lossy().into_owned();
                if !crypto::is_request_nonce(&id) {
                    continue;
                }
                let record: Record = match read_private(&entry.path()) {
                    Err(_) if !entry.path().try_exists()? => continue,
                    other => other?,
                };
                if record.expires_at > now_ms() {
                    pending.push(serde_json::json!({"id":id, "name":record.name, "expires_at":record.expires_at}));
                }
            }
            let joined: Vec<_> = store
                .contract_actors()?
                .into_iter()
                .filter(|a| a.closed_at.is_none())
                .map(|a| a.name)
                .collect();
            if json {
                println!("{}", serde_json::json!({"pending":pending,"joined":joined}));
            } else {
                println!("Pending grants (ID, name, expiry in Unix milliseconds)");
                for row in pending {
                    println!(
                        "{} {} {}",
                        row["id"].as_str().unwrap(),
                        row["name"].as_str().unwrap(),
                        row["expires_at"]
                    );
                }
                println!("Joined actors");
                for name in joined {
                    println!("{name}");
                }
            }
        }
    }
    Ok(())
}
