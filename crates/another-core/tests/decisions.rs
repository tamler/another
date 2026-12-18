use another_core::{
    test_support, AgentEnvelope, AgentOperation, Clock, CompatibilityAction, Perm, RequestStatus,
    Store, MAX_SUBJECT_CHARS,
};
use std::sync::atomic::Ordering;

#[test]
fn concurrent_answer_and_sweep_commit_one_terminal_event() {
    let home = tempfile::tempdir().unwrap();
    let (clock, now) = Clock::manual(1_800_000_000_000);
    let worker_store = Store::open_with_clock(home.path(), clock.clone()).unwrap();
    let dispatcher = Store::open_with_clock(home.path(), clock).unwrap();
    let worker = worker_store.join_actor("worker").unwrap();
    let request = worker_store
        .ask_decision(&worker.proof, "owner", "Which build?", Some("A"), Some(1))
        .unwrap();
    let barrier = std::sync::Barrier::new(2);
    let answered = std::thread::scope(|scope| {
        let sweep = scope.spawn(|| {
            barrier.wait();
            now.fetch_add(1000, Ordering::SeqCst);
            dispatcher.expire_decisions().unwrap();
        });
        barrier.wait();
        let answer = worker_store.answer_decision(None, &request.request_id, "B");
        sweep.join().unwrap();
        answer
    });
    let result = worker_store.request(&request.request_id).unwrap();
    match answered {
        Ok(_) => assert_eq!(result.note.as_deref(), Some("B")),
        Err(another_core::Error::Conflict(_)) => assert_eq!(result.note.as_deref(), Some("A")),
        Err(e) => panic!("unexpected error: {e}"),
    }
    assert_eq!(
        worker_store
            .events(100)
            .unwrap()
            .iter()
            .filter(|e| matches!(e.kind.as_str(), "decision.answered" | "decision.timed_out"))
            .count(),
        1
    );
}

#[test]
fn self_addressed_decisions_are_refused() {
    let (clock, _) = Clock::manual(1_800_000_000_000);
    let store = Store::open_in_memory(clock).unwrap();
    let worker = store.join_actor("worker").unwrap();
    let err = store
        .ask_decision(&worker.proof, &worker.actor.name, "Proceed?", None, None)
        .unwrap_err();
    assert_eq!(err.code(), "invalid");
    assert!(err
        .to_string()
        .contains("decision addressee must be another local actor or owner"));
}

#[test]
fn deadline_is_exclusive_even_before_dispatch() {
    let (clock, now) = Clock::manual(1_800_000_000_000);
    let store = Store::open_in_memory(clock).unwrap();
    let worker = store.join_actor("worker").unwrap();
    let bot = store.join_actor("bot").unwrap();
    let request = store
        .ask_decision(
            &worker.proof,
            &bot.actor.name,
            "Proceed?",
            Some("hold"),
            Some(5),
        )
        .unwrap();
    let id = &request.request_id;
    assert!(store.expire_request_from_dashboard(id).is_err());
    now.fetch_add(5000, Ordering::SeqCst);
    assert!(store.answer_decision(Some(&bot.proof), id, "yes").is_err());
    assert_eq!(store.expire_decisions().unwrap(), 0);
    let result = store.request(id).unwrap();
    assert_eq!(result.status, RequestStatus::Cancelled);
    assert_eq!(result.note.as_deref(), Some("hold"));
    assert!(store.answer_decision(None, id, "yes").is_err());
    assert_eq!(
        store
            .events(100)
            .unwrap()
            .iter()
            .filter(|e| e.kind == "decision.timed_out")
            .count(),
        1
    );
}

#[test]
fn only_one_answer_is_mailed_and_ordinary_claims_cannot_take_over() {
    let (clock, now) = Clock::manual(1_800_000_000_000);
    let store = Store::open_in_memory(clock).unwrap();
    let worker = store.join_actor("worker").unwrap();
    let bot = store.join_actor("bot").unwrap();
    let other = store.join_actor("other").unwrap();
    let request = store
        .ask_decision(&worker.proof, &bot.actor.name, "Proceed?", None, Some(1))
        .unwrap();
    let id = &request.request_id;
    assert!(store
        .agent_contract(AgentEnvelope {
            major: 1,
            minor: 0,
            request_id: "ordinary-claim".into(),
            required_features: vec![],
            operation: AgentOperation::Compatibility {
                actor: bot.proof.clone(),
                action: CompatibilityAction::ClaimRequest {
                    request_id: id.clone()
                },
            },
        })
        .is_err());
    assert!(store
        .answer_decision(Some(&other.proof), id, "yes")
        .is_err());
    let mut forged = bot.proof.clone();
    forged.secret.clear();
    assert!(store.answer_decision(Some(&forged), id, "yes").is_err());
    assert!(store.answer_decision(Some(&bot.proof), id, " ").is_err());
    let result = store.answer_decision(Some(&bot.proof), id, "wait").unwrap();
    assert_eq!(result.status, RequestStatus::Done);
    assert!(store.answer_decision(Some(&bot.proof), id, "yes").is_err());
    assert!(store.answer_decision(None, id, "yes").is_err());
    now.fetch_add(1000, Ordering::SeqCst);
    assert_eq!(store.expire_decisions().unwrap(), 0);
    let inbox = store
        .actor_inbox(&worker.proof, Default::default())
        .unwrap();
    assert_eq!(inbox.messages.len(), 1);
    let reply = &inbox.messages[0].message;
    assert_eq!(reply.body, "wait");
    assert_eq!(reply.from, bot.actor.name);
    assert_eq!(reply.reply_to.as_ref(), Some(&request.message_id));
    assert_eq!(reply.thread_id, request.thread_id);
}

#[test]
fn timeout_mails_the_worker_on_the_original_thread() {
    let (clock, now) = Clock::manual(1_800_000_000_000);
    let store = Store::open_in_memory(clock).unwrap();
    let worker = store.join_actor("worker").unwrap();
    let bot = store.join_actor("bot").unwrap();
    let request = store
        .ask_decision(
            &worker.proof,
            &bot.actor.name,
            "Proceed?",
            Some("hold"),
            Some(1),
        )
        .unwrap();
    now.fetch_add(1000, Ordering::SeqCst);
    assert_eq!(store.expire_decisions().unwrap(), 1);
    let request = store.request(&request.request_id).unwrap();
    assert_eq!(request.status, RequestStatus::Cancelled);
    assert_eq!(request.note.as_deref(), Some("hold"));
    let inbox = store
        .actor_inbox(&worker.proof, Default::default())
        .unwrap();
    assert_eq!(inbox.messages.len(), 1);
    let reply = &inbox.messages[0].message;
    assert_eq!(reply.from, bot.actor.name);
    assert_eq!(reply.reply_to.as_deref(), Some(request.message_id.as_str()));
    assert_eq!(reply.thread_id, request.thread_id);
    assert!(
        reply.body.contains("cancelled without approval"),
        "{}",
        reply.body
    );
    assert!(
        reply.body.contains("Recorded default: hold"),
        "{}",
        reply.body
    );
}

#[test]
fn timeout_accepts_a_300_character_question() {
    let (clock, now) = Clock::manual(1_800_000_000_000);
    let store = Store::open_in_memory(clock).unwrap();
    let worker = store.join_actor("worker").unwrap();
    let bot = store.join_actor("bot").unwrap();
    let question = "Q".repeat(MAX_SUBJECT_CHARS);
    let request = store
        .ask_decision(
            &worker.proof,
            &bot.actor.name,
            &question,
            Some("hold"),
            Some(1),
        )
        .unwrap();

    now.fetch_add(1000, Ordering::SeqCst);
    assert_eq!(store.expire_decisions().unwrap(), 1);

    let timed_out = store.request(&request.request_id).unwrap();
    assert_eq!(timed_out.status, RequestStatus::Cancelled);
    let inbox = store
        .actor_inbox(&worker.proof, Default::default())
        .unwrap();
    let reply = &inbox.messages[0].message;
    assert_eq!(reply.subject.chars().count(), MAX_SUBJECT_CHARS);
    assert!(reply
        .subject
        .starts_with(&format!("Decision {} timed out: ", request.request_id)));
}

#[test]
fn owner_timeout_mail_is_attributed_to_system() {
    let (clock, now) = Clock::manual(1_800_000_000_000);
    let store = Store::open_in_memory(clock).unwrap();
    let worker = store.join_actor("worker").unwrap();
    let request = store
        .ask_decision(&worker.proof, "owner", "Proceed?", Some("hold"), Some(1))
        .unwrap();

    now.fetch_add(1000, Ordering::SeqCst);
    assert_eq!(store.expire_decisions().unwrap(), 1);

    let inbox = store
        .actor_inbox(&worker.proof, Default::default())
        .unwrap();
    assert_eq!(inbox.messages.len(), 1);
    let reply = &inbox.messages[0].message;
    let timeout_event = store
        .events(100)
        .unwrap()
        .into_iter()
        .find(|event| {
            event.kind == "message.sent"
                && event.payload["subject"] == reply.subject
                && event.payload["reply_to"] == request.message_id
        })
        .expect("timeout mail event");
    assert_eq!(timeout_event.actor, "system");
}

#[test]
fn decision_events_never_leave_the_node() {
    let dir = tempfile::tempdir().unwrap();
    let node = |name: &str| {
        let (clock, now) = Clock::manual(1_800_000_000_000);
        let store = Store::open_with_clock(&dir.path().join(name), clock).unwrap();
        store.set_node_name(name).unwrap();
        (store, now)
    };
    let (hub, _) = node("hub");
    let (spoke, now) = node("spoke");
    test_support::pair(&hub, &spoke, &[Perm::ReadFeed]);
    let worker = spoke.join_actor("worker").unwrap();
    let bot = spoke.join_actor("bot").unwrap();
    let answered = spoke
        .ask_decision(
            &worker.proof,
            &bot.actor.name,
            "Which build?",
            None,
            Some(60),
        )
        .unwrap();
    spoke
        .answer_decision(Some(&bot.proof), &answered.request_id, "B")
        .unwrap();
    spoke
        .ask_decision(&worker.proof, "owner", "Wait?", Some("hold"), Some(1))
        .unwrap();
    now.fetch_add(1000, Ordering::SeqCst);
    assert_eq!(spoke.expire_decisions().unwrap(), 1);

    let decision_events = spoke
        .events(100)
        .unwrap()
        .into_iter()
        .filter(|e| e.kind.starts_with("decision."))
        .count();
    assert_eq!(decision_events, 4);

    let (outbound, _) = spoke.outbound_events(0, 1000).unwrap();
    let pulled = hub.pull_for(spoke.node_id(), 0, 1000).unwrap().events;
    for events in [&outbound, &pulled] {
        let leaked: Vec<&str> = events
            .iter()
            .filter(|e| e.kind.starts_with("decision."))
            .map(|e| e.kind.as_str())
            .collect();
        assert!(leaked.is_empty(), "{leaked:?}");
    }
}

#[test]
fn owner_is_not_an_actor_named_owner_and_can_also_answer_for_a_bot() {
    let (clock, _) = Clock::manual(1_800_000_000_000);
    let store = Store::open_in_memory(clock).unwrap();
    let worker = store.join_actor("worker").unwrap();
    let bot = store.join_actor("owner").unwrap();
    for to in ["owner", &bot.actor.name] {
        let request = store
            .ask_decision(&worker.proof, to, "Which build?", None, None)
            .unwrap();
        if to == "owner" {
            assert!(store
                .answer_decision(Some(&bot.proof), &request.request_id, "A")
                .is_err());
        }
        let answered = store
            .answer_decision(None, &request.request_id, "B")
            .unwrap();
        assert_eq!(answered.note.as_deref(), Some("B"));
        assert_eq!(answered.status, RequestStatus::Done);
    }
    let inbox = store
        .actor_inbox(&worker.proof, Default::default())
        .unwrap();
    assert_eq!(inbox.messages.len(), 2);
    assert!(inbox.messages.iter().all(|m| m.message.body == "B"));
}
