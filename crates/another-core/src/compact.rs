//! Safe local database compaction: verified backup, bounded operational row pruning,
//! WAL truncation, and SQLite `VACUUM`.
//!
//! Compaction takes a `BEGIN IMMEDIATE` lock, captures a verified backup of the exact
//! committed snapshot before modifying anything, prunes only local operational rows
//! (`audit_log`, old local presence `lease.renewed` events, superseded/retired ended
//! `right_leases`, completed `actor_operations`, retired/superseded `contract_receipts`,
//! and expired OAuth rows that are not required for replay revocation), and reclaims disk
//! space via `PRAGMA wal_checkpoint(TRUNCATE)` and `VACUUM`.
//!
//! Messages, threads, deliveries, announcements, requests, active holds, queue history,
//! and federation sync cursors are never modified.

use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OpenFlags, TransactionBehavior};
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::store::{new_id, Store, BACKUP_DIR};

/// Options for [`Store::compact`].
#[derive(Debug, Clone, Copy)]
pub struct CompactOptions {
    /// Delete `audit_log` rows older than this duration (ms).
    pub audit_older_than_ms: i64,
    /// Delete ended leases, completed operations, old receipts, old local presence
    /// `lease.renewed` events, and eligible expired OAuth rows older than this duration (ms).
    pub ended_older_than_ms: i64,
    /// Report what would be pruned without writing a backup or modifying the database.
    pub dry_run: bool,
}

/// Counts of rows pruned (or eligible to be pruned in dry-run mode).
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct CompactCounts {
    pub audit_log: u64,
    pub lease_renewed_events: u64,
    pub ended_leases: u64,
    pub completed_operations: u64,
    pub old_receipts: u64,
    pub expired_oauth_requests: u64,
    pub expired_oauth_tokens: u64,
}

impl CompactCounts {
    pub fn total(&self) -> u64 {
        self.audit_log
            + self.lease_renewed_events
            + self.ended_leases
            + self.completed_operations
            + self.old_receipts
            + self.expired_oauth_requests
            + self.expired_oauth_tokens
    }
}

/// Result of [`Store::compact`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompactReport {
    pub dry_run: bool,
    pub backup_path: Option<String>,
    pub before_bytes: u64,
    pub after_bytes: u64,
    pub wal_before_bytes: u64,
    pub wal_after_bytes: u64,
    pub wal_truncated: bool,
    pub vacuum_error: Option<String>,
    pub pruned: CompactCounts,
}

fn file_size(path: &Path) -> u64 {
    std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

fn db_and_wal_sizes(db_path: Option<&Path>) -> (u64, u64) {
    let Some(db) = db_path else {
        return (0, 0);
    };
    let wal = PathBuf::from(format!("{}-wal", db.display()));
    (file_size(db), file_size(&wal))
}

fn backup_timestamp(now: i64) -> String {
    jiff::Timestamp::from_millisecond(now).map_or_else(
        |_| now.to_string(),
        |t| t.strftime("%Y%m%dT%H%M%SZ").to_string(),
    )
}

/// Write and verify a pre-compaction backup under
/// `<home>/backups/another-compact-v<schema>-<UTC>-<ulid>.db`.
/// Called while the caller holds a `BEGIN IMMEDIATE` write lock, so the backup captures
/// the exact committed snapshot immediately before deletion and uses a unique ULID name
/// so concurrent compactors never overwrite each other.
fn create_compact_backup(db: &Path, home: &Path, version: i64, now: i64) -> Result<PathBuf> {
    let dir = home.join(BACKUP_DIR);
    if dir
        .symlink_metadata()
        .is_ok_and(|m| m.file_type().is_symlink())
    {
        return Err(Error::Invalid(format!(
            "{} is a symbolic link; replace it with a directory",
            dir.display()
        )));
    }
    std::fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let taken = backup_timestamp(now);
    let unique = new_id();
    let path = dir.join(format!("another-compact-v{version}-{taken}-{unique}.db"));
    let read_only = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let stage_dir = dir.join(format!(".staging-{unique}"));
    std::fs::create_dir(&stage_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stage_dir, std::fs::Permissions::from_mode(0o700))?;
    }
    let staged = stage_dir.join("backup.db");
    let copy_and_verify = (|| -> Result<()> {
        let target = staged
            .to_str()
            .ok_or_else(|| Error::Invalid(format!("{} is not valid UTF-8", staged.display())))?;
        let src = Connection::open_with_flags(db, read_only)?;
        src.busy_timeout(std::time::Duration::from_secs(5))?;
        src.execute("VACUUM INTO ?1", [target])?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o600))?;
        }
        let copy = Connection::open_with_flags(&staged, read_only)?;
        copy.busy_timeout(std::time::Duration::from_secs(5))?;
        let check: String = copy.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        let saved: i64 = copy.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if check != "ok" || saved != version {
            return Err(Error::Invalid(format!(
                "{} did not verify (quick_check {check}, schema v{saved})",
                path.display()
            )));
        }
        drop(copy);
        // Use hard_link + unlink on Unix where supported so publication never replaces an
        // existing file; fall back to rename if the filesystem does not support hard links.
        #[cfg(unix)]
        {
            match std::fs::hard_link(&staged, &path) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&staged);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(Error::Invalid(format!(
                        "backup destination {} already exists",
                        path.display()
                    )));
                }
                Err(_) => std::fs::rename(&staged, &path)?,
            }
            if let Ok(dir_handle) = std::fs::File::open(&dir) {
                dir_handle.sync_all()?;
            }
        }
        #[cfg(not(unix))]
        {
            std::fs::rename(&staged, &path)?;
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&stage_dir);
    copy_and_verify?;
    Ok(path)
}

const COMPACT_BACKUPS_KEPT: usize = 3;

/// Parse a filename written by [`create_compact_backup`]:
/// `another-compact-v<schema>-<YYYYMMDDTHHMMSSZ>-<ULID>.db`.
/// Requires the schema, UTC timestamp and ULID to round-trip to the exact canonical
/// format the writer produces so manual files with lookalike names are never counted or
/// deleted. Returns `(timestamp, schema, ulid)` which orders backups oldest-first.
fn compact_backup_name(name: &str) -> Option<(String, i64, String)> {
    let rest = name
        .strip_prefix("another-compact-v")?
        .strip_suffix(".db")?;
    let (schema_str, rest) = rest.split_once('-')?;
    let (taken, unique) = rest.split_once('-')?;
    let schema: i64 = schema_str.parse().ok()?;
    if schema < 0 || schema.to_string() != schema_str {
        return None;
    }
    let ts_body = taken.strip_suffix('Z')?;
    let dt = jiff::civil::DateTime::strptime("%Y%m%dT%H%M%S", ts_body).ok()?;
    if dt.strftime("%Y%m%dT%H%M%SZ").to_string() != taken {
        return None;
    }
    let parsed_ulid = ulid::Ulid::from_string(unique).ok()?;
    if parsed_ulid.to_string() != unique {
        return None;
    }
    Some((taken.to_string(), schema, unique.to_string()))
}

fn dir_identity(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        None
    }
}

/// Keep [`COMPACT_BACKUPS_KEPT`] pre-compaction backups (the one just written plus the
/// newest others dated `<= now`), leaving future-dated files, symlinks, migration backups
/// and manual copies untouched. Refuses to follow a symlinked or replaced `backups`
/// directory.
fn prune_compact_backups(home: &Path, taken: &Path, expected_dir_id: Option<(u64, u64)>, now: i64) {
    let dir = home.join(BACKUP_DIR);
    let verify_dir = || -> bool {
        let Ok(meta) = dir.symlink_metadata() else {
            return false;
        };
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return false;
        }
        if let Some(expected) = expected_dir_id {
            if dir_identity(&meta) != Some(expected) {
                return false;
            }
        }
        true
    };
    if !verify_dir() {
        return;
    }
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    let now_ts = backup_timestamp(now);
    let mut others: Vec<((String, i64, String), PathBuf)> = entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path == taken {
                return None;
            }
            let key = compact_backup_name(path.file_name()?.to_str()?)?;
            if key.0 > now_ts {
                return None;
            }
            path.symlink_metadata()
                .ok()?
                .is_file()
                .then_some((key, path))
        })
        .collect();
    others.sort();
    let excess = others.len().saturating_sub(COMPACT_BACKUPS_KEPT - 1);
    for (_, path) in &others[..excess] {
        if !verify_dir() {
            return;
        }
        let _ = std::fs::remove_file(path);
    }
}

const AUDIT_PREDICATE: &str = "ts < ?1";

// Only prune local presence `lease.renewed` events (leaving file/resource edit completions
// and explicit renewals intact), never touching MAX(seq) or any peer sync cursor.
const LEASE_RENEWED_EVENT_PREDICATE: &str = "kind = 'lease.renewed' AND ts < ?1 \
    AND seq < COALESCE((SELECT MAX(seq) FROM events), 0) \
    AND seq NOT IN (SELECT push_cursor FROM peers UNION SELECT pull_cursor FROM peers) \
    AND EXISTS ( \
        SELECT 1 FROM right_leases rl \
        WHERE rl.lease_id = json_extract(events.payload, '$.lease_id') \
          AND rl.subject_kind = 'presence')";

// Keep the highest generation per (subject_kind, subject_key) for every non-retired actor
// so generation numbers remain strictly monotonic across session resumes. Only permanently
// retired actors (which can never resume) may have their final ended presence lease pruned.
const ENDED_LEASES_PREDICATE: &str = "((released_at IS NOT NULL AND released_at < ?1) OR expires_at < ?1) \
    AND NOT EXISTS (SELECT 1 FROM lease_projections lp WHERE lp.lease_id = right_leases.lease_id) \
    AND (generation < (SELECT MAX(rl2.generation) FROM right_leases rl2 \
            WHERE rl2.subject_kind = right_leases.subject_kind AND rl2.subject_key = right_leases.subject_key) \
        OR (subject_kind = 'presence' AND EXISTS ( \
            SELECT 1 FROM contract_actors ca \
            WHERE ca.actor_id = right_leases.owner_actor_id \
              AND ca.retired_at IS NOT NULL AND ca.retired_at < ?1)))";

const COMPLETED_OPS_PREDICATE: &str = "completed_at IS NOT NULL AND completed_at < ?1";

// Prune receipts from:
// 1. superseded epochs opened before the cutoff,
// 2. permanently retired actors retired before the cutoff, or
// 3. closed sessions closed before the cutoff, keeping `session.end` (`array`), `leave`
//    (`null`) and `pending:%` receipts intact so idempotent session-close retries still
//    return the same result.
const OLD_RECEIPTS_PREDICATE: &str = "EXISTS ( \
    SELECT 1 FROM contract_actors ca \
    JOIN session_scopes s ON s.scope_id = ca.session_scope_id \
    WHERE ca.actor_id = contract_receipts.actor_id \
      AND ((s.epoch > contract_receipts.session_epoch AND s.opened_at < ?1) \
           OR (ca.retired_at IS NOT NULL AND ca.retired_at < ?1) \
           OR (s.closed_at IS NOT NULL AND s.closed_at < ?1 \
               AND contract_receipts.fingerprint NOT LIKE 'pending:%' \
               AND json_valid(contract_receipts.result) \
               AND json_type(contract_receipts.result) NOT IN ('array', 'null'))))";

// Only prune expired OAuth requests that cannot still be redeemed (`code_expires_at < ?1`)
// and are not needed for consumed-code replay revocation on a live grant (abandoned pending
// requests, denied/unlinked requests, or requests whose grant is already revoked).
const EXPIRED_OAUTH_REQ_PREDICATE: &str = "expires_at < ?1 AND COALESCE(code_expires_at, 0) < ?1 \
    AND (status = 'pending' OR grant_id IS NULL OR EXISTS ( \
        SELECT 1 FROM oauth_grants g \
        WHERE g.grant_id = oauth_requests.grant_id AND g.revoked_at IS NOT NULL))";

// Keep rotated refresh tokens of live (unrevoked) grants so refresh-token replay still
// revokes the grant; prune expired access tokens and any expired token of a revoked grant.
const EXPIRED_OAUTH_TOK_PREDICATE: &str = "expires_at < ?1 \
    AND (kind = 'access' OR EXISTS ( \
        SELECT 1 FROM oauth_grants g \
        WHERE g.grant_id = oauth_tokens.grant_id AND g.revoked_at IS NOT NULL))";

fn count_prunable(
    conn: &Connection,
    audit_cutoff: i64,
    ended_cutoff: i64,
) -> Result<CompactCounts> {
    let count = |table: &str, pred: &str, cutoff: i64| -> Result<u64> {
        let sql = format!("SELECT COUNT(*) FROM {table} WHERE {pred}");
        let n: i64 = conn.query_row(&sql, params![cutoff], |r| r.get(0))?;
        Ok(u64::try_from(n).unwrap_or(0))
    };
    Ok(CompactCounts {
        audit_log: count("audit_log", AUDIT_PREDICATE, audit_cutoff)?,
        lease_renewed_events: count("events", LEASE_RENEWED_EVENT_PREDICATE, ended_cutoff)?,
        ended_leases: count("right_leases", ENDED_LEASES_PREDICATE, ended_cutoff)?,
        completed_operations: count("actor_operations", COMPLETED_OPS_PREDICATE, ended_cutoff)?,
        old_receipts: count("contract_receipts", OLD_RECEIPTS_PREDICATE, ended_cutoff)?,
        expired_oauth_requests: count("oauth_requests", EXPIRED_OAUTH_REQ_PREDICATE, ended_cutoff)?,
        expired_oauth_tokens: count("oauth_tokens", EXPIRED_OAUTH_TOK_PREDICATE, ended_cutoff)?,
    })
}

impl Store {
    /// Prune old local operational rows, take a verified backup (unless `dry_run`),
    /// and reclaim space via WAL truncate + SQLite `VACUUM`.
    pub fn compact(&self, opts: CompactOptions) -> Result<CompactReport> {
        if opts.audit_older_than_ms < 0 || opts.ended_older_than_ms < 0 {
            return Err(Error::Invalid(
                "retention durations must not be negative".into(),
            ));
        }
        let now = self.now();
        let audit_cutoff = now.saturating_sub(opts.audit_older_than_ms);
        let ended_cutoff = now.saturating_sub(opts.ended_older_than_ms);
        let (before_bytes, wal_before_bytes) = db_and_wal_sizes(self.db_path());

        if opts.dry_run {
            let pruned = self.read(|conn| count_prunable(conn, audit_cutoff, ended_cutoff))?;
            return Ok(CompactReport {
                dry_run: true,
                backup_path: None,
                before_bytes,
                after_bytes: before_bytes,
                wal_before_bytes,
                wal_after_bytes: wal_before_bytes,
                wal_truncated: false,
                vacuum_error: None,
                pruned,
            });
        }

        // Hold a raw BEGIN IMMEDIATE transaction (without triggering queue/request
        // projection sweeps) so the backup captures the exact pre-prune committed state
        // and no writer can slip between backup and deletion.
        let db_path = self.db_path().map(Path::to_path_buf);
        let (backup_path, pruned, wal_truncated, vacuum_error) = self.read(|conn| {
            let schema_version: i64 =
                conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
            let tx = rusqlite::Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let backup_path = match db_path
                .as_deref()
                .and_then(|db| db.parent().map(|h| (db, h)))
            {
                Some((db, home)) => {
                    let path = create_compact_backup(db, home, schema_version, now)?;
                    let dir_id = home
                        .join(BACKUP_DIR)
                        .symlink_metadata()
                        .ok()
                        .filter(|m| !m.file_type().is_symlink() && m.is_dir())
                        .and_then(|m| dir_identity(&m));
                    Some((path, dir_id))
                }
                None => None,
            };

            let del = |table: &str, pred: &str, cutoff: i64| -> Result<u64> {
                let sql = format!("DELETE FROM {table} WHERE {pred}");
                let n = tx.execute(&sql, params![cutoff])?;
                Ok(n as u64)
            };
            // Delete presence `lease.renewed` events BEFORE deleting `right_leases` so the
            // presence-lease EXISTS join sees every lease row.
            let pruned = CompactCounts {
                audit_log: del("audit_log", AUDIT_PREDICATE, audit_cutoff)?,
                lease_renewed_events: del("events", LEASE_RENEWED_EVENT_PREDICATE, ended_cutoff)?,
                ended_leases: del("right_leases", ENDED_LEASES_PREDICATE, ended_cutoff)?,
                completed_operations: del(
                    "actor_operations",
                    COMPLETED_OPS_PREDICATE,
                    ended_cutoff,
                )?,
                old_receipts: del("contract_receipts", OLD_RECEIPTS_PREDICATE, ended_cutoff)?,
                expired_oauth_requests: del(
                    "oauth_requests",
                    EXPIRED_OAUTH_REQ_PREDICATE,
                    ended_cutoff,
                )?,
                expired_oauth_tokens: del(
                    "oauth_tokens",
                    EXPIRED_OAUTH_TOK_PREDICATE,
                    ended_cutoff,
                )?,
            };
            tx.commit()?;
            let backup_path = match (db_path.as_deref().and_then(Path::parent), backup_path) {
                (Some(home), Some((taken, dir_id))) => {
                    prune_compact_backups(home, &taken, dir_id, now);
                    Some(taken.display().to_string())
                }
                (_, Some((taken, _))) => Some(taken.display().to_string()),
                (_, None) => None,
            };

            // Deletion is committed; attempt WAL checkpoint + VACUUM and report any vacuum
            // error or busy WAL checkpoint without losing the committed counts or backup path.
            let _ = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                r.get::<_, i64>(0)
            });
            let vacuum_error = conn.execute_batch("VACUUM;").err().map(|e| e.to_string());
            let wal_truncated = conn
                .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                    r.get::<_, i64>(0)
                })
                .map(|busy| busy == 0)
                .unwrap_or(false);
            Ok((backup_path, pruned, wal_truncated, vacuum_error))
        })?;

        let (after_bytes, wal_after_bytes) = db_and_wal_sizes(self.db_path());
        Ok(CompactReport {
            dry_run: false,
            backup_path,
            before_bytes,
            after_bytes,
            wal_before_bytes,
            wal_after_bytes,
            wal_truncated,
            vacuum_error,
            pruned,
        })
    }
}
