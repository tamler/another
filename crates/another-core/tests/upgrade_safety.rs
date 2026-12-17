//! Upgrade safety (scope M3). On 17 Nov 2026 a development build was run against the live
//! home, migrated its database and broke every agent on the installed binary. These tests
//! hold the rules that stop it: a development build refuses a home it did not create, every
//! migration leaves a backup that restores, and a schema this build does not know is refused.

use std::path::{Path, PathBuf};

use another_core::test_support::{
    current_schema_version as current, fake_checkout, fake_worktree, schema_version as version,
};
use another_core::*;
use rusqlite::Connection;

const PEER: &str = "01PEERPEERPEERPEERPEERPEER";

const RELEASE: Build = Build {
    development: false,
    allow_dev_migrate: false,
    in_build_directory: false,
    binary: None,
};
const DEVELOPMENT: Build = Build {
    development: true,
    allow_dev_migrate: false,
    in_build_directory: false,
    binary: None,
};

/// A release build whose executable is at `path`.
fn release_at(path: &str) -> Build {
    Build {
        binary: Some(PathBuf::from(path)),
        ..RELEASE
    }
}

fn journal_mode(db: &Path) -> String {
    Connection::open(db)
        .unwrap()
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .unwrap()
}

fn peers(db: &Path) -> i64 {
    Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT count(*) FROM nodes WHERE node_id = ?1",
            [PEER],
            |r| r.get(0),
        )
        .unwrap()
}

/// A home as an earlier build left it: one schema behind, with a row to lose, and no record
/// of which build made it (homes from before the record existed have none).
fn older_home(dir: &Path) -> PathBuf {
    let home = dir.join("home");
    test_support::older_home(&home, 1);
    let c = Connection::open(home.join(DB_FILE)).unwrap();
    c.execute(
        "INSERT INTO nodes (node_id, display_name, role, is_local, created_at)
         VALUES (?1, 'other', 'peer', 0, 0)",
        [PEER],
    )
    .unwrap();
    home
}

fn record(home: &Path, build: &str) {
    std::fs::write(
        home.join(ORIGIN_FILE),
        format!(
            r#"{{"created":{{"version":"0.1.0","build":"{build}","schema":{},"at":"2026-11-01T00:00:00.000Z"}}}}"#,
            current() - 1
        ),
    )
    .unwrap();
}

fn origin(home: &Path) -> HomeOrigin {
    serde_json::from_slice(&std::fs::read(home.join(ORIGIN_FILE)).unwrap()).unwrap()
}

fn backups(home: &Path) -> Vec<PathBuf> {
    let Ok(dir) = std::fs::read_dir(home.join(BACKUP_DIR)) else {
        return Vec::new();
    };
    let mut found: Vec<PathBuf> = dir.map(|e| e.unwrap().path()).collect();
    found.sort();
    found
}

/// Every file in the home with a digest of its bytes: a refused open must leave all of it
/// alone. SQLite's `-wal` and `-shm` files are left out: any connection may create them empty.
fn files(home: &Path) -> Vec<(PathBuf, usize, u64)> {
    use std::hash::{Hash, Hasher};
    let mut found: Vec<(PathBuf, usize, u64)> = std::fs::read_dir(home)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| {
            let name = p.to_string_lossy();
            !name.ends_with("-wal") && !name.ends_with("-shm")
        })
        .map(|p| {
            let bytes = std::fs::read(&p).unwrap_or_default();
            let mut digest = std::collections::hash_map::DefaultHasher::new();
            bytes.hash(&mut digest);
            (p, bytes.len(), digest.finish())
        })
        .collect();
    found.sort();
    found
}

/// The 17 Nov failure: a development build opens an existing home at an older schema.
#[test]
fn a_development_build_refuses_to_migrate_a_home_it_did_not_create() {
    assert!(
        Build::current().development,
        "the test profile is a development build"
    );
    for recorded in [None, Some("release")] {
        let dir = tempfile::tempdir().unwrap();
        let home = older_home(dir.path());
        if let Some(build) = recorded {
            record(&home, build);
        }
        let before = files(&home);

        // `Store::open` is what every normal command runs.
        let err = Store::open(&home)
            .err()
            .expect("a development build must refuse this home");
        assert_eq!(err.code(), "invalid", "{err}");
        let text = err.to_string();
        assert!(
            text.contains("development build")
                && text.contains(&format!("v{}", current() - 1))
                && text.contains("--dev-migrate")
                && text.contains("ANOTHER_HOME"),
            "{text}"
        );
        assert_eq!(files(&home), before, "a refused open wrote to the home");
        assert!(backups(&home).is_empty());
        assert_eq!(version(&home.join(DB_FILE)), current() - 1);
        assert!(Store::open_as(&home, DEVELOPMENT).is_err());
    }
}

#[test]
fn the_lease_migration_keeps_the_v14_hubs_request_history() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("hub");
    let previous = test_support::older_home(&home, current() - 14);
    assert_eq!(previous, 14);
    let path = home.join(DB_FILE);
    let db = Connection::open(&path).unwrap();
    db.execute(
        "INSERT INTO fed_request_nonces(node_id, nonce, request_time, seen_at) VALUES (?1, 'already-seen', 7, 8)",
        [PEER],
    ).unwrap();
    drop(db);

    drop(Store::open_as(&home, RELEASE).unwrap());
    let saved = backups(&home);
    assert_eq!(saved.len(), 1);
    assert_eq!(version(&saved[0]), 14);
    assert_eq!(version(&path), current());
    for copy in [&path, &saved[0]] {
        let times: (i64, i64) = Connection::open(copy).unwrap().query_row(
            "SELECT request_time, seen_at FROM fed_request_nonces WHERE node_id = ?1 AND nonce = 'already-seen'",
            [PEER], |r| Ok((r.get(0)?, r.get(1)?)),
        ).unwrap();
        assert_eq!(times, (7, 8));
    }
}

#[test]
fn a_release_build_migrates_without_a_flag_and_leaves_a_backup_that_restores() {
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    let db = home.join(DB_FILE);
    let old = current() - 1;

    let store = Store::open_as(&home, RELEASE).unwrap();
    assert_eq!(version(&db), current());
    assert_eq!(peers(&db), 1, "the migration kept the data");
    let migrated = origin(&home).migrated.expect("the migration is recorded");
    assert_eq!(
        (migrated.build.as_str(), migrated.schema),
        ("release", current())
    );
    assert!(
        origin(&home).created.is_none(),
        "this build did not create it"
    );

    let saved = backups(&home);
    assert_eq!(saved.len(), 1, "{saved:?}");
    let name = saved[0].file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with(&format!("another-v{old}-")) && name.ends_with(".db"),
        "{name}"
    );
    assert_eq!(version(&saved[0]), old);
    assert_eq!(peers(&saved[0]), 1);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&saved[0]), 0o600);
        assert_eq!(mode(&home.join(BACKUP_DIR)), 0o700);
    }

    // Work after the upgrade, then restore as docs/DOCTOR.md says: stop every process, copy
    // the backup over the database and remove the WAL files.
    store
        .register_agent(RegisterAgent {
            name: "alice".into(),
            program: Program::Claude,
            project: None,
            model: None,
            description: None,
        })
        .unwrap();
    drop(store);
    std::fs::copy(&saved[0], &db).unwrap();
    for suffix in ["-wal", "-shm"] {
        let _ = std::fs::remove_file(home.join(format!("{DB_FILE}{suffix}")));
    }
    assert_eq!(version(&db), old, "the restored database is the old schema");
    assert_eq!(peers(&db), 1);
    let check: String = Connection::open(&db)
        .unwrap()
        .query_row("PRAGMA quick_check(1)", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");

    // The restored home upgrades again, with a second backup, and is back before `alice`.
    let store = Store::open_as(&home, RELEASE).unwrap();
    assert_eq!(version(&db), current());
    assert!(
        store.agent("alice").is_err(),
        "the restore undid later work"
    );
    assert_eq!(backups(&home).len(), 2);
}

#[test]
fn the_explicit_flag_lets_a_development_build_migrate_after_a_backup() {
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    let build = Build {
        development: true,
        allow_dev_migrate: true,
        in_build_directory: false,
        binary: None,
    };
    Store::open_as(&home, build).unwrap();
    assert_eq!(version(&home.join(DB_FILE)), current());
    assert_eq!(backups(&home).len(), 1);
    let migrated = origin(&home).migrated.unwrap();
    assert_eq!(migrated.build, "development");
    // The flag is per run: the home still was not created by a development build.
    assert!(origin(&home).created.is_none());
}

#[test]
fn a_development_build_migrates_a_home_a_development_build_created() {
    // A new home records the build that created it.
    let dir = tempfile::tempdir().unwrap();
    let fresh = dir.path().join("fresh");
    Store::open(&fresh).unwrap();
    let created = origin(&fresh).created.expect("creation is recorded");
    assert_eq!(
        (created.build.as_str(), created.schema),
        ("development", current())
    );
    assert!(
        backups(&fresh).is_empty(),
        "nothing to back up in a new home"
    );

    // An older home with that record upgrades with no flag.
    let home = older_home(dir.path());
    record(&home, "development");
    Store::open(&home).unwrap();
    assert_eq!(version(&home.join(DB_FILE)), current());
    assert_eq!(backups(&home).len(), 1);
    assert_eq!(origin(&home).created.unwrap().build, "development");
}

#[test]
fn a_schema_this_build_does_not_know_is_refused_and_left_untouched() {
    // Same version number, different tables: another build's schema.
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    let db = home.join(DB_FILE);
    Connection::open(&db)
        .unwrap()
        .execute_batch("ALTER TABLE agents ADD COLUMN stray TEXT")
        .unwrap();
    let before = files(&home);
    let err = Store::open_as(&home, RELEASE).err().expect("refused");
    assert_eq!(err.code(), "invalid", "{err}");
    let text = err.to_string();
    assert!(
        text.contains("does not match") && text.contains("another doctor"),
        "{text}"
    );
    assert_eq!(files(&home), before);
    assert!(backups(&home).is_empty());

    // A negative version is no schema of ours either.
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    let db = home.join(DB_FILE);
    Connection::open(&db)
        .unwrap()
        .pragma_update(None, "user_version", -1)
        .unwrap();
    let before = files(&home);
    let err = Store::open_as(&home, RELEASE).err().expect("refused");
    assert!(err.to_string().contains("-1 is not valid"), "{err}");
    assert_eq!(files(&home), before);
}

#[test]
fn a_current_database_with_another_builds_tables_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    drop(Store::open(&home).unwrap());
    Connection::open(home.join(DB_FILE))
        .unwrap()
        .execute_batch("ALTER TABLE agents ADD COLUMN stray TEXT")
        .unwrap();
    let err = Store::open_as(&home, RELEASE).err().expect("refused");
    assert!(err.to_string().contains("does not match"), "{err}");
}

#[test]
fn no_backup_means_no_migration() {
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    // The backup directory cannot be made: a file is in its place.
    std::fs::write(home.join(BACKUP_DIR), "in the way").unwrap();
    let err = Store::open_as(&home, RELEASE).err().expect("refused");
    assert!(err.to_string().contains("backup"), "{err}");
    assert_eq!(version(&home.join(DB_FILE)), current() - 1);
    assert_eq!(peers(&home.join(DB_FILE)), 1);
    assert!(!home.join(ORIGIN_FILE).exists());
}

#[test]
fn inspect_reports_what_doctor_needs() {
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    let wait = std::time::Duration::from_secs(2);
    let seen = Store::inspect(&home, wait).unwrap();
    assert!(seen.known, "a true older schema is known");
    assert!(seen.blocked);
    assert!(seen.latest_backup.is_none());

    Store::open_as(&home, RELEASE).unwrap();
    let seen = Store::inspect(&home, wait).unwrap();
    assert_eq!(seen.origin.migrated.unwrap().build, "release");
    assert_eq!(seen.latest_backup, backups(&home).pop());

    Connection::open(home.join(DB_FILE))
        .unwrap()
        .execute_batch("CREATE TABLE stray (id INTEGER)")
        .unwrap();
    assert!(!Store::inspect(&home, wait).unwrap().known);
}

// Follow-up (Q23): release builds inside a Cargo build directory, release use of a home, and
// the review's findings.

const INSTALLED: &str = "/opt/installed/bin/another";

/// An older home that the release binary at `INSTALLED` created.
fn installed_home(dir: &Path) -> PathBuf {
    let home = older_home(dir);
    std::fs::write(
        home.join(ORIGIN_FILE),
        format!(
            r#"{{"created":{{"version":"0.1.0","build":"release","schema":{},"at":"2026-11-01T00:00:00.000Z","binary":"{INSTALLED}"}}}}"#,
            current() - 1
        ),
    )
    .unwrap();
    home
}

/// A binary at `root/relative`. With `built`, its directory is a Cargo build directory as
/// `cargo build` leaves one: Cargo's lock file `.cargo-lock` sits beside the binary.
fn binary_at(root: &Path, relative: &str, built: bool) -> PathBuf {
    let binary = root.join(relative);
    let dir = binary.parent().unwrap();
    std::fs::create_dir_all(dir).unwrap();
    if built {
        std::fs::write(dir.join(".cargo-lock"), "").unwrap();
    }
    std::fs::write(&binary, "a binary").unwrap();
    binary
}

/// A release-profile compile still in the build directory of a worktree under `root`.
fn worktree_build(root: &Path) -> Build {
    let binary = binary_at(
        &root.join(format!("worktree-{}", ulid_like())),
        "target/release/another",
        true,
    );
    Build::release_profile(Some(binary))
}

/// A name no other call in this test process has used.
fn ulid_like() -> u64 {
    static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst)
}

/// Which release-profile binaries count as development builds: those whose own directory is
/// a Cargo build directory, told by what is in it and not by what it is called.
#[test]
fn a_release_binary_in_a_cargo_build_directory_is_a_development_build() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for inside in [
        "wt/target/release/another",
        "wt/target/aarch64-apple-darwin/release/another",
        "wt/target/debug/another",
        // A target directory by another name, a custom profile, a capital letter.
        "shared-cargo-out/release/another",
        "wt2/target/dist/another",
        "wt3/Target/release/another",
    ] {
        let build = Build::release_profile(Some(binary_at(root, inside, true)));
        assert!(build.development, "{inside}");
    }
    for installed in [
        "home/.cargo/bin/another",
        "home/.local/bin/another",
        "opt/another-0.1.1-aarch64-apple-darwin/another",
        "opt/homebrew/Cellar/another/0.1.1/bin/another",
        // Directory names alone decide nothing.
        "app/target/release/another",
        "x/target/tools/release/another",
        "y/target/release/bin/another",
    ] {
        let build = Build::release_profile(Some(binary_at(root, installed, false)));
        assert!(!build.development, "{installed}");
    }
    // A path that is not there, and a build that cannot say where it is, count as ordinary
    // release builds.
    assert!(!Build::release_profile(Some(INSTALLED.into())).development);
    assert!(!Build::release_profile(None).development);

    // This test binary: a debug build, with its own path fully resolved.
    let this = Build::current();
    assert!(this.development);
    let exe = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
    assert_eq!(this.binary, Some(exe));
}

/// O1: a release-profile build of a branch, run from a worktree against the installed
/// binary's home, is refused like any development build.
#[test]
fn a_release_build_in_a_worktree_refuses_the_installed_home() {
    let dir = tempfile::tempdir().unwrap();
    let home = installed_home(dir.path());
    let before = files(&home);
    let worktree = worktree_build(dir.path());
    let binary = worktree.binary.clone().unwrap().display().to_string();
    let err = Store::open_as(&home, worktree.clone())
        .err()
        .expect("a build still in its build directory");
    assert_eq!(err.code(), "invalid", "{err}");
    let text = err.to_string();
    // The message names the binary, says why it counts as a development build, and gives
    // the ways out for someone whose install this is: copy it out, install it, or the flag.
    assert!(
        text.contains("development build")
            && text.contains(&binary)
            && text.contains("Cargo build directory")
            && text.contains("copy this binary out")
            && text.contains("cargo install --locked --path crates/another")
            && text.contains("--dev-migrate"),
        "{text}"
    );
    assert!(!text.contains("use the installed another"), "{text}");
    assert_eq!(files(&home), before, "a refused open wrote to the home");
    assert!(backups(&home).is_empty());
    let wait = std::time::Duration::from_secs(2);
    assert!(Store::inspect_as(&home, wait, &worktree).unwrap().blocked);

    // With the flag it migrates, after a backup, and its stamp says what it was.
    let flagged = Build {
        allow_dev_migrate: true,
        ..worktree
    };
    Store::open_as(&home, flagged).unwrap();
    assert_eq!(version(&home.join(DB_FILE)), current());
    assert_eq!(backups(&home).len(), 1);
    let migrated = origin(&home).migrated.unwrap();
    assert_eq!(migrated.build, "development");
    assert_eq!(migrated.binary, Some(binary));
}

/// An installed release build migrates with no flag wherever it is: the same path, a new
/// version directory, another prefix, or a path it cannot resolve. The recorded path is for
/// doctor to show and decides nothing.
#[test]
fn an_installed_release_build_migrates_from_any_path() {
    for path in [
        Some(INSTALLED),
        Some("/opt/another-0.1.2-aarch64-apple-darwin/another"),
        Some("/opt/homebrew/Cellar/another/0.1.2/bin/another"),
        None,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let home = installed_home(dir.path());
        let build = Build::release_profile(path.map(PathBuf::from));
        let wait = std::time::Duration::from_secs(2);
        assert!(
            !Store::inspect_as(&home, wait, &build).unwrap().blocked,
            "{path:?}"
        );
        Store::open_as(&home, build).unwrap();
        assert_eq!(version(&home.join(DB_FILE)), current(), "{path:?}");
        let migrated = origin(&home).migrated.unwrap();
        assert_eq!(migrated.build, "release");
        assert_eq!(migrated.binary.as_deref(), path);
    }
}

/// P2-3: a home a development build made, then used by a release build with no migration
/// pending. That use is recorded, and it ends the development builds' free pass.
#[test]
fn release_use_of_a_development_home_is_recorded_and_ends_its_free_pass() {
    let dir = tempfile::tempdir().unwrap();
    let used = dir.path().join("used");
    drop(Store::open(&used).unwrap());
    let created = origin(&used).created.unwrap();
    assert_eq!(created.build, "development");
    assert!(created.binary.is_some(), "the creating binary is on record");

    drop(Store::open_as(&used, release_at(INSTALLED)).unwrap());
    let adopted = origin(&used).adopted.expect("release use is recorded");
    assert_eq!(adopted.build, "release");

    // The same record on a home with a migration pending.
    let home = older_home(dir.path());
    std::fs::copy(used.join(ORIGIN_FILE), home.join(ORIGIN_FILE)).unwrap();
    let before = files(&home);
    let err = Store::open_as(&home, DEVELOPMENT)
        .err()
        .expect("a release build has used this home");
    assert!(err.to_string().contains("development build"), "{err}");
    assert_eq!(files(&home), before);
    // The release build itself is not refused.
    Store::open_as(&home, release_at(INSTALLED)).unwrap();
}

/// One run with `--dev-migrate` does not make development builds free afterwards.
#[test]
fn a_flagged_run_does_not_free_later_development_builds() {
    let dir = tempfile::tempdir().unwrap();
    let home = installed_home(dir.path());
    let flagged = Build {
        allow_dev_migrate: true,
        ..DEVELOPMENT
    };
    drop(Store::open_as(&home, flagged).unwrap());
    let after = origin(&home);
    assert_eq!(after.migrated.as_ref().unwrap().build, "development");
    assert_eq!(after.created.as_ref().unwrap().build, "release");

    // The next schema change: the same record on a home with a migration pending.
    let next = dir.path().join("next");
    std::fs::create_dir(&next).unwrap();
    let next = older_home(&next);
    std::fs::copy(home.join(ORIGIN_FILE), next.join(ORIGIN_FILE)).unwrap();
    assert!(Store::open_as(&next, DEVELOPMENT).is_err());
    assert!(Store::open_as(&next, worktree_build(dir.path())).is_err());
}

/// A home only development builds have touched stays free for them, flag or no flag.
#[test]
fn a_home_only_development_builds_touched_stays_free() {
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    record(&home, "development");
    drop(Store::open_as(&home, worktree_build(dir.path())).unwrap());
    assert!(origin(&home).adopted.is_none(), "not release use");

    let next = dir.path().join("next");
    std::fs::create_dir(&next).unwrap();
    let next = older_home(&next);
    std::fs::copy(home.join(ORIGIN_FILE), next.join(ORIGIN_FILE)).unwrap();
    Store::open_as(&next, DEVELOPMENT).unwrap();
}

/// Every home from before the record existed, the live one included.
#[test]
fn a_home_with_no_record_is_adopted_not_refused() {
    // With a migration pending: migrated, and marked as used by a release build. The mark
    // outlasts a later migration by another build, which replaces `migrated`.
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    Store::open_as(&home, release_at(INSTALLED)).unwrap();
    assert_eq!(version(&home.join(DB_FILE)), current());
    let after = origin(&home);
    assert_eq!(after.migrated.unwrap().binary.as_deref(), Some(INSTALLED));
    assert_eq!(after.adopted.expect("release use").build, "release");

    // At the current schema: the first release build to open it adopts it.
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    drop(Store::open(&home).unwrap());
    std::fs::remove_file(home.join(ORIGIN_FILE)).unwrap();
    let db_before = std::fs::read(home.join(DB_FILE)).unwrap();
    Store::open_as(&home, release_at(INSTALLED)).unwrap();
    let adopted = origin(&home).adopted.expect("adopted on first contact");
    assert_eq!(adopted.binary.as_deref(), Some(INSTALLED));
    assert_eq!(adopted.build, "release");
    assert_eq!(std::fs::read(home.join(DB_FILE)).unwrap(), db_before);

    // The first release use stays on record, and a development build never adopts.
    Store::open_as(&home, release_at("/opt/elsewhere/another")).unwrap();
    assert_eq!(
        origin(&home).adopted.unwrap().binary.as_deref(),
        Some(INSTALLED)
    );
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    drop(Store::open(&home).unwrap());
    std::fs::remove_file(home.join(ORIGIN_FILE)).unwrap();
    Store::open_as(&home, DEVELOPMENT).unwrap();
    assert!(origin(&home).adopted.is_none());
}

#[test]
fn schema_v16_upgrade_preserves_data_and_leaves_codex_inbox_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let store = Store::open(&home).unwrap();
    let participant = store.enroll_participant().unwrap();
    let sender = store
        .register_actor(&participant, "migration-sender", "sender", None)
        .unwrap();
    let recipient = store
        .register_actor(&participant, "migration-recipient", "recipient", None)
        .unwrap();
    let grant = store
        .allow_native_outbox(&sender.actor.name, &recipient.actor.name, |_| Ok(()))
        .unwrap();
    let node_id = store.node_id().to_owned();
    drop(store);

    let db_path = home.join(DB_FILE);
    let db = Connection::open(&db_path).unwrap();
    db.execute_batch(
        "DROP TABLE native_ready_policy;
         DROP TABLE native_codex_inbox_latest;
         DROP TABLE native_codex_inbox_policy;
         ALTER TABLE resources DROP COLUMN pid_unverified;
         ALTER TABLE agents DROP COLUMN presence_host;
         ALTER TABLE agents DROP COLUMN presence_pid;
         ALTER TABLE agents DROP COLUMN presence_started;
         ALTER TABLE agents DROP COLUMN last_presence_at;",
    )
    .unwrap();
    db.pragma_update(None, "user_version", 16).unwrap();
    drop(db);

    let store = Store::open(&home).unwrap();
    assert_eq!(version(&db_path), current());
    let db = Connection::open(&db_path).unwrap();
    let node_count: i64 = db
        .query_row(
            "SELECT count(*) FROM nodes WHERE node_id = ?1",
            [&node_id],
            |r| r.get(0),
        )
        .unwrap();
    let grant_count: i64 = db
        .query_row(
            "SELECT count(*) FROM native_outbox_grants WHERE grant_id = ?1",
            [&grant],
            |r| r.get(0),
        )
        .unwrap();
    let policy_count: i64 = db
        .query_row("SELECT count(*) FROM native_codex_inbox_policy", [], |r| {
            r.get(0)
        })
        .unwrap();
    let latest_count: i64 = db
        .query_row("SELECT count(*) FROM native_codex_inbox_latest", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(node_count, 1, "existing node data survives the migration");
    assert_eq!(grant_count, 1, "existing v16 grants survive the migration");
    assert_eq!(policy_count, 0, "fresh Codex inbox policy remains disabled");
    assert_eq!(latest_count, 0, "no native inbox receipt is seeded");
    drop(db);
    drop(store);
}

/// O2: a home made by a development build and later taken over by a release build.
#[test]
fn a_debug_build_does_not_migrate_a_home_a_release_build_has_touched() {
    for touched in ["migrated", "adopted"] {
        let dir = tempfile::tempdir().unwrap();
        let home = older_home(dir.path());
        let stamp = |build: &str| {
            format!(
                r#"{{"version":"0.1.0","build":"{build}","schema":{},"at":"2026-11-01T00:00:00.000Z"}}"#,
                current() - 1
            )
        };
        std::fs::write(
            home.join(ORIGIN_FILE),
            format!(
                r#"{{"created":{},"{touched}":{}}}"#,
                stamp("development"),
                stamp("release")
            ),
        )
        .unwrap();
        let before = files(&home);
        let err = Store::open_as(&home, DEVELOPMENT)
            .err()
            .expect("a release build has had this home");
        assert!(err.to_string().contains("development build"), "{err}");
        assert_eq!(files(&home), before);
    }
}

/// P3-1: a database not in WAL mode keeps its journal mode, and its bytes, when refused.
#[test]
fn a_refused_open_does_not_switch_the_journal_mode() {
    let dir = tempfile::tempdir().unwrap();
    let refusals: [(&str, i64, Build); 3] = [
        ("development build", current() - 1, DEVELOPMENT),
        ("newer", current() + 1, RELEASE),
        ("does not match", 0, RELEASE),
    ];
    for (n, (why, schema, build)) in refusals.into_iter().enumerate() {
        let home = dir.path().join(format!("home{n}"));
        std::fs::create_dir_all(&home).unwrap();
        let db = home.join(DB_FILE);
        let c = Connection::open(&db).unwrap();
        apply_schema(&c, current() - 1).unwrap();
        c.pragma_update(None, "user_version", schema).unwrap();
        drop(c);
        assert_eq!(journal_mode(&db), "delete");
        let before = std::fs::read(&db).unwrap();
        let err = Store::open_as(&home, build).err().expect(why);
        assert!(err.to_string().contains(why), "{err}");
        assert_eq!(
            std::fs::read(&db).unwrap(),
            before,
            "{why}: the file changed"
        );
        assert_eq!(journal_mode(&db), "delete", "{why}");
    }
}

/// P3-4: the record cannot be written, so nothing is migrated and nothing is left behind.
#[test]
fn a_failed_record_write_names_the_file_and_leaves_no_temp_file() {
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    std::fs::create_dir(home.join(ORIGIN_FILE)).unwrap();
    let err = Store::open_as(&home, RELEASE).err().expect("no record");
    let text = err.to_string();
    assert!(
        text.contains(&home.join(ORIGIN_FILE).display().to_string()),
        "{text}"
    );
    assert_eq!(version(&home.join(DB_FILE)), current() - 1);
    let stray: Vec<String> = std::fs::read_dir(&home)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|name| name.ends_with(".tmp"))
        .collect();
    assert!(stray.is_empty(), "{stray:?}");

    // The backup failure names its directory too.
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    std::fs::write(home.join(BACKUP_DIR), "in the way").unwrap();
    let err = Store::open_as(&home, RELEASE).err().expect("no backup");
    assert!(
        err.to_string()
            .contains(&home.join(BACKUP_DIR).display().to_string()),
        "{err}"
    );
}

/// P3-5: `board` and the tool hooks use the quick open.
#[test]
fn quick_opens_refuse_a_schema_the_normal_open_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    drop(Store::open(&home).unwrap());
    let busy = std::time::Duration::from_millis(50);
    Store::open_quick(&home, busy).unwrap();
    Store::open_read_only(&home, busy).unwrap();
    Connection::open(home.join(DB_FILE))
        .unwrap()
        .execute_batch("ALTER TABLE agents ADD COLUMN stray TEXT")
        .unwrap();
    let before = files(&home);
    for err in [
        Store::open_quick(&home, busy).err().expect("quick"),
        Store::open_read_only(&home, busy).err().expect("read-only"),
    ] {
        assert!(err.to_string().contains("does not match"), "{err}");
    }
    assert_eq!(files(&home), before, "a quick open writes nothing");
    let err = Store::open(&home).err().expect("normal");
    assert!(err.to_string().contains("does not match"), "{err}");
}

/// The table check is remembered against SQLite's schema cookie, so opens after the first
/// skip it; any change to the schema moves the cookie and the check runs again.
#[test]
fn a_verified_schema_is_remembered() {
    let cookie = |db: &Path| -> i64 {
        Connection::open(db)
            .unwrap()
            .pragma_query_value(None, "schema_version", |r| r.get(0))
            .unwrap()
    };
    let busy = std::time::Duration::from_millis(50);
    // A new home and a migrated home both carry the mark for the schema they ended at.
    let dir = tempfile::tempdir().unwrap();
    let fresh = dir.path().join("fresh");
    drop(Store::open(&fresh).unwrap());
    let older = older_home(dir.path());
    drop(Store::open_as(&older, RELEASE).unwrap());
    for home in [&fresh, &older] {
        let verified = origin(home).verified.expect("verified");
        assert_eq!(verified.schema, current());
        assert_eq!(verified.cookie, cookie(&home.join(DB_FILE)), "{home:?}");
    }

    // A home with no mark gets one from the first normal open, and no other field moves.
    let mut stripped = origin(&fresh);
    stripped.verified = None;
    std::fs::write(
        fresh.join(ORIGIN_FILE),
        serde_json::to_vec(&stripped).unwrap(),
    )
    .unwrap();
    Store::open_quick(&fresh, busy).unwrap();
    assert!(
        origin(&fresh).verified.is_none(),
        "a quick open writes nothing"
    );
    drop(Store::open(&fresh).unwrap());
    let marked = origin(&fresh);
    assert!(marked.verified.is_some());
    assert_eq!(marked.created, stripped.created);

    // A mark carrying another build's digest is not trusted.
    let mut forged = origin(&fresh);
    Connection::open(fresh.join(DB_FILE))
        .unwrap()
        .execute_batch("ALTER TABLE agents ADD COLUMN stray TEXT")
        .unwrap();
    let mark = forged.verified.as_mut().unwrap();
    mark.cookie = cookie(&fresh.join(DB_FILE));
    mark.digest = "the digest of some other build".into();
    std::fs::write(
        fresh.join(ORIGIN_FILE),
        serde_json::to_vec(&forged).unwrap(),
    )
    .unwrap();
    assert!(Store::open(&fresh).is_err());
    assert!(Store::open_quick(&fresh, busy).is_err());
}

/// P3-7: `backups` as a symlink is neither followed nor chmodded.
#[cfg(unix)]
#[test]
fn a_symlinked_backup_directory_is_not_followed() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    let elsewhere = dir.path().join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::fs::set_permissions(&elsewhere, std::fs::Permissions::from_mode(0o755)).unwrap();
    std::os::unix::fs::symlink(&elsewhere, home.join(BACKUP_DIR)).unwrap();

    let err = Store::open_as(&home, RELEASE).err().expect("refused");
    assert!(err.to_string().contains("symbolic link"), "{err}");
    assert_eq!(version(&home.join(DB_FILE)), current() - 1);
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    let mode = std::fs::metadata(&elsewhere).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o755, "the link's target was chmodded");
}

/// Things kept in `backups` that no build wrote. The last three look like backups but do not
/// have the exact name a build gives one.
const NOT_BACKUPS: [&str; 6] = [
    "notes.txt",
    "by-hand",
    "another-v3-copy.db.bak",
    "another-v10-before-my-experiment.db",
    "another-v4-20260101.db",
    "another-v4-20260101T000000Z-final.db",
];

fn set_mtime(path: &Path, time: std::time::SystemTime) {
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(time).unwrap();
}

/// Old backups as earlier migrations left them, oldest first by the time in their names,
/// plus things that are not ours. The modification times run the other way, so only the
/// names give the right order.
fn seed_backups(home: &Path, count: usize) -> Vec<PathBuf> {
    let dir = home.join(BACKUP_DIR);
    std::fs::create_dir_all(&dir).unwrap();
    for name in NOT_BACKUPS {
        if name == "by-hand" {
            std::fs::create_dir(dir.join(name)).unwrap();
        } else {
            std::fs::write(dir.join(name), "mine").unwrap();
        }
    }
    (0..count)
        .map(|n| {
            let path = dir.join(format!("another-v{}-2026010{}T000000Z.db", n + 1, n + 1));
            std::fs::write(&path, "old backup").unwrap();
            let age = std::time::Duration::from_secs(86_400 * (n as u64 + 1));
            set_mtime(&path, std::time::SystemTime::now() - age);
            path
        })
        .collect()
}

/// The files in `backups` that were not seeded by hand: the backups a build wrote or kept.
fn backup_files(home: &Path) -> Vec<PathBuf> {
    backups(home)
        .into_iter()
        .filter(|p| {
            let name = p.file_name().unwrap().to_string_lossy();
            !NOT_BACKUPS.contains(&name.as_ref())
        })
        .collect()
}

fn assert_hand_made_files_stay(home: &Path) {
    for other in NOT_BACKUPS {
        assert!(
            home.join(BACKUP_DIR).join(other).exists(),
            "{other} is not a backup a build wrote and must stay"
        );
    }
}

/// Retention: the three newest backups stay, newest by the time in the name, and only files
/// with the exact name a build writes are ever deleted.
#[test]
fn only_the_three_newest_backups_are_kept() {
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    let old = seed_backups(&home, 6);
    Store::open_as(&home, RELEASE).unwrap();

    let kept = backup_files(&home);
    assert_eq!(kept.len(), 3, "{kept:?}");
    assert!(old[..4].iter().all(|p| !p.exists()), "the four oldest go");
    assert!(old[4..].iter().all(|p| p.exists()), "{kept:?}");
    assert!(
        kept.iter()
            .any(|p| !old.contains(p) && version(p) == current() - 1),
        "the backup just taken is one of the three"
    );
    assert_hand_made_files_stay(&home);
}

/// P2-2: whatever the clock or the names of older files say, the backup this migration
/// wrote is never the one deleted.
#[test]
fn the_backup_just_taken_is_never_pruned() {
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    let backups_dir = home.join(BACKUP_DIR);
    std::fs::create_dir_all(&backups_dir).unwrap();
    // Five backups that claim to be from 2030, by name and by modification time.
    let future = std::time::SystemTime::now() + std::time::Duration::from_secs(4 * 365 * 86_400);
    let later: Vec<PathBuf> = (1..=5)
        .map(|n| {
            let path = backups_dir.join(format!("another-v{n}-2030010{n}T000000Z.db"));
            std::fs::write(&path, "from a clock set ahead").unwrap();
            set_mtime(&path, future);
            path
        })
        .collect();

    Store::open_as(&home, RELEASE).unwrap();
    assert_eq!(version(&home.join(DB_FILE)), current());
    let kept = backup_files(&home);
    let taken: Vec<&PathBuf> = kept.iter().filter(|p| !later.contains(p)).collect();
    assert_eq!(taken.len(), 1, "{kept:?}");
    assert_eq!(
        version(taken[0]),
        current() - 1,
        "a real, restorable backup"
    );
    assert_eq!(peers(taken[0]), 1);
    assert!(later.iter().all(|p| p.exists()), "{kept:?}");
}

/// A backup whose name is dated in the future (a clock that was wrong once, a file copied
/// in) is left alone: never deleted, and it does not take one of the three places.
#[test]
fn a_backup_dated_in_the_future_is_left_alone_and_takes_no_place() {
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    let old = seed_backups(&home, 3);
    let future = home.join(BACKUP_DIR).join("another-v9-20990101T000000Z.db");
    std::fs::write(&future, "from a clock set ahead").unwrap();

    Store::open_as(&home, RELEASE).unwrap();
    assert!(future.exists(), "a future-dated backup was deleted");
    assert!(!old[0].exists(), "the oldest real backup goes");
    assert!(
        old[1].exists() && old[2].exists(),
        "the two newest real backups stay beside the new one"
    );
    assert_eq!(backup_files(&home).len(), 4, "three, and the future one");
}

/// A migration that fails after its backup was taken rolls the database back, so that
/// backup is a copy of a database that is still there: it is removed again, and it alone.
/// Retrying a failing migration therefore does not fill the disk.
#[test]
fn a_failed_migration_removes_only_the_backup_it_took() {
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    let old = seed_backups(&home, 6);
    // The backup is taken, then the record cannot be written, so the migration rolls back.
    std::fs::create_dir(home.join(ORIGIN_FILE)).unwrap();
    for attempt in 1..=3 {
        let err = Store::open_as(&home, RELEASE).err().expect("no record");
        assert!(err.to_string().contains("could not write"), "{err}");
        assert_eq!(version(&home.join(DB_FILE)), current() - 1);
        assert_eq!(peers(&home.join(DB_FILE)), 1);
        assert!(old.iter().all(|p| p.exists()), "a failed migration pruned");
        assert_eq!(
            backup_files(&home),
            old,
            "attempt {attempt} left its backup behind"
        );
    }
    assert_hand_made_files_stay(&home);

    // Once the cause is gone the migration goes through and keeps its backup.
    std::fs::remove_dir(home.join(ORIGIN_FILE)).unwrap();
    Store::open_as(&home, RELEASE).unwrap();
    assert_eq!(version(&home.join(DB_FILE)), current());
    assert!(backup_files(&home)
        .iter()
        .any(|p| !old.contains(p) && version(p) == current() - 1));
}

/// Ruling 6: a database swapped for one with the same version and the same schema cookie
/// but other tables. The quick open trusts the mark; the next normal open reads the catalog
/// and refuses.
#[test]
fn a_swapped_database_is_caught_by_the_next_normal_open() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    drop(Store::open(&home).unwrap());
    let db = home.join(DB_FILE);
    let c = Connection::open(&db).unwrap();
    let cookie: i64 = c
        .pragma_query_value(None, "schema_version", |r| r.get(0))
        .unwrap();
    c.execute_batch("ALTER TABLE agents ADD COLUMN stray TEXT")
        .unwrap();
    c.pragma_update(None, "schema_version", cookie).unwrap();
    drop(c);
    assert_eq!(origin(&home).verified.unwrap().cookie, cookie);
    let busy = std::time::Duration::from_millis(50);
    Store::open_quick(&home, busy).expect("the mark still vouches for it");
    let db_before = std::fs::read(&db).unwrap();

    let err = Store::open(&home).err().expect("the normal open checks");
    assert!(err.to_string().contains("does not match"), "{err}");
    assert!(Store::open_as(&home, RELEASE).is_err());

    // The refusal takes the mark away, so quick opens and hooks stop accepting the
    // database too. Nothing else in the record changes, and the database is not written.
    let after = origin(&home);
    assert!(after.verified.is_none(), "the mark outlived the refusal");
    assert!(after.created.is_some());
    assert_eq!(std::fs::read(&db).unwrap(), db_before);
    for err in [
        Store::open_quick(&home, busy).err().expect("quick"),
        Store::open_read_only(&home, busy).err().expect("read-only"),
    ] {
        assert!(err.to_string().contains("does not match"), "{err}");
    }
}

/// P2-4: the quick open's refusal of an older schema says what a normal open would really
/// do, so the hook log does not promise a migration that will be refused.
#[test]
fn the_quick_open_says_what_a_normal_open_would_do() {
    let busy = std::time::Duration::from_millis(50);
    // A home this development build will not migrate.
    let dir = tempfile::tempdir().unwrap();
    let home = older_home(dir.path());
    let text = Store::open_quick(&home, busy).err().unwrap().to_string();
    assert!(
        text.contains("development build") && text.contains("--dev-migrate"),
        "{text}"
    );
    assert!(!text.contains("a normal open migrates it"), "{text}");
    assert_eq!(
        Store::refusal(&home).as_deref(),
        Some(text.as_str()),
        "hooks log the same reason"
    );

    // A home it will migrate: the old advice is true and stays.
    record(&home, "development");
    let text = Store::open_quick(&home, busy).err().unwrap().to_string();
    assert!(text.contains("a normal open migrates it"), "{text}");
    assert_eq!(Store::refusal(&home), None);
}

/// P3-7: the refusal says where the schema differs.
#[test]
fn a_mismatch_names_the_tables_that_differ() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    drop(Store::open(&home).unwrap());
    Connection::open(home.join(DB_FILE))
        .unwrap()
        .execute_batch(
            "ALTER TABLE agents ADD COLUMN stray TEXT;
             CREATE TABLE extra (id INTEGER);",
        )
        .unwrap();
    let text = Store::open(&home).err().expect("refused").to_string();
    assert!(
        text.contains("a different build changed it") && text.contains("agents, extra"),
        "{text}"
    );
    let seen = Store::inspect(&home, std::time::Duration::from_secs(2)).unwrap();
    assert_eq!(seen.differs, ["agents", "extra"]);
}

fn row_counts(db: &Connection) -> Vec<(String, i64)> {
    let names: Vec<String> = db
        .prepare(
            "SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
             ORDER BY name",
        )
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    names
        .into_iter()
        .map(|n| {
            let count = db
                .query_row(&format!("SELECT count(*) FROM \"{n}\""), [], |r| r.get(0))
                .unwrap();
            (n, count)
        })
        .collect()
}

/// A9 (D92, schema v13). A home from the build before holds were scoped to a checkout: a
/// live hold in worktree A, a wait in worktree B recorded against it while holds still
/// reached across worktrees, and a wait in A's own checkout against the same hold.
#[test]
fn upgrade_drops_cross_checkout_blocks() {
    // The schema this migration made. Later migrations follow it.
    const SCOPED: i64 = 13;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    let main = root.join("shop");
    fake_checkout(&main, Some("git@example.com:me/shop.git"));
    let worktree = |name: &str| -> PathBuf {
        let wt = root.join(name);
        fake_worktree(&main, &wt);
        std::fs::create_dir_all(wt.join("src")).unwrap();
        wt
    };
    let (a, b) = (worktree("wt-a"), worktree("wt-b"));
    let home = root.join("home");
    let db_path = home.join(DB_FILE);
    let path = |p: &Path| p.to_string_lossy().into_owned();

    let store = Store::open_as(&home, RELEASE).unwrap().unguarded_repair();
    for (name, program) in [
        ("alice", Program::Claude),
        ("bob", Program::Codex),
        ("carol", Program::Grok),
    ] {
        store
            .register_agent(RegisterAgent {
                name: name.into(),
                program,
                project: None,
                model: None,
                description: None,
            })
            .unwrap();
    }
    let [pa, pb, pa_src] = [a.clone(), b.clone(), a.join("src")]
        .map(|dir| store.ensure_project("test", &path(&dir)).unwrap());
    fn edit(store: &Store, agent: &str, project: &Project, file: &str) -> EditGuard {
        store
            .guard_edit(agent, &project.abs_path, &[file.into()], "auto")
            .unwrap()
    }
    let held = edit(&store, "alice", &pa, "src/a.rs").held.remove(0);
    // The wait in A's own checkout is a real one.
    assert_eq!(edit(&store, "carol", &pa, "src/a.rs").conflicts.len(), 1);
    // Mail, a request and a queue item, to find again after the upgrade.
    store
        .send_message(SendMessage {
            from: "bob".into(),
            to: vec!["alice".into()],
            subject: "before the upgrade".into(),
            body: "body".into(),
            request: Some(NewRequest::default()),
            ..Default::default()
        })
        .unwrap();
    store
        .queue_propose(
            &QueueCaller::agent("bob"),
            ProposeItem {
                title: "before the upgrade".into(),
                ..Default::default()
            },
        )
        .unwrap();
    drop(store);

    // Take the home back one schema: no checkout column, the older key rules, and the wait
    // from worktree B that the build of that schema recorded against the hold in A.
    let db = Connection::open(&db_path).unwrap();
    db.execute_batch(
        "DROP TABLE native_ready_policy;
         DROP TABLE native_codex_inbox_latest;
        DROP TABLE native_codex_inbox_policy;
        DROP TABLE native_outbox_grants;
        DROP TABLE lease_projections;
        DROP TABLE actor_operations;
        DROP TABLE contract_receipts;
        DROP TABLE right_leases;
        DROP TABLE contract_actors;
        DROP TABLE session_scopes;
        DROP TABLE contract_participants;
        DROP TABLE fed_request_nonces;
        ALTER TABLE resources DROP COLUMN pid_unverified;
        ALTER TABLE agents DROP COLUMN presence_host;
        ALTER TABLE agents DROP COLUMN presence_pid;
        ALTER TABLE agents DROP COLUMN presence_started;
        ALTER TABLE agents DROP COLUMN last_presence_at;
        ALTER TABLE project_repos DROP COLUMN checkout",
    )
    .unwrap();
    db.pragma_update(None, "user_version", SCOPED - 1).unwrap();
    let current_keys: i64 = db
        .query_row(
            "SELECT count(*) FROM project_repos WHERE repo_key LIKE 'v4:%'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(current_keys, 3, "the three projects are linked");
    // Worktree A's row as the older build wrote it. The other two keep the current key
    // version: a row the version raise alone would never recompute.
    db.execute(
        "UPDATE project_repos SET repo_key = 'v2:' || substr(repo_key, 4) WHERE project_id = ?1",
        [&pa.project_id],
    )
    .unwrap();
    db.execute(
        "INSERT INTO hold_waits (agent_id, project_id, path, blockers, holder_id, retry_at,
           backoff_seconds)
         SELECT (SELECT agent_id FROM agents WHERE name = 'bob'), ?1, path, blockers, holder_id,
           retry_at, backoff_seconds FROM hold_waits",
        [&pb.project_id],
    )
    .unwrap();
    let hold_row = |db: &Connection| -> (String, String, i64, i64, Option<i64>) {
        db.query_row(
            "SELECT project_id, pattern, ttl_seconds, expires_at, released_at FROM holds
             WHERE hold_id = ?1",
            [&held.hold_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
        )
        .unwrap()
    };
    let blockers = |db: &Connection| -> Vec<(String, String)> {
        db.prepare(
            "SELECT a.name, w.blockers FROM hold_waits w JOIN agents a USING (agent_id)
             ORDER BY a.name",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    let one = format!("[\"{}\"]", held.hold_id);
    assert_eq!(
        blockers(&db),
        [("bob".into(), one.clone()), ("carol".into(), one.clone())]
    );
    let (hold_before, rows_before) = (hold_row(&db), row_counts(&db));
    drop(db);

    // The upgrade: a backup of the old schema first, then one additive step. The legacy
    // names below act through the explicit operator repair handle.
    let store = Store::open_as(&home, RELEASE).unwrap().unguarded_repair();
    let db = Connection::open(&db_path).unwrap();
    assert_eq!(version(&db_path), current());
    let saved = backups(&home);
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!(version(&saved[0]), SCOPED - 1);
    for (name, count) in &rows_before {
        let expected = if name == "hold_waits" { 0 } else { *count };
        assert_eq!(
            row_counts(&db).iter().find(|(n, _)| n == name).unwrap().1,
            expected,
            "durable rows survive; legacy waits are disposed at contract cutover"
        );
    }
    assert_eq!(
        db.query_row("SELECT count(*) FROM fed_request_nonces", [], |r| r
            .get::<_, i64>(0))
            .unwrap(),
        0
    );
    assert_eq!(hold_before.4, None);
    let migrated_hold = hold_row(&db);
    assert_eq!(
        (
            migrated_hold.0.clone(),
            migrated_hold.1.clone(),
            migrated_hold.2,
            migrated_hold.3
        ),
        (
            hold_before.0.clone(),
            hold_before.1.clone(),
            hold_before.2,
            hold_before.3
        )
    );
    assert!(
        migrated_hold.4.is_some(),
        "legacy ownership is never adopted by name"
    );
    assert!(blockers(&db).is_empty());
    let checkouts = |db: &Connection| -> Vec<(String, String)> {
        db.prepare(
            "SELECT p.slug, r.checkout FROM project_repos r JOIN projects p USING (project_id)
             ORDER BY p.slug",
        )
        .unwrap()
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
    };
    assert!(
        checkouts(&db).iter().all(|(_, c)| c.is_empty()),
        "nothing is computed by the migration itself"
    );

    // A fresh checkout follows the checkout rule immediately. Cutover does not
    // send notices for disposed legacy waits.
    let held = edit(&store, "alice", &pa, "src/a.rs").held.remove(0);
    assert_eq!(edit(&store, "carol", &pa, "src/a.rs").conflicts.len(), 1);
    let one = format!("[\"{}\"]", held.hold_id);
    let unread = |agent: &str| {
        store
            .inbox(
                agent,
                InboxQuery {
                    unread_only: true,
                    urgent_only: false,
                    limit: 10,
                },
            )
            .unwrap()
            .messages
    };
    let pings = |db: &Connection| -> i64 {
        db.query_row(
            "SELECT count(*) FROM messages WHERE subject LIKE 'Hold free:%'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(pings(&db), 0, "opening the home sends nothing");
    store.sweep().unwrap();
    assert_eq!(pings(&db), 0);
    let mail = unread("bob");
    assert!(mail.is_empty(), "{mail:?}");
    assert!(unread("carol").is_empty());
    assert_eq!(blockers(&db), [("carol".into(), one)]);
    store.sweep().unwrap();
    assert!(unread("bob").is_empty());
    assert_eq!(hold_row(&db), migrated_hold);
    // The new rule from the first command: bob edits in B, carol is still stopped in A.
    assert!(edit(&store, "bob", &pb, "src/a.rs").conflicts.is_empty());
    assert_eq!(edit(&store, "carol", &pa, "src/a.rs").conflicts.len(), 1);

    // The checkout is filled on first use. Worktree A's row had the older key version; the
    // row of the project at A's `src` already carries the current one with an empty
    // checkout, and it still blocks through the top-level project, in both directions.
    let a_real = path(&resolve_existing(&a));
    let b_real = path(&resolve_existing(&b));
    let filled = checkouts(&db);
    assert!(
        filled.contains(&("wt-a".into(), a_real.clone())),
        "{filled:?}"
    );
    assert!(filled.contains(&("wt-b".into(), b_real)), "{filled:?}");
    let src_row = |db: &Connection| -> (String, String) {
        db.query_row(
            "SELECT repo_key, checkout FROM project_repos WHERE project_id = ?1",
            [&pa_src.project_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    let (key, checkout) = src_row(&db);
    assert!(key.starts_with("v4:"), "{key}");
    assert_eq!(checkout, "", "not used yet");
    let stopped = edit(&store, "bob", &pa_src, "a.rs");
    assert_eq!(stopped.conflicts.len(), 1, "src/a.rs is alice's, in wt-a");
    assert_eq!(stopped.conflicts[0].held.hold_id, held.hold_id);
    assert_eq!(src_row(&db), (key.clone(), a_real.clone()));
    // The reverse: the holder sits in the project whose row has no checkout yet.
    assert!(edit(&store, "bob", &pa_src, "lib.rs").conflicts.is_empty());
    db.execute(
        "UPDATE project_repos SET checkout = '' WHERE project_id = ?1",
        [&pa_src.project_id],
    )
    .unwrap();
    let stopped = edit(&store, "carol", &pa, "src/lib.rs");
    assert_eq!(stopped.conflicts.len(), 1);
    assert_eq!(stopped.conflicts[0].held.agent, "bob");
    assert_eq!(src_row(&db), (key, a_real));
}

/// D115 / schema v19: a v18 home keeps its queue rows, the pre-migration backup is a
/// complete v18 database (the rollback copy), and a keyed delegate can then admit a
/// security item that the v18 CHECK would have refused.
#[test]
fn a_v18_home_upgrades_and_a_delegate_can_admit_a_security_item() {
    // v20 adds resources.pid_unverified and v21 adds agent presence columns. The fixture
    // below drops both additions, so a v18 fixture built from a current home is still exact.
    assert_eq!(
        current(),
        21,
        "this test is the v18 upgrade through v19; recheck the schema number at merge"
    );
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    // The legacy names below act through the explicit repair handle (SPEC-B7).
    let store = Store::open(&home).unwrap().unguarded_repair();
    for name in ["ann", "arch"] {
        store
            .register_agent(RegisterAgent {
                name: name.into(),
                program: Program::Claude,
                project: None,
                model: None,
                description: None,
            })
            .unwrap();
    }
    let made = store
        .queue_delegate_add(&QueueCaller::Owner, "arch")
        .unwrap();
    let arch = QueueCaller::Agent {
        agent: "arch".into(),
        admit_key: Some(made.key),
    };
    let proposed = store
        .queue_propose(
            &QueueCaller::agent("ann"),
            ProposeItem {
                title: "a leak".into(),
                kind: QueueKind::Security,
                scope: Some("M1".into()),
                done_when: Some("the leak is closed".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let work = store
        .queue_propose(
            &QueueCaller::agent("ann"),
            ProposeItem {
                title: "ordinary work".into(),
                scope: Some("M1".into()),
                done_when: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .queue_admit(&arch, &work.label, AdmitItem::default())
        .unwrap();
    let by_owner = store
        .queue_propose(
            &QueueCaller::agent("ann"),
            ProposeItem {
                title: "owner-admitted leak".into(),
                kind: QueueKind::Security,
                scope: Some("M1".into()),
                done_when: Some("closed".into()),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .queue_admit(&QueueCaller::Owner, &by_owner.label, AdmitItem::default())
        .unwrap();
    let work_seq = work.seq;
    let proposed_label = proposed.label.clone();
    let work_label = work.label.clone();
    let by_owner_label = by_owner.label.clone();
    drop(store);

    let db_path = home.join(DB_FILE);
    let db = Connection::open(&db_path).unwrap();
    // SQLite ignores a foreign_keys change inside a transaction, and
    // execute_batch is one transaction, so turn FKs off first. Otherwise
    // DROP TABLE queue_items fails if another table references it.
    db.pragma_update(None, "foreign_keys", "OFF").unwrap();
    db.execute_batch(
        r#"
CREATE TABLE queue_items_v18 (
    seq             INTEGER PRIMARY KEY AUTOINCREMENT,
    item_id         TEXT NOT NULL UNIQUE,
    node_id         TEXT NOT NULL REFERENCES nodes(node_id),
    state           TEXT NOT NULL CHECK (state IN ('proposed','ready','claimed','done')),
    kind            TEXT NOT NULL CHECK (kind IN ('work','security','data_loss')),
    title           TEXT NOT NULL,
    body            TEXT NOT NULL DEFAULT '',
    scope           TEXT,
    done_condition  TEXT,
    priority        INTEGER NOT NULL DEFAULT 2 CHECK (priority IN (1, 2)),
    for_agent       TEXT REFERENCES agents(agent_id),
    skip_agent      TEXT REFERENCES agents(agent_id),
    proposed_by     TEXT REFERENCES agents(agent_id),
    proposed_at     INTEGER NOT NULL,
    admit_authority TEXT CHECK (admit_authority IN ('owner','delegate')),
    admitted_by     TEXT REFERENCES agents(agent_id),
    admitted_at     INTEGER,
    claimer_id      TEXT REFERENCES agents(agent_id),
    claimed_at      INTEGER,
    claim_session   TEXT,
    outcome         TEXT CHECK (outcome IN ('completed','rejected')),
    result_summary  TEXT,
    result_kind     TEXT CHECK (result_kind IN ('pr','commit','file')),
    result_ref      TEXT,
    closed_by       TEXT REFERENCES agents(agent_id),
    closed_at       INTEGER,
    updated_at      INTEGER NOT NULL,
    CHECK (state NOT IN ('ready','claimed') OR (admit_authority IS NOT NULL
           AND admitted_at IS NOT NULL AND scope IS NOT NULL AND done_condition IS NOT NULL)),
    CHECK (admit_authority IS NULL OR (admit_authority = 'delegate') = (admitted_by IS NOT NULL)),
    CHECK (kind = 'work' OR admit_authority IS NULL OR admit_authority = 'owner'),
    CHECK ((state = 'claimed') = (claimer_id IS NOT NULL)),
    CHECK ((state = 'done') = (outcome IS NOT NULL)),
    CHECK (outcome IS NOT 'completed' OR (result_summary IS NOT NULL
           AND result_kind IS NOT NULL AND result_ref IS NOT NULL AND admitted_at IS NOT NULL))
);
INSERT INTO queue_items_v18 SELECT * FROM queue_items;
DROP TABLE queue_items;
ALTER TABLE queue_items_v18 RENAME TO queue_items;
CREATE INDEX queue_ready   ON queue_items(state, priority, admitted_at, seq);
CREATE INDEX queue_claimed ON queue_items(claimer_id) WHERE state = 'claimed';
ALTER TABLE resources DROP COLUMN pid_unverified;
ALTER TABLE agents DROP COLUMN presence_host;
ALTER TABLE agents DROP COLUMN presence_pid;
ALTER TABLE agents DROP COLUMN presence_started;
ALTER TABLE agents DROP COLUMN last_presence_at;
"#,
    )
    .unwrap();
    db.pragma_update(None, "foreign_keys", "ON").unwrap();
    db.pragma_update(None, "user_version", 18).unwrap();
    let sql: String = db
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'queue_items'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        sql.contains("kind = 'work' OR admit_authority IS NULL OR admit_authority = 'owner'"),
        "the fixture is a true v18 table: {sql}"
    );
    let err = db
        .execute(
            "UPDATE queue_items SET kind = 'security' WHERE seq = ?1",
            [work_seq],
        )
        .expect_err("v18 refuses a delegate-admitted security row");
    assert!(err.to_string().contains("CHECK"), "{err}");
    drop(db);
    assert_eq!(version(&db_path), 18);

    let store = Store::open(&home).unwrap().unguarded_repair();
    assert_eq!(version(&db_path), current());
    let kept = backups(&home);
    assert_eq!(kept.len(), 1, "{kept:?}");
    assert_eq!(version(&kept[0]), 18, "the backup is the v18 home");
    let backup_sql: String = Connection::open(&kept[0])
        .unwrap()
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'queue_items'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        backup_sql
            .contains("kind = 'work' OR admit_authority IS NULL OR admit_authority = 'owner'"),
        "the rollback copy still has the v18 CHECK: {backup_sql}"
    );
    assert_eq!(
        store.queue_item(&proposed_label).unwrap().state,
        QueueState::Proposed
    );
    assert_eq!(store.queue_item(&work_label).unwrap().kind, QueueKind::Work);
    assert_eq!(
        store.queue_item(&by_owner_label).unwrap().kind,
        QueueKind::Security
    );
    let after = Connection::open(&db_path).unwrap();
    let after_sql: String = after
        .query_row(
            "SELECT sql FROM sqlite_master WHERE type = 'table' AND name = 'queue_items'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        !after_sql
            .contains("kind = 'work' OR admit_authority IS NULL OR admit_authority = 'owner'"),
        "v19 drops the owner-only CHECK: {after_sql}"
    );
    after
        .execute(
            "UPDATE queue_items SET kind = 'security' WHERE seq = ?1",
            [work_seq],
        )
        .unwrap();
    // The probe only shows the v18 CHECK is gone. Put the work row back so
    // admitted_by_delegate lists only the item the delegate actually admits.
    after
        .execute(
            "UPDATE queue_items SET kind = 'work' WHERE seq = ?1",
            [work_seq],
        )
        .unwrap();
    drop(after);
    let admitted = store
        .queue_admit(
            &arch,
            &proposed_label,
            AdmitItem {
                reason: Some("the leak is real".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(admitted.state, QueueState::Ready);
    assert_eq!(admitted.admitted.as_ref().unwrap().authority, "delegate");
    let list = store.queue_needs_owner().unwrap();
    assert_eq!(
        list.admitted_by_delegate
            .recent
            .iter()
            .map(|i| i.label.as_str())
            .collect::<Vec<_>>(),
        [proposed_label.as_str()]
    );
}

/// Milliseconds since the Unix epoch, for fixture rows a real-clock store reads.
fn wall_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
}

/// An empty WAL home at exactly schema `version`, with no build record.
fn home_at(home: &Path, version: i64) {
    std::fs::create_dir_all(home).unwrap();
    let conn = Connection::open(home.join(DB_FILE)).unwrap();
    conn.pragma_update(None, "journal_mode", "WAL").unwrap();
    apply_schema(&conn, version).unwrap();
}

#[test]
fn upgrade_from_the_previous_schema_adds_agent_presence_columns() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    home_at(&home, current() - 1);
    Store::open_as(&home, RELEASE).unwrap();
    let db = Connection::open(home.join(DB_FILE)).unwrap();
    let columns: Vec<String> = db
        .prepare("PRAGMA table_info(agents)")
        .unwrap()
        .query_map([], |row| row.get(1))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for name in [
        "presence_host",
        "presence_pid",
        "presence_started",
        "last_presence_at",
    ] {
        assert!(
            columns.iter().any(|column| column == name),
            "missing {name}"
        );
    }
}

const RES: &str = "01RESOURCERESOURCERESOURC";
const RES_PID: u32 = 4242;

/// A local node, one agent and one registered resource (pid [`RES_PID`]) with one lease
/// that expires `ttl_ms` after its last renewal. `released_at` None leaves the lease live,
/// as a pre-cutover home has it.
fn seed_resource(db: &Path, lease_renewed: i64, ttl_ms: i64, released_at: Option<i64>) {
    let c = Connection::open(db).unwrap();
    let node = "01LOCALLOCALLOCALLOCALLOCA";
    c.execute(
        "INSERT INTO nodes (node_id, display_name, role, is_local, created_at) VALUES (?1, 'here', 'home', 1, 1)",
        [node],
    )
    .unwrap();
    c.execute(
        "INSERT INTO agents (agent_id, node_id, name, program, status, created_at, updated_at, event_id, address)
         VALUES ('01AGENTAGENTAGENTAGENTAGEN', ?1, 'alice', 'claude', 'active', 1, 1, 'e-agent', 'alice')",
        [node],
    )
    .unwrap();
    c.execute(
        "INSERT INTO resources (resource_id, node_id, kind, name, pid, mode, created_at, event_id)
         VALUES (?1, ?2, 'long_job', 'dev server', ?3, 'exclusive', ?4, 'e-res')",
        rusqlite::params![RES, node, RES_PID, lease_renewed - 1_000],
    )
    .unwrap();
    c.execute(
        "INSERT INTO resource_leases (lease_id, resource_id, node_id, agent_id, role, ttl_seconds,
           created_at, renewed_at, expires_at, released_at, release_reason)
         VALUES ('01LEASELEASELEASELEASELEAS', ?1, ?2, '01AGENTAGENTAGENTAGENTAGEN', 'owner', ?8,
           ?3, ?4, ?5, ?6, ?7)",
        rusqlite::params![
            RES,
            node,
            lease_renewed - 1_000,
            lease_renewed,
            lease_renewed + ttl_ms,
            released_at,
            released_at.map(|_| "contract_cutover"),
            ttl_ms / 1_000,
        ],
    )
    .unwrap();
}

fn lapsed_at(db: &Path) -> Option<i64> {
    Connection::open(db)
        .unwrap()
        .query_row(
            "SELECT lapsed_at FROM resources WHERE resource_id = ?1",
            [RES],
            |r| r.get(0),
        )
        .unwrap()
}

/// After the upgrade the resource is listed as lapsed, with a lapse time no earlier than the
/// upgrade itself: the old rows cannot say when the resource really lapsed, so the grace
/// period starts at the upgrade. Its pid was recorded before the upgrade and nothing ties it
/// to the process that holds that number now, so no confirmed reap stops it, even with no
/// grace period at all.
fn assert_lapsed_from_upgrade_and_not_stoppable(store: &Store, before_open: i64, what: &str) {
    let db = store.db_path().unwrap();
    let stamp = lapsed_at(db).expect("lapsed_at is stamped");
    assert!(
        stamp >= before_open,
        "{what}: lapsed_at {stamp} is earlier than the upgrade at {before_open}"
    );
    let resource = store
        .lapsed_resources()
        .unwrap()
        .into_iter()
        .find(|r| r.resource_id == RES)
        .expect("the resource is listed as lapsed");
    assert!(resource.lapsed_since.is_some(), "{what}: {resource:?}");
    let lapsed_for = store.lapsed_for_ms(RES).unwrap().expect("lapsed_for_ms");
    assert!(lapsed_for < 600_000, "{what}: lapsed for {lapsed_for} ms");
    assert!(
        store.resource_pid_unverified(RES).unwrap(),
        "{what}: the migrated pid is marked unverified"
    );
    for grace in [600, 0] {
        let mut stopped = false;
        let result = store.guarded_reap(Some(RES), RES_PID, grace, "test", || {
            stopped = true;
            Ok(true)
        });
        assert!(result.is_err(), "{what}: grace {grace}s reap refused");
        assert!(!stopped, "{what}: grace {grace}s never called stop");
    }
    assert!(
        store.lapsed_for_ms(RES).unwrap().is_some(),
        "{what}: the resource is still lapsed, not released"
    );
}

/// Gemini P2-1 (#329 review): migration 15 ends every live resource lease at cutover and
/// leaves `lapsed_at` NULL. Migration 20 stamps it. A lease renewed 20 minutes before the
/// upgrade, with a day left, was live at cutover: the default 10-minute grace must not
/// already have passed when the upgrade ends (#336 review P1-1).
#[test]
fn a_lease_live_at_cutover_starts_its_grace_at_the_upgrade() {
    for from in [13, 14] {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        home_at(&home, from);
        let renewed = wall_ms() - 20 * 60_000;
        seed_resource(&home.join(DB_FILE), renewed, 24 * 3_600_000, None);

        let before_open = wall_ms();
        let store = Store::open_as(&home, RELEASE).unwrap();
        assert_eq!(version(&home.join(DB_FILE)), current(), "from v{from}");
        assert_lapsed_from_upgrade_and_not_stoppable(&store, before_open, &format!("v{from}"));
    }
}

/// Homes already upgraded past migration 15 by a build without the stamp (the v18 and v19
/// tester builds) have such a resource with `lapsed_at` NULL. The cutover wrote the lease's
/// last renewal as its release time, which says nothing about when the resource lapsed, so
/// the stamp is the upgrade's time and not that release (#336 review P1-1).
#[test]
fn an_already_upgraded_home_gets_a_conservative_lapsed_at() {
    for from in 15..20 {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        home_at(&home, from);
        let renewed = wall_ms() - 20 * 60_000;
        seed_resource(&home.join(DB_FILE), renewed, 24 * 3_600_000, Some(renewed));
        assert_eq!(lapsed_at(&home.join(DB_FILE)), None, "the v{from} fixture");

        let before_open = wall_ms();
        let store = Store::open_as(&home, RELEASE).unwrap();
        assert_eq!(version(&home.join(DB_FILE)), current(), "from v{from}");
        assert_lapsed_from_upgrade_and_not_stoppable(&store, before_open, &format!("v{from}"));
    }
}

/// A resource registered with no pid also gets its stamp, and is not marked: there is no
/// pid to verify, and reap already refuses it for having none.
#[test]
fn a_migrated_resource_without_a_pid_is_stamped_but_not_marked() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    home_at(&home, 19);
    let db = home.join(DB_FILE);
    let renewed = wall_ms() - 20 * 60_000;
    seed_resource(&db, renewed, 24 * 3_600_000, Some(renewed));
    Connection::open(&db)
        .unwrap()
        .execute("UPDATE resources SET pid = NULL", [])
        .unwrap();

    let before_open = wall_ms();
    let store = Store::open_as(&home, RELEASE).unwrap();
    assert!(lapsed_at(&db).expect("stamped") >= before_open);
    assert!(!store.resource_pid_unverified(RES).unwrap());
}

/// The backfill touches only resources with no lease left: a live one, a released one and
/// one already stamped keep what they had. The pid mark is scoped to the rows this upgrade
/// stamps: a resource already stamped before the upgrade keeps its pid unmarked even when
/// that pid was recorded before the upgrade (#336 rv3 P1-1; the README says so).
#[test]
fn the_backfill_leaves_live_released_and_stamped_resources_alone() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    home_at(&home, 19);
    let db = home.join(DB_FILE);
    // A live lease: renewed a minute ago with a day left.
    let renewed = wall_ms() - 60_000;
    seed_resource(&db, renewed, 24 * 3_600_000, None);
    let c = Connection::open(&db).unwrap();
    for (id, lapsed, released, pid) in [
        ("01RELEASEDRELEASEDRELEASED", None, Some(5_i64), None),
        (
            "01STAMPEDSTAMPEDSTAMPEDSTA",
            Some(7_i64),
            None,
            Some(4_242_i64),
        ),
    ] {
        c.execute(
            "INSERT INTO resources (resource_id, node_id, kind, name, mode, created_at, event_id, lapsed_at, released_at, pid)
             SELECT ?1, node_id, 'long_job', ?1, 'shared', 1, 'e', ?2, ?3, ?4 FROM nodes WHERE is_local = 1",
            rusqlite::params![id, lapsed, released, pid],
        )
        .unwrap();
    }
    drop(c);

    let store = Store::open_as(&home, RELEASE).unwrap();
    for id in [
        RES,
        "01RELEASEDRELEASEDRELEASED",
        "01STAMPEDSTAMPEDSTAMPEDSTA",
    ] {
        assert!(!store.resource_pid_unverified(id).unwrap(), "{id}");
    }
    drop(store);
    let c = Connection::open(&db).unwrap();
    let row = |id: &str| -> (Option<i64>, Option<i64>) {
        c.query_row(
            "SELECT lapsed_at, released_at FROM resources WHERE resource_id = ?1",
            [id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap()
    };
    assert_eq!(
        row(RES),
        (None, None),
        "a resource with a live lease is not lapsed"
    );
    assert_eq!(row("01RELEASEDRELEASEDRELEASED"), (None, Some(5)));
    assert_eq!(row("01STAMPEDSTAMPEDSTAMPEDSTA"), (Some(7), None));
}
