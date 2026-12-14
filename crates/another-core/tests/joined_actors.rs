use std::sync::atomic::Ordering;

use another_core::{AgentEnvelope, AgentOperation, CheckoutRight, Clock, Store, SubjectKind};

#[test]
fn a_joined_actor_goes_stale_and_recovers_without_transport() {
    let start = 1_800_000_000_000;
    let (clock, now) = Clock::manual(start);
    let store = Store::open_in_memory(clock).unwrap();
    let joined = store.join_actor("shell").unwrap();
    let proof = &joined.proof;
    let file = tempfile::NamedTempFile::new().unwrap();
    let lease = store
        .checkout_right(
            proof,
            "file",
            CheckoutRight {
                subject_kind: SubjectKind::File,
                subject_key: file.path().to_string_lossy().into_owned(),
                ttl_seconds: None,
            },
        )
        .unwrap();
    assert!(store.transport_sessions().unwrap().is_empty());
    assert!(store.right_leases().unwrap().iter().any(|right| {
        right.subject_kind == SubjectKind::Presence && right.owner_actor_id == proof.actor_id
    }));
    let view = || {
        store
            .joined_actors_with_thresholds(15, 30)
            .unwrap()
            .remove(0)
    };
    assert_eq!(view().last_actor_activity_at, start);
    now.store(start + 15_000, Ordering::SeqCst);
    assert_eq!(view().stale_since, Some(start + 15_000));

    let mut invalid = proof.clone();
    invalid.secret.clear();
    assert!(store.actor_heartbeat(&invalid).is_err());
    assert!(view().stale);
    store.actor_heartbeat(proof).unwrap();
    assert!(!view().stale);
    assert_eq!(view().last_actor_activity_at, start + 15_000);
    assert_eq!(
        store
            .right_leases()
            .unwrap()
            .into_iter()
            .find(|right| right.lease_id == lease.lease_id)
            .unwrap()
            .expires_at,
        lease.expires_at
    );
}

#[test]
fn status_heartbeat_and_declared_work_progress_are_independent() {
    let start = 1_800_000_000_000;
    let (clock, now) = Clock::manual(start);
    let store = Store::open_in_memory(clock).unwrap();
    let joined = store.join_actor("shell").unwrap();
    let proof = &joined.proof;
    let view = || {
        store
            .joined_actors_with_thresholds(15, 30)
            .unwrap()
            .remove(0)
    };
    assert!(store.actor_progress(proof).is_err());
    store.set_actor_work(proof, Some("Job")).unwrap();
    now.store(start + 25_000, Ordering::SeqCst);
    store.actor_heartbeat(proof).unwrap();
    store.set_actor_status(proof, "Working\nnow").unwrap();
    store.set_actor_work(proof, Some("Job")).unwrap();
    now.store(start + 30_000, Ordering::SeqCst);
    let hung = view();
    assert_eq!(hung.status.as_deref(), Some("Working now"));
    assert_eq!(hung.hung_since, Some(start + 30_000));
    assert_eq!(hung.last_actor_activity_at, start + 25_000);
    store.actor_progress(proof).unwrap();
    assert!(!view().hung);
    assert_eq!(view().last_progress_at, Some(start + 30_000));
    assert_eq!(view().last_actor_activity_at, start + 30_000);

    store.end_actor_session(proof, "close").unwrap();
    assert!(store
        .joined_actors_with_thresholds(15, 30)
        .unwrap()
        .is_empty());
    assert!(store.actor_heartbeat(proof).is_err());
    let resumed = store.resume_actor(proof, None).unwrap();
    assert!(store.actor_heartbeat(proof).is_err());
    store.actor_heartbeat(&resumed.proof).unwrap();
    assert_eq!(view().status, None);
    assert_eq!(view().last_progress_at, None);
}

#[test]
fn protocol_retries_refresh_liveness_without_replaying_status_or_progress() {
    let start = 1_800_000_000_000;
    let (clock, now) = Clock::manual(start);
    let store = Store::open_in_memory(clock).unwrap();
    let joined = store.join_actor("shell").unwrap();
    let actor = joined.proof;
    let call = |id: &str, operation| {
        store.agent_contract(AgentEnvelope {
            major: 1,
            minor: 0,
            request_id: id.into(),
            required_features: vec![],
            presence: None,
            operation,
        })
    };
    store.set_actor_work(&actor, Some("Job")).unwrap();
    let heartbeat = AgentOperation::Heartbeat {
        actor: actor.clone(),
    };
    let progress = AgentOperation::Progress {
        actor: actor.clone(),
    };
    let status = AgentOperation::SetStatus {
        actor: actor.clone(),
        status: "First".into(),
    };
    call("beat", heartbeat.clone()).unwrap();
    call("progress", progress.clone()).unwrap();
    call("status", status.clone()).unwrap();
    now.store(start + 1000, Ordering::SeqCst);
    store.set_actor_status(&actor, "Second").unwrap();
    now.store(start + 20_000, Ordering::SeqCst);
    call("beat", heartbeat).unwrap();
    call("progress", progress).unwrap();
    call("status", status).unwrap();
    assert!(call(
        "status",
        AgentOperation::Progress {
            actor: actor.clone()
        }
    )
    .is_err());
    let view = store
        .joined_actors_with_thresholds(15, 30)
        .unwrap()
        .remove(0);
    assert!(!view.away);
    assert_eq!(view.status.as_deref(), Some("Second"));
    assert_eq!(view.last_actor_activity_at, start + 20_000);
    assert_eq!(view.last_progress_at, Some(start));
}

#[test]
fn joined_away_threshold_is_individual_and_removal_revokes_the_proof() {
    let start = 1_800_000_000_000;
    let (clock, now) = Clock::manual(start);
    let store = Store::open_in_memory(clock).unwrap();
    let default = store.join_actor("default").unwrap();
    let quiet = store.join_actor("quiet").unwrap();
    store.set_actor_away_after(&quiet.proof, 5).unwrap();
    let view = || {
        store
            .joined_actors_with_thresholds(another_core::DEFAULT_JOIN_STALE_SECONDS, 900)
            .unwrap()
    };
    now.store(start + 899_000, Ordering::SeqCst);
    assert_eq!(view().iter().filter(|a| a.away).count(), 1);
    assert_eq!(
        view().iter().find(|a| a.away).unwrap().actor_id,
        quiet.proof.actor_id
    );
    now.store(start + 900_000, Ordering::SeqCst);
    assert!(view().iter().all(|a| a.presence == "away"));
    let count = store.events(100).unwrap().len();
    store.actor_heartbeat(&quiet.proof).unwrap();
    assert_eq!(store.events(100).unwrap().len(), count);
    assert_eq!(view().iter().filter(|a| a.away).count(), 1);
    store.remove_joined_actor(&default.actor.name).unwrap();
    assert_eq!(view().len(), 1);
    assert!(store.resume_actor(&default.proof, None).is_err());
    assert!(store.actor_heartbeat(&default.proof).is_err());
}

#[test]
fn an_expired_joined_presence_cannot_be_claimed_by_another_actor() {
    let start = 1_800_000_000_000;
    let (clock, now) = Clock::manual(start);
    let store = Store::open_in_memory(clock).unwrap();
    let joined = store.join_actor("shell").unwrap();
    let other = store.join_actor("other").unwrap();
    now.store(start + 120_000, Ordering::SeqCst);
    assert!(store
        .checkout_right(
            &other.proof,
            "take-other-presence",
            CheckoutRight {
                subject_kind: SubjectKind::Presence,
                subject_key: joined.proof.actor_id.clone(),
                ttl_seconds: None,
            },
        )
        .is_err());
    store.actor_heartbeat(&joined.proof).unwrap();
    let views = store.joined_actors_with_thresholds(15, 30).unwrap();
    let view = views
        .iter()
        .find(|view| view.actor_id == joined.proof.actor_id)
        .unwrap();
    assert!(!view.stale);
}

#[test]
fn a_fresh_join_with_the_same_label_does_not_inherit_prior_state() {
    let (clock, _) = Clock::manual(1_800_000_000_000);
    let store = Store::open_in_memory(clock).unwrap();
    let first = store.join_actor("shell").unwrap();
    store.set_actor_status(&first.proof, "Old status").unwrap();
    store
        .set_actor_work(&first.proof, Some("Old work"))
        .unwrap();
    store.actor_progress(&first.proof).unwrap();
    store.end_actor_session(&first.proof, "close").unwrap();

    let next = store.join_actor("shell").unwrap();
    assert_ne!(next.actor.actor_id, first.actor.actor_id);
    assert_ne!(next.actor.name, first.actor.name);
    assert_eq!(next.actor.session_epoch, first.actor.session_epoch);
    let view = store
        .joined_actors_with_thresholds(15, 30)
        .unwrap()
        .remove(0);
    assert_eq!(view.actor_id, next.actor.actor_id);
    assert_eq!(view.status, None);
    assert_eq!(view.work, None);
    assert_eq!(view.last_progress_at, None);
}

#[test]
fn join_records_presence_and_heartbeat_refreshes_it_without_repeating_the_event() {
    let start = 1_800_000_000_000;
    let (clock, now) = Clock::manual(start);
    let store = Store::open_in_memory(clock).unwrap();
    let claim = another_core::PresenceClaim {
        hostname: Some("builder".into()),
        pid: Some(4242),
        started: Some(77),
    };
    let joined = store
        .join_actor_with_presence("shell", Some(&claim))
        .unwrap();
    let agent = store
        .agents()
        .unwrap()
        .into_iter()
        .find(|agent| agent.agent_id == joined.proof.actor_id)
        .unwrap();
    assert_eq!(agent.presence_host.as_deref(), Some("builder"));
    assert_eq!(agent.presence_pid, Some(4242));
    assert_eq!(agent.presence_started.as_deref(), Some("77"));
    assert_eq!(
        another_core::parse_ts(agent.last_presence_at.as_deref().unwrap()),
        Some(start)
    );
    let events = || {
        store
            .events(100)
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "agent.presence")
            .collect::<Vec<_>>()
    };
    assert_eq!(events().len(), 1);
    now.store(start + 1_000, Ordering::SeqCst);
    store
        .actor_heartbeat_with_presence(&joined.proof, Some(&claim))
        .unwrap();
    let agent = store
        .agents()
        .unwrap()
        .into_iter()
        .find(|agent| agent.agent_id == joined.proof.actor_id)
        .unwrap();
    assert_eq!(
        another_core::parse_ts(agent.last_presence_at.as_deref().unwrap()),
        Some(start + 1_000)
    );
    assert_eq!(events().len(), 1);
}

#[test]
fn pid_reuse_is_detected_by_the_started_token() {
    let (clock, now) = Clock::manual(1_800_000_000_000);
    let store = Store::open_in_memory(clock).unwrap();
    let joined = store.join_actor("shell").unwrap();
    let first = another_core::PresenceClaim {
        hostname: Some("builder".into()),
        pid: Some(4242),
        started: Some(77),
    };
    store
        .note_actor_presence(&joined.proof, &first, "test")
        .unwrap();
    now.store(1_800_000_000_500, Ordering::SeqCst);
    let reused = another_core::PresenceClaim {
        hostname: Some("builder".into()),
        pid: Some(4242),
        started: Some(88),
    };
    store
        .note_actor_presence(&joined.proof, &reused, "test")
        .unwrap();
    let events: Vec<_> = store
        .events(100)
        .unwrap()
        .into_iter()
        .filter(|event| event.kind == "agent.presence")
        .collect();
    assert_eq!(events.len(), 2);
    let agent = store
        .agents()
        .unwrap()
        .into_iter()
        .find(|agent| agent.agent_id == joined.proof.actor_id)
        .unwrap();
    assert_eq!(agent.presence_started.as_deref(), Some("88"));
}

#[test]
fn another_identity_cannot_report_someone_elses_presence() {
    let (clock, _) = Clock::manual(1_800_000_000_000);
    let store = Store::open_in_memory(clock).unwrap();
    let alice = store.join_actor("alice").unwrap();
    let bob = store.join_actor("bob").unwrap();
    let mut forged = bob.proof.clone();
    forged.actor_id = alice.proof.actor_id.clone();
    let claim = another_core::PresenceClaim {
        hostname: Some("builder".into()),
        pid: Some(4242),
        started: Some(77),
    };
    assert!(store.note_actor_presence(&forged, &claim, "test").is_err());
}
