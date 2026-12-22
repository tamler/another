use std::sync::atomic::Ordering;

use another_core::{
    AgentEnvelope, AgentOperation, Clock, CompatibilityAction, Store, MSG_BACKLOG_CAP,
    MSG_RATE_PER_RECIPIENT,
};

fn send_actor(
    store: &Store,
    actor: &another_core::ActorProof,
    req_id: &str,
    to: &str,
    subject: &str,
    body: &str,
) -> another_core::Result<serde_json::Value> {
    store.agent_contract(AgentEnvelope {
        major: 1,
        minor: 0,
        request_id: req_id.into(),
        required_features: vec![],
        operation: AgentOperation::Compatibility {
            actor: actor.clone(),
            action: CompatibilityAction::Send {
                to: vec![to.into()],
                subject: subject.into(),
                body: body.into(),
                create_request: false,
                due_in_seconds: None,
            },
        },
    })
}

#[test]
fn ordered_inbox_cursor_paginates_oldest_first_and_rejects_foreign_and_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let alice = store.join_actor("alice").unwrap();
    let bob = store.join_actor("bob").unwrap();
    let carol = store.join_actor("carol").unwrap();

    for i in 1..=3 {
        send_actor(
            &store,
            &alice.proof,
            &format!("send-{i}"),
            &bob.actor.name,
            &format!("sub-{i}"),
            &format!("body-{i}"),
        )
        .unwrap();
    }

    let page1 = store
        .actor_inbox_after(&bob.proof, None, 2, false, false)
        .unwrap();
    assert_eq!(page1.messages.len(), 2);
    assert_eq!(page1.messages[0].message.subject, "sub-1");
    assert_eq!(page1.messages[1].message.subject, "sub-2");
    assert!(page1.has_more);
    assert!(page1.messages[0].read_at.is_none());
    let cur1 = page1.next_cursor.as_deref().expect("cursor 1");

    // Foreign recipient cursor is rejected with CURSOR_FOREIGN.
    let foreign = store
        .actor_inbox_after(&carol.proof, Some(cur1), 10, false, false)
        .unwrap_err();
    assert!(
        foreign.to_string().contains("CURSOR_FOREIGN"),
        "expected CURSOR_FOREIGN, got {foreign}"
    );

    // Invalid cursor is rejected with CURSOR_INVALID.
    let invalid = store
        .actor_inbox_after(&bob.proof, Some("!!!not-valid!!!"), 10, false, false)
        .unwrap_err();
    assert!(
        invalid.to_string().contains("CURSOR_INVALID"),
        "expected CURSOR_INVALID, got {invalid}"
    );

    // Second page continues strictly after cursor 1.
    let page2 = store
        .actor_inbox_after(&bob.proof, Some(cur1), 2, false, false)
        .unwrap();
    assert_eq!(page2.messages.len(), 1);
    assert_eq!(page2.messages[0].message.subject, "sub-3");
    assert!(!page2.has_more);
    let cur2 = page2.next_cursor.as_deref().expect("cursor 2");

    // Third page returns empty and preserves cursor 2.
    let page3 = store
        .actor_inbox_after(&bob.proof, Some(cur2), 2, false, false)
        .unwrap();
    assert!(page3.messages.is_empty());
    assert!(!page3.has_more);
    assert_eq!(page3.next_cursor.as_deref(), Some(cur2));

    // Read state remained untouched (still 3 unread).
    let inbox = store
        .actor_inbox(
            &bob.proof,
            another_core::InboxQuery {
                limit: 10,
                unread_only: true,
                urgent_only: false,
            },
        )
        .unwrap();
    assert_eq!(inbox.unread, 3);
}

#[test]
fn loop_guard_enforces_repeat_rate_and_backlog_while_preserving_request_id_idempotency() {
    let dir = tempfile::tempdir().unwrap();
    let (clock, now) = Clock::manual(1_800_000_000_000);
    let store = Store::open_with_clock(dir.path(), clock).unwrap();
    let alice = store.join_actor("alice").unwrap();
    let bob = store.join_actor("bob").unwrap();

    // 1. Send once, replay with SAME request_id -> idempotent receipt, NOT MSG_REPEAT.
    let first = send_actor(
        &store,
        &alice.proof,
        "req-idem",
        &bob.actor.name,
        "hi",
        "same",
    )
    .unwrap();
    let replay = send_actor(
        &store,
        &alice.proof,
        "req-idem",
        &bob.actor.name,
        "hi",
        "same",
    )
    .unwrap();
    assert_eq!(
        first["result"]["projection"]["message_id"],
        replay["result"]["projection"]["message_id"]
    );

    // 2. Identical content with a NEW request_id within 60s -> MSG_REPEAT + message.refused event.
    let repeat_err = send_actor(
        &store,
        &alice.proof,
        "req-dup",
        &bob.actor.name,
        "hi",
        "same",
    )
    .unwrap_err();
    assert!(
        repeat_err.to_string().contains("MSG_REPEAT"),
        "expected MSG_REPEAT, got {repeat_err}"
    );
    assert_eq!(store.recent_message_refusals(600_000).unwrap(), 1);

    // 3. Per-recipient rate cap (20/minute). Already sent 1; send 19 more unique messages.
    for i in 2..=MSG_RATE_PER_RECIPIENT {
        send_actor(
            &store,
            &alice.proof,
            &format!("rate-{i}"),
            &bob.actor.name,
            &format!("s-{i}"),
            &format!("b-{i}"),
        )
        .unwrap();
    }
    let rate_err = send_actor(
        &store,
        &alice.proof,
        "rate-over",
        &bob.actor.name,
        "s-over",
        "b-over",
    )
    .unwrap_err();
    assert!(
        rate_err.to_string().contains("MSG_RATE_LIMITED"),
        "expected MSG_RATE_LIMITED, got {rate_err}"
    );

    // 4. Advance clock past rate window and fill unread backlog to MSG_BACKLOG_CAP (50).
    let mut sent = MSG_RATE_PER_RECIPIENT;
    while sent < MSG_BACKLOG_CAP {
        now.fetch_add(65_000, Ordering::SeqCst);
        let batch = (MSG_BACKLOG_CAP - sent).min(MSG_RATE_PER_RECIPIENT);
        for j in 0..batch {
            sent += 1;
            send_actor(
                &store,
                &alice.proof,
                &format!("backlog-{sent}-{j}"),
                &bob.actor.name,
                &format!("bl-{sent}"),
                &format!("body-{sent}"),
            )
            .unwrap();
        }
    }
    now.fetch_add(65_000, Ordering::SeqCst);
    let backlog_err = send_actor(
        &store,
        &alice.proof,
        "backlog-over",
        &bob.actor.name,
        "bl-over",
        "body-over",
    )
    .unwrap_err();
    assert!(
        backlog_err.to_string().contains("MSG_BACKLOG"),
        "expected MSG_BACKLOG, got {backlog_err}"
    );
    assert!(store.recent_message_refusals(600_000).unwrap() >= 3);
}

#[test]
fn thread_reply_after_finds_first_reply_from_other_actor() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let alice = store.join_actor("alice").unwrap();
    let bob = store.join_actor("bob").unwrap();

    let sent = send_actor(
        &store,
        &alice.proof,
        "q-1",
        &bob.actor.name,
        "status?",
        "ready?",
    )
    .unwrap();
    let qid = sent["result"]["projection"]["message_id"]
        .as_str()
        .unwrap()
        .to_string();
    let tid = sent["result"]["projection"]["thread_id"]
        .as_str()
        .unwrap()
        .to_string();

    assert!(store
        .actor_thread_reply_after(&alice.proof, &tid, &qid)
        .unwrap()
        .is_none());

    // Bob replies in thread.
    store
        .agent_contract(AgentEnvelope {
            major: 1,
            minor: 0,
            request_id: "r-1".into(),
            required_features: vec![],
            operation: AgentOperation::Compatibility {
                actor: bob.proof.clone(),
                action: CompatibilityAction::Reply {
                    message_id: qid.clone(),
                    body: "yes, ready".into(),
                },
            },
        })
        .unwrap();

    let reply = store
        .actor_thread_reply_after(&alice.proof, &tid, &qid)
        .unwrap()
        .expect("reply should be found");
    assert_eq!(reply.body, "yes, ready");
    assert_eq!(reply.thread_id, tid);
}
