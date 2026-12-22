use another_core::{
    AgentEnvelope, AgentOperation, CheckoutRight, CompatibilityAction, EditOutcome, Store,
    SubjectKind,
};

#[test]
fn presence_renewal_emits_no_lease_renewed_event_while_file_renewal_does() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let participant = store.enroll_participant().unwrap();
    let actor = store
        .register_actor(&participant, "root-1", "claude", None)
        .unwrap();

    // Activity renews the presence lease.
    store.actor_activity(&actor.proof).unwrap();
    let after_presence = store
        .events(500)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "lease.renewed")
        .count();
    assert_eq!(
        after_presence, 0,
        "presence renewal must not bloat the events table with lease.renewed rows"
    );

    // File checkout + admitted edit completion must still emit lease.renewed.
    let file_path = dir.path().join("src.rs").to_string_lossy().into_owned();
    let checkout = store
        .agent_contract(AgentEnvelope {
            major: 1,
            minor: 0,
            request_id: "checkout-1".into(),
            required_features: vec![],
            operation: AgentOperation::Checkout {
                actor: actor.proof.clone(),
                checkout: CheckoutRight {
                    subject_kind: SubjectKind::File,
                    subject_key: file_path.clone(),
                    ttl_seconds: Some(120),
                },
            },
        })
        .unwrap();
    assert!(
        checkout["result"].is_object(),
        "checkout should succeed: {checkout}"
    );

    store
        .begin_actor_edit(&actor.proof, "call-1", &[file_path], Some(120))
        .unwrap();
    store
        .complete_actor_edit(&actor.proof, "call-1", EditOutcome::Success)
        .unwrap();

    let after_file = store
        .events(500)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind == "lease.renewed")
        .count();
    assert!(
        after_file >= 1,
        "file lease renewal should still emit lease.renewed"
    );
}

#[test]
fn stop_continuation_budget_resets_after_session_resume() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let participant = store.enroll_participant().unwrap();
    let sender = store
        .register_actor(&participant, "sender-1", "sender", None)
        .unwrap();
    let receiver = store
        .register_actor(&participant, "recv-1", "receiver", None)
        .unwrap();

    let send_one = |n: usize| {
        let out = store
            .agent_contract(AgentEnvelope {
                major: 1,
                minor: 0,
                request_id: format!("send-{n}"),
                required_features: vec![],
                operation: AgentOperation::Compatibility {
                    actor: sender.proof.clone(),
                    action: CompatibilityAction::Send {
                        to: vec![receiver.actor.name.clone()],
                        subject: format!("msg {n}"),
                        body: format!("body {n}"),
                        create_request: false,
                        due_in_seconds: None,
                    },
                },
            })
            .unwrap();
        assert!(out["result"].is_object(), "send failed: {out}");
    };

    // Exhaust all 3 stop continuations in epoch 1.
    for i in 1..=3 {
        send_one(i);
        let got = store
            .take_actor_new_mail(&receiver.proof, "stop", Some("claude"), 5)
            .unwrap();
        assert_eq!(
            got.items.len(),
            1,
            "stop #{i} in epoch 1 should deliver mail"
        );
    }
    // 4th stop in epoch 1 must be capped.
    send_one(4);
    let capped = store
        .take_actor_new_mail(&receiver.proof, "stop", Some("claude"), 5)
        .unwrap();
    assert!(
        capped.items.is_empty(),
        "4th stop in epoch 1 must be capped"
    );

    // End epoch 1 and resume into epoch 2.
    store.end_actor_session(&receiver.proof, "end-1").unwrap();
    let resumed = store.resume_actor(&receiver.proof, None).unwrap();
    assert_eq!(resumed.actor.session_epoch, 2);

    // Epoch 2 gets a fresh Stop continuation budget (delivering msg 4).
    let after_resume = store
        .take_actor_new_mail(&resumed.proof, "stop", Some("claude"), 5)
        .unwrap();
    assert_eq!(
        after_resume.items.len(),
        1,
        "resumed session epoch 2 must have a fresh Stop continuation budget"
    );
}

#[test]
fn store_open_on_current_db_needs_no_write_lock_and_checkpoints_wal() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    assert!(store.checkpoint_wal(false).unwrap());
    assert!(store.checkpoint_wal(true).unwrap());

    // Hold a SQLite write lock on a separate connection.
    let db_path = dir.path().join(another_core::DB_FILE);
    let writer = rusqlite::Connection::open(&db_path).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE;").unwrap();

    // Opening a current, already-signed database should succeed immediately on the
    // read-only fast path without waiting for the writer's lock.
    let opened = Store::open(dir.path());
    writer.execute_batch("ROLLBACK;").unwrap();
    assert!(
        opened.is_ok(),
        "Store::open on a current DB should not require a write lock: {:?}",
        opened.err()
    );
}
