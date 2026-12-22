use std::process::Command;

use another_core::Store;
use serde_json::Value;

#[test]
fn remove_joined_dry_run_and_db_compact_dry_run_work_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let old_bot = store.join_actor("old-bot").unwrap();
    let recent_bot = store.join_actor("recent-bot").unwrap();

    // Backdate `old-bot` by 10 days (> 7d) and `recent-bot` by 1 day (< 7d).
    let db = rusqlite::Connection::open(dir.path().join(another_core::DB_FILE)).unwrap();
    let ten_days_ago = store.now() - 10 * 86_400_000;
    let one_day_ago = store.now() - 86_400_000;
    db.execute(
        "UPDATE contract_actors SET last_actor_activity_at = ?1 WHERE actor_id = ?2",
        rusqlite::params![ten_days_ago, old_bot.actor.actor_id],
    )
    .unwrap();
    db.execute(
        "UPDATE contract_actors SET last_actor_activity_at = ?1 WHERE actor_id = ?2",
        rusqlite::params![one_day_ago, recent_bot.actor.actor_id],
    )
    .unwrap();
    drop(db);

    // `another needs` recommends `another remove-joined --owner -- ...` for stale joined actors.
    let needs = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["--json", "needs"])
        .env("ANOTHER_HOME", dir.path())
        .output()
        .unwrap();
    assert!(needs.status.success());
    let needs_json: Value = serde_json::from_slice(&needs.stdout).unwrap();
    let row = needs_json["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["kind"] == "joined_stale")
        .expect("joined_stale row");
    let steps = row["next"].as_array().unwrap();
    assert!(
        steps
            .iter()
            .filter_map(Value::as_str)
            .any(|s| s.contains("another remove-joined --owner -- ")),
        "expected remove-joined hint in needs next steps: {steps:?}"
    );

    // `remove-joined --away-older-than 7d --dry-run` selects only `old-bot` (10d), not `recent-bot` (1d).
    let dry_rm = Command::new(env!("CARGO_BIN_EXE_another"))
        .args([
            "--json",
            "remove-joined",
            "--away-older-than",
            "7d",
            "--dry-run",
        ])
        .env("ANOTHER_HOME", dir.path())
        .output()
        .unwrap();
    assert!(
        dry_rm.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&dry_rm.stderr)
    );
    let rm_json: Value = serde_json::from_slice(&dry_rm.stdout).unwrap();
    assert_eq!(rm_json["dry_run"], true);
    assert_eq!(rm_json["count"], 1);
    assert_eq!(rm_json["actors"][0]["name"], old_bot.actor.name);

    // Single-actor dry-run rejects a non-joined native actor.
    let participant = store.enroll_participant().unwrap();
    let native = store
        .register_actor(&participant, "native-1", "native-claude", None)
        .unwrap();
    let dry_native = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["remove-joined", &native.actor.name, "--dry-run"])
        .env("ANOTHER_HOME", dir.path())
        .output()
        .unwrap();
    assert!(!dry_native.status.success());

    // Without `--owner`, mutating `remove-joined` and `db compact` are refused.
    let refused_rm = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["remove-joined", "--away-older-than", "7d"])
        .env("ANOTHER_HOME", dir.path())
        .output()
        .unwrap();
    assert!(!refused_rm.status.success());

    let refused_compact = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["db", "compact"])
        .env("ANOTHER_HOME", dir.path())
        .output()
        .unwrap();
    assert!(!refused_compact.status.success());

    // `db compact --dry-run` works cleanly without `--owner`.
    let dry_compact = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["--json", "db", "compact", "--dry-run"])
        .env("ANOTHER_HOME", dir.path())
        .output()
        .unwrap();
    assert!(
        dry_compact.status.success(),
        "stderr={}",
        String::from_utf8_lossy(&dry_compact.stderr)
    );
    let compact_json: Value = serde_json::from_slice(&dry_compact.stdout).unwrap();
    assert_eq!(compact_json["dry_run"], true);
    assert!(compact_json["before_bytes"].as_u64().unwrap() > 0);
}
