//! Local admission. Only the handoff file contains the bearer secret. Removing
//! its independent verifier is the single winner between redemption and revoke.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use another_core::{crypto, now_ms, Store};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};

mod admission;
#[cfg(test)]
mod tests;
#[cfg(feature = "test-support")]
pub use admission::approve_actor;
#[cfg(not(feature = "test-support"))]
pub(crate) use admission::approve_actor;
pub(crate) use admission::{clear_actor_approval, contract, registration, require};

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

/// Populate an isolated integration fixture without a live owner terminal.
#[cfg(feature = "test-support")]
pub fn issue(home: &Path, name: &str, ttl_seconds: u64) -> Result<PathBuf> {
    issue_invite(home, name, ttl_seconds)
}

fn issue_invite(home: &Path, name: &str, ttl_seconds: u64) -> Result<PathBuf> {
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
    if path.is_none() {
        return admission::request(store, name, None);
    }
    let redeem = || -> Result<()> {
        let home = store.db_path().and_then(Path::parent).context(REFUSED)?;
        let ticket: Ticket = read_private(path.context(REFUSED)?)?;
        ensure!(crypto::is_request_nonce(&ticket.id), "{REFUSED}");
        let dir = directory(home)?;
        if dir.join(format!("{}.accepted", ticket.id)).try_exists()? {
            return admission::redeem(store, name, &ticket, "local");
        }
        if dir.join(format!("{}.request", ticket.id)).try_exists()? {
            anyhow::bail!("{REFUSED}");
        }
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
    /// List invites, requests and approval status for existing actors.
    Grants,
    /// Approve a pending request or re-approve an existing actor by ID.
    Approve {
        id: String,
        #[arg(long)]
        owner: bool,
    },
    /// Revoke an invite, request or approved actor by ID.
    Revoke {
        id: String,
        #[arg(long)]
        owner: bool,
    },
}

// A worker can create a PTY, set USER or claim an agent name. None of those
// establishes who logged into the server. sudo preserves the audit login UID.
#[cfg(target_os = "linux")]
fn verify_owner() -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let policy = Path::new("/etc/another/join-owner.uid");
    let host = fs::read_to_string("/proc/sys/kernel/hostname")?;
    if !policy.try_exists()? && host.trim().split('.').next() != Some("agents") {
        return Ok(());
    }
    let message = "shared server join changes require Jacob's separate owner login and /etc/another/join-owner.uid";
    for path in [Path::new("/etc/another"), policy] {
        let meta = fs::symlink_metadata(path).context(message)?;
        ensure!(
            meta.uid() == 0
                && meta.mode() & 0o022 == 0
                && if path == policy {
                    meta.is_file()
                } else {
                    meta.is_dir()
                },
            "{message}"
        );
    }
    let owner: u32 = fs::read_to_string(policy)?
        .trim()
        .parse()
        .context(message)?;
    let login: u32 = fs::read_to_string("/proc/self/loginuid")?
        .trim()
        .parse()
        .context(message)?;
    ensure!(
        owner_login(owner, login, unsafe { libc::geteuid() }),
        "{message}"
    );
    Ok(())
}

#[cfg(target_os = "linux")]
fn owner_login(owner: u32, login: u32, effective: u32) -> bool {
    owner != u32::MAX && owner == login && owner != effective
}

fn confirm(owner: bool, action: &str, target: &str) -> Result<()> {
    ensure!(owner, "join grant changes require --owner");
    #[cfg(target_os = "linux")]
    verify_owner()?;
    crate::queue_cli::owner_terminal()?;
    eprint!("{action}. Type {target} to confirm: ");
    std::io::stderr().flush()?;
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    ensure!(answer.trim() == target, "cancelled");
    Ok(())
}

pub(crate) fn run(action: &Action, store: &Store, json: bool) -> Result<()> {
    run_with_confirmation(action, store, json, confirm)
}

fn run_with_confirmation(
    action: &Action,
    store: &Store,
    json: bool,
    confirm: impl Fn(bool, &str, &str) -> Result<()>,
) -> Result<()> {
    let home = store
        .db_path()
        .and_then(Path::parent)
        .context("missing Another home")?
        .canonicalize()?;
    match action {
        Action::Grant { name, owner } => {
            validate(name)?;
            confirm(*owner, "Issue a ten-minute join grant", name)?;
            let path = issue_invite(&home, name, 600)?;
            if json {
                println!("{}", serde_json::json!({"grant_file":path}));
            } else {
                println!("{}", path.display());
            }
        }
        Action::Approve { id, owner } | Action::Revoke { id, owner } => {
            let approve = matches!(action, Action::Approve { .. });
            let verb = if approve { "Approve" } else { "Revoke" };
            if crypto::is_request_nonce(id) {
                let dir = directory(&home)?;
                let pending = dir.join(format!("{id}.request"));
                let accepted = dir.join(format!("{id}.accepted"));
                if pending.try_exists()? || accepted.try_exists()? {
                    let path = if pending.try_exists()? {
                        &pending
                    } else {
                        &accepted
                    };
                    let req: admission::Request = read_private(path)?;
                    validate(&req.name)?;
                    confirm(*owner, &format!("{verb} request for {}", req.name), id)?;
                    let current: admission::Request = read_private(path)?;
                    ensure!(current == req, "request changed during confirmation");
                    if approve {
                        ensure!(!accepted.try_exists()?, "request already approved");
                        fs::rename(pending, accepted)?;
                    } else {
                        fs::remove_file(path)?;
                    }
                } else {
                    ensure!(!approve, "no such pending request");
                    confirm(*owner, "Revoke join grant", id)?;
                    remove(&dir, id).context("no such pending grant")?;
                }
            } else {
                let actor = store
                    .contract_actors()?
                    .into_iter()
                    .find(|a| a.actor_id == *id)
                    .context("no such actor ID")?;
                confirm(*owner, &format!("{verb} actor {}", actor.name), id)?;
                if approve {
                    approve_actor(store, id)?;
                } else {
                    admission::revoke_actor(store, id)?;
                }
            }
        }
        Action::Grants => {
            let mut pending = Vec::new();
            let mut requests = Vec::new();
            for entry in fs::read_dir(directory(&home)?)? {
                let entry = entry?;
                let id = entry.file_name().to_string_lossy().into_owned();
                if let Some((key, state @ ("request" | "accepted"))) = id.split_once('.') {
                    if crypto::is_request_nonce(key) {
                        let req: admission::Request = match read_private(&entry.path()) {
                            Err(_) if !entry.path().try_exists()? => continue,
                            other => other?,
                        };
                        validate(&req.name)?;
                        requests.push(serde_json::json!({"id":key,"name":req.name,"kind":req.kind,"created_at":req.created_at,"approved":state=="accepted"}));
                    }
                    continue;
                }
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
            let mut joined = Vec::new();
            let actors: Vec<_> = store.contract_actors()?.into_iter().map(|a| {
                let approved = admission::approved(store,&a.actor_id);
                if approved && a.closed_at.is_none() { joined.push(a.name.clone()); }
                serde_json::json!({"id":a.actor_id,"name":a.name,"approved":approved,"closed":a.closed_at.is_some()})
            }).collect();
            if json {
                println!(
                    "{}",
                    serde_json::json!({"pending":pending,"requests":requests,"actors":actors,"joined":joined})
                );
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
                println!("Join requests");
                for row in requests {
                    println!(
                        "{} {} {}",
                        row["id"].as_str().unwrap(),
                        row["name"].as_str().unwrap(),
                        if row["approved"] == true {
                            "approved, waiting for retry"
                        } else {
                            "pending"
                        }
                    );
                }
                println!("Existing actors");
                for row in actors {
                    let status = match (row["approved"] == true, row["closed"] == true) {
                        (true, true) => "approved, closed",
                        (true, false) => "approved",
                        (false, true) => "needs re-approval, closed",
                        (false, false) => "needs re-approval",
                    };
                    println!(
                        "{} {} {}",
                        row["id"].as_str().unwrap(),
                        row["name"].as_str().unwrap(),
                        status,
                    );
                }
            }
        }
    }
    Ok(())
}
