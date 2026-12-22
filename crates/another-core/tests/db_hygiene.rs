use std::sync::atomic::Ordering;

use another_core::{
    AgentEnvelope, AgentOperation, AuditRecord, CheckoutRight, Clock, CompactOptions,
    CompatibilityAction, EditOutcome, Store, SubjectKind,
};

const DAY_MS: i64 = 86_400_000;

#[test]
fn stale_joined_actors_bulk_removal_retires_only_old_away_actors() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, now) = Clock::manual(1_800_000_000_000);
    let store = Store::open_with_clock(dir.path(), clock).unwrap();
    // Register two joined actors at t=0.
    let old = store.join_actor("old-away").unwrap();
    let fresh = store.join_actor("still-live").unwrap();

    // Advance 10 days; heartbeat `fresh` so only `old` is away for ~10 days.
    now.fetch_add(10 * DAY_MS, Ordering::SeqCst);
    store.actor_heartbeat(&fresh.proof).unwrap();

    let preview = store.stale_joined_actors(7 * DAY_MS).unwrap();
    assert_eq!(preview.len(), 1);
    assert_eq!(preview[0].actor_id, old.actor.actor_id);

    let removed = store.remove_joined_actors_away(7 * DAY_MS, None).unwrap();
    assert_eq!(removed.len(), 1);
    assert_eq!(removed[0].actor_id, old.actor.actor_id);

    // `fresh` remains open and `old` is gone from joined_actors.
    let remaining = store.joined_actors().unwrap();
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].actor_id, fresh.actor.actor_id);
}

#[test]
fn compact_prunes_old_operational_rows_and_preserves_messages_and_backups() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, now) = Clock::manual(1_800_000_000_000);
    let store = Store::open_with_clock(dir.path(), clock).unwrap();
    let participant = store.enroll_participant().unwrap();
    let sender = store
        .register_actor(&participant, "sender-1", "sender", None)
        .unwrap();
    let receiver = store
        .register_actor(&participant, "recv-1", "receiver", None)
        .unwrap();

    // Send a message (must survive compaction).
    let sent = store
        .agent_contract(AgentEnvelope {
            major: 1,
            minor: 0,
            request_id: "send-keep".into(),
            required_features: vec![],
            operation: AgentOperation::Compatibility {
                actor: sender.proof.clone(),
                action: CompatibilityAction::Send {
                    to: vec![receiver.actor.name.clone()],
                    subject: "important".into(),
                    body: "keep me".into(),
                    create_request: false,
                    due_in_seconds: None,
                },
            },
        })
        .unwrap();
    assert!(sent["result"].is_object());

    // Record an old audit row and a completed edit operation + ended session.
    store
        .record_audit(AuditRecord {
            operation: "test.op".into(),
            outcome: "ok".into(),
            detail: Some("old audit".into()),
            ..Default::default()
        })
        .unwrap();
    let file_path = dir.path().join("a.rs").to_string_lossy().into_owned();
    store
        .agent_contract(AgentEnvelope {
            major: 1,
            minor: 0,
            request_id: "checkout-1".into(),
            required_features: vec![],
            operation: AgentOperation::Checkout {
                actor: sender.proof.clone(),
                checkout: CheckoutRight {
                    subject_kind: SubjectKind::File,
                    subject_key: file_path.clone(),
                    ttl_seconds: Some(120),
                },
            },
        })
        .unwrap();
    store
        .begin_actor_edit(&sender.proof, "op-1", &[file_path], Some(120))
        .unwrap();
    store
        .complete_actor_edit(&sender.proof, "op-1", EditOutcome::Success)
        .unwrap();
    let ended = store.end_actor_session(&sender.proof, "end-1").unwrap();
    assert!(!ended.is_empty());

    // Advance 40 days and retire the sender so old rows pass both 30d audit and 7d ended thresholds.
    now.fetch_add(40 * DAY_MS, Ordering::SeqCst);
    // Write one fresh audit row that must survive.
    store
        .record_audit(AuditRecord {
            operation: "test.fresh".into(),
            outcome: "ok".into(),
            detail: Some("fresh audit".into()),
            ..Default::default()
        })
        .unwrap();

    // Advance epoch 1 -> 2 on sender earlier so superseded epoch 1 receipts are eligible,
    // while keeping the latest lease generation intact on non-retired actors.
    let dry = store
        .compact(CompactOptions {
            audit_older_than_ms: 30 * DAY_MS,
            ended_older_than_ms: 7 * DAY_MS,
            dry_run: true,
        })
        .unwrap();
    assert!(dry.dry_run);
    assert!(dry.backup_path.is_none());
    assert_eq!(dry.pruned.audit_log, 1);
    assert_eq!(dry.pruned.completed_operations, 1);

    let real = store
        .compact(CompactOptions {
            audit_older_than_ms: 30 * DAY_MS,
            ended_older_than_ms: 7 * DAY_MS,
            dry_run: false,
        })
        .unwrap();
    assert!(!real.dry_run);
    assert!(real.wal_truncated);
    assert!(real.vacuum_error.is_none());
    let backup = real.backup_path.as_deref().expect("backup path recorded");
    assert!(std::path::Path::new(backup).is_file());
    assert_eq!(real.pruned, dry.pruned);

    // Message and fresh audit row are intact.
    let inbox = store
        .actor_inbox(
            &receiver.proof,
            another_core::InboxQuery {
                limit: 10,
                unread_only: true,
                urgent_only: false,
            },
        )
        .unwrap();
    assert_eq!(inbox.messages.len(), 1);
    assert_eq!(inbox.messages[0].message.subject, "important");

    let audits = store.audit_log(10).unwrap();
    assert_eq!(audits.len(), 1);
    assert_eq!(audits[0].operation, "test.fresh");

    // `session.end` receipt survived compaction so idempotent replay still returns the same
    // result, whereas non-session-close object receipts from the closed session were pruned.
    let replayed = store.end_actor_session(&sender.proof, "end-1").unwrap();
    assert_eq!(replayed, ended);
}

#[test]
fn compact_rotates_old_compact_backups_and_prunes_closed_session_object_receipts() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, now) = Clock::manual(1_800_000_000_000);
    let store = Store::open_with_clock(dir.path(), clock).unwrap();

    let participant = store.enroll_participant().unwrap();
    let actor = store
        .register_actor(&participant, "claude-1", "native-claude", None)
        .unwrap();
    // Write a non-session-close object receipt via Checkout, then close the session via
    // `end_actor_session` (which writes an array receipt).
    let file_path = dir.path().join("b.rs").to_string_lossy().into_owned();
    store
        .agent_contract(AgentEnvelope {
            major: 1,
            minor: 0,
            request_id: "checkout-close-1".into(),
            required_features: vec![],
            operation: AgentOperation::Checkout {
                actor: actor.proof.clone(),
                checkout: CheckoutRight {
                    subject_kind: SubjectKind::File,
                    subject_key: file_path,
                    ttl_seconds: Some(120),
                },
            },
        })
        .unwrap();
    store.end_actor_session(&actor.proof, "close-1").unwrap();

    // Advance 10 days past the 7d cutoff; the closed session's non-close object receipt
    // (`hb-1`) must be pruned while `close-1` (array) stays for idempotent replay.
    now.fetch_add(10 * DAY_MS, Ordering::SeqCst);
    let report = store
        .compact(CompactOptions {
            audit_older_than_ms: 14 * DAY_MS,
            ended_older_than_ms: 7 * DAY_MS,
            dry_run: false,
        })
        .unwrap();
    assert!(
        report.pruned.old_receipts >= 1,
        "expected closed-session non-close receipt to be pruned: {report:?}"
    );
    // `session.end` replay still succeeds idempotently.
    store.end_actor_session(&actor.proof, "close-1").unwrap();

    // Plant a manual backup, lookalike files with impossible dates or invalid ULIDs, and a
    // future-dated compact backup; none of them may be counted or deleted by rotation.
    let backup_dir = dir.path().join("backups");
    let manual = backup_dir.join("manual-keep.db");
    let bad_date =
        backup_dir.join("another-compact-v20-20260230T000000Z-01ARZ3NDEKTSV4RRFFQ69G5FAV.db");
    let bad_ulid =
        backup_dir.join("another-compact-v20-20260101T000000Z-IIIIIIIIIIIIIIIIIIIIIIIIII.db");
    let future =
        backup_dir.join("another-compact-v20-20990101T000000Z-01ARZ3NDEKTSV4RRFFQ69G5FAV.db");
    std::fs::write(&manual, b"manual").unwrap();
    std::fs::write(&bad_date, b"bad-date").unwrap();
    std::fs::write(&bad_ulid, b"bad-ulid").unwrap();
    std::fs::write(&future, b"future").unwrap();

    // Run 4 more compactions at distinct timestamps (5 total); only 3 compact backups dated
    // <= now should remain alongside the manual, lookalike, and future-dated files.
    for _ in 0..4 {
        now.fetch_add(60_000, Ordering::SeqCst);
        store
            .compact(CompactOptions {
                audit_older_than_ms: 14 * DAY_MS,
                ended_older_than_ms: 7 * DAY_MS,
                dry_run: false,
            })
            .unwrap();
    }

    let entries: Vec<String> = std::fs::read_dir(&backup_dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    assert!(entries.iter().any(|n| n == "manual-keep.db"));
    assert!(entries
        .iter()
        .any(|n| n == "another-compact-v20-20260230T000000Z-01ARZ3NDEKTSV4RRFFQ69G5FAV.db"));
    assert!(entries
        .iter()
        .any(|n| n == "another-compact-v20-20260101T000000Z-IIIIIIIIIIIIIIIIIIIIIIIIII.db"));
    assert!(entries
        .iter()
        .any(|n| n == "another-compact-v20-20990101T000000Z-01ARZ3NDEKTSV4RRFFQ69G5FAV.db"));
    let normal_compact_count = entries
        .iter()
        .filter(|n| {
            n.starts_with("another-compact-v")
                && !n.contains("20990101T000000Z")
                && !n.contains("20260230T000000Z")
                && !n.contains("IIIIIIIIIIIIIIIIIIIIIIIIII")
                && n.ends_with(".db")
        })
        .count();
    assert_eq!(
        normal_compact_count, 3,
        "expected exactly 3 rotated compact backups, got {entries:?}"
    );
}
