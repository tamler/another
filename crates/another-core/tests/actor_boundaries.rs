//! PR #296 review: the actor proof is a typed value, never text in a name field, and a
//! plain name mutates only on the explicit operator repair handle.

use another_core::test_support::wire_events_of;
use another_core::*;
use rusqlite::Connection;
use serde_json::Value;

fn act(store: &Store, actor: &ActorProof, id: &str, action: CompatibilityAction) -> Result<Value> {
    Ok(store.agent_contract(AgentEnvelope {
        major: 1,
        minor: 0,
        request_id: id.into(),
        required_features: vec![],
        presence: None,
        operation: AgentOperation::Compatibility {
            actor: actor.clone(),
            action,
        },
    })?["result"]
        .clone())
}

fn forbidden_no_actor(result: Result<impl Sized>) {
    match result {
        Err(Error::Forbidden(m)) => assert!(m.starts_with("NO_ACTOR"), "{m}"),
        Err(e) => panic!("expected NO_ACTOR, got {e}"),
        Ok(_) => panic!("expected NO_ACTOR, the call succeeded"),
    }
}

fn register(store: &Store, name: &str, project: &str) {
    store
        .register_agent(RegisterAgent {
            name: name.into(),
            program: Program::Other,
            project: Some(project.into()),
            model: None,
            description: None,
        })
        .unwrap();
}

#[test]
fn a_never_minted_name_cannot_mutate_on_a_guarded_handle() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().to_string_lossy().into_owned();
    let store = Store::open_in_memory(Clock::System).unwrap();
    register(&store, "alice", &project);
    register(&store, "bob", &project);
    let hold = || AcquireHolds {
        agent: "alice".into(),
        project: project.clone(),
        paths: vec!["src/a.rs".into()],
        ttl_seconds: None,
        exclusive: true,
        reason: None,
        repo_wide: false,
    };
    forbidden_no_actor(store.acquire_holds(hold()));
    forbidden_no_actor(store.send_message(SendMessage {
        from: "alice".into(),
        to: vec!["bob".into()],
        subject: "s".into(),
        body: "b".into(),
        ..Default::default()
    }));
    forbidden_no_actor(store.queue_next("alice"));
    forbidden_no_actor(store.register_resource(RegisterResource {
        agent: "alice".into(),
        name: "dev".into(),
        kind: ResourceKind::DevServer,
        endpoint: None,
        ttl_seconds: None,
        project: None,
        port: None,
        pid: None,
        purpose: None,
        mode: LeaseMode::Shared,
        metadata: None,
    }));
    assert!(store.holds(HoldFilter::default()).unwrap().is_empty());
    // The operator's explicit repair handle is the only plain-name path.
    let repair = store.unguarded_repair();
    let granted = repair.acquire_holds(hold()).unwrap();
    assert_eq!(granted.granted.len(), 1);
    // The repair handle shares the database; the guarded handle still refuses.
    forbidden_no_actor(store.release_holds("alice", &[granted.granted[0].hold_id.clone()]));
}

#[test]
fn a_minted_actor_name_or_id_is_not_authority_even_on_the_repair_handle() {
    let dir = tempfile::tempdir().unwrap();
    let project = dir.path().to_string_lossy().into_owned();
    let store = Store::open_in_memory(Clock::System).unwrap();
    store.ensure_project("operator", &project).unwrap();
    let participant = store.enroll_participant().unwrap();
    let actor = store
        .register_actor(&participant, "root", "codex", None)
        .unwrap();
    let repair = store.unguarded_repair();
    for who in [actor.actor.name.as_str(), actor.actor.actor_id.as_str()] {
        forbidden_no_actor(repair.acquire_holds(AcquireHolds {
            agent: who.into(),
            project: project.clone(),
            paths: vec!["a".into()],
            ttl_seconds: None,
            exclusive: true,
            reason: None,
            repo_wide: false,
        }));
    }
}

/// The stated repair boundary (docs/AGENT-CONTRACT.md): repair holds and edit-admission
/// file leases are separate records that do not check each other, and only a
/// compatibility hold shares the holds table with repair holds.
#[test]
fn repair_holds_meet_only_compatibility_holds_not_edit_admission_leases() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(work.join("src")).unwrap();
    let project = work.to_string_lossy().into_owned();
    let store = Store::open_in_memory(Clock::System).unwrap();
    register(&store, "legacy", &project);
    let participant = store.enroll_participant().unwrap();
    let actor = store
        .register_actor(&participant, "root", "codex", None)
        .unwrap();
    let repair = store.unguarded_repair();
    let hold = |path: &str| AcquireHolds {
        agent: "legacy".into(),
        project: project.clone(),
        paths: vec![path.into()],
        ttl_seconds: Some(600),
        exclusive: true,
        reason: None,
        repo_wide: false,
    };
    assert_eq!(
        repair
            .acquire_holds(hold("src/a.rs"))
            .unwrap()
            .granted
            .len(),
        1
    );
    let file = |name: &str| work.join("src").join(name).to_string_lossy().into_owned();
    store
        .begin_actor_edit(&actor.proof, "edit-a", &[file("a.rs")], None)
        .expect("edit admission does not consult repair holds");
    store
        .begin_actor_edit(&actor.proof, "edit-b", &[file("b.rs")], None)
        .unwrap();
    assert_eq!(
        repair
            .acquire_holds(hold("src/b.rs"))
            .unwrap()
            .granted
            .len(),
        1,
        "a repair hold does not consult edit-admission leases"
    );
    // An actor never treats a repair hold as a conflict (legacy names are not authority
    // over it), so its compatibility hold on the repair-held path is granted.
    let compat = act(
        &store,
        &actor.proof,
        "compat-hold",
        CompatibilityAction::Hold {
            project: project.clone(),
            paths: vec!["src/c.rs".into()],
            ttl_seconds: Some(600),
        },
    )
    .unwrap();
    assert_eq!(compat["projection"]["granted"].as_array().unwrap().len(), 1);
    // A repair hold does see an actor's compatibility hold.
    let blocked = repair.acquire_holds(hold("src/c.rs")).unwrap();
    assert!(
        blocked.granted.is_empty(),
        "a repair hold yields to an actor hold"
    );
    assert_eq!(blocked.conflicts.len(), 1);
    // And an actor's compatibility hold over an existing repair hold is granted.
    let over = act(
        &store,
        &actor.proof,
        "compat-over-repair",
        CompatibilityAction::Hold {
            project: project.clone(),
            paths: vec!["src/a.rs".into()],
            ttl_seconds: Some(600),
        },
    )
    .unwrap();
    assert_eq!(over["projection"]["granted"].as_array().unwrap().len(), 1);
}

#[test]
fn the_actor_proof_never_reaches_events_errors_wire_events_or_the_database() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    let project = work.to_string_lossy().into_owned();
    let store = Store::open(&home).unwrap();
    store.ensure_project("operator", &project).unwrap();
    register(&store, "bob", &project);
    let participant = store.enroll_participant().unwrap();
    let actor = store
        .register_actor(&participant, "root", "codex", None)
        .unwrap();
    let proof = &actor.proof;
    let mut errors = Vec::new();
    let held = act(
        &store,
        proof,
        "hold",
        CompatibilityAction::Hold {
            project: project.clone(),
            paths: vec!["src/a.rs".into()],
            ttl_seconds: Some(600),
        },
    )
    .unwrap();
    assert!(held["projection"]["granted"][0]["hold_id"].is_string());
    act(
        &store,
        proof,
        "send",
        CompatibilityAction::Send {
            to: vec!["bob".into()],
            subject: "hello".into(),
            body: "body".into(),
            create_request: true,
            due_in_seconds: None,
        },
    )
    .unwrap();
    for (id, action) in [
        (
            "bad-release",
            CompatibilityAction::ReleaseHolds {
                hold_ids: vec!["no-such-hold".into()],
            },
        ),
        (
            "bad-send",
            CompatibilityAction::Send {
                to: vec!["nobody-registered".into()],
                subject: "s".into(),
                body: "b".into(),
                create_request: false,
                due_in_seconds: None,
            },
        ),
        (
            "bad-borrow",
            CompatibilityAction::Borrow {
                resource_id: "no-such-resource".into(),
                ttl_seconds: None,
            },
        ),
    ] {
        match act(&store, proof, id, action) {
            Err(e) => errors.push(format!("{e} {e:?}")),
            Ok(v) => panic!("{id} unexpectedly succeeded: {v}"),
        }
    }
    let encoded = another_core::crypto::b64(&serde_json::to_vec(proof).unwrap());
    let needles = [
        proof.secret.as_str(),
        encoded.as_str(),
        "another-private:",
        participant.secret.as_str(),
    ];
    let events = serde_json::to_string(&store.events(10_000).unwrap()).unwrap();
    let conn = Connection::open(store.db_path().unwrap()).unwrap();
    let wire = serde_json::to_string(&wire_events_of(&conn, store.node_id())).unwrap();
    drop(conn);
    let mut on_disk = Vec::new();
    for entry in std::fs::read_dir(&home).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            on_disk.extend(std::fs::read(&path).unwrap());
        }
    }
    let on_disk = String::from_utf8_lossy(&on_disk);
    for needle in needles {
        assert!(!events.contains(needle), "event log carries {needle:?}");
        assert!(
            !wire.contains(needle),
            "federation wire events carry {needle:?}"
        );
        assert!(
            !on_disk.contains(needle),
            "the home's files carry {needle:?}"
        );
        for error in &errors {
            assert!(!error.contains(needle), "error carries {needle:?}: {error}");
        }
    }
    // The event log names the actor by its public id or label only.
    assert!(events.contains(&actor.actor.actor_id) || events.contains(&actor.actor.name));
}

/// PR #296 review P1: borrowing another actor's resource through the contract works and
/// no error carries a proof.
#[test]
fn an_actor_borrows_another_actors_resource_through_the_contract() {
    let s = Store::open_in_memory(Clock::System).unwrap();
    let p = s.enroll_participant().unwrap();
    let a = s.register_actor(&p, "a", "a", None).unwrap();
    let b = s.register_actor(&p, "b", "b", None).unwrap();
    let resource = act(
        &s,
        &a.proof,
        "resource",
        CompatibilityAction::RegisterResource {
            name: "shared-worker".into(),
            kind: ResourceKind::LongJob,
            endpoint: None,
            ttl_seconds: Some(600),
        },
    )
    .unwrap();
    let rid = resource["projection"]["resource"]["resource_id"]
        .as_str()
        .unwrap()
        .to_string();
    let borrowed = act(
        &s,
        &b.proof,
        "borrow",
        CompatibilityAction::Borrow {
            resource_id: rid.clone(),
            ttl_seconds: Some(600),
        },
    );
    let borrowed = match borrowed {
        Ok(v) => v,
        Err(e) => {
            let text = e.to_string();
            assert!(!text.contains(&b.proof.secret), "error carries the proof");
            panic!("borrow through the contract failed: {}", e.code());
        }
    };
    assert!(borrowed["leases"]
        .as_array()
        .unwrap()
        .iter()
        .any(|l| l["subject_kind"] == "resource" && l["released_at"].is_null()));
    assert!(s
        .resource(&ResourceRef::Id(rid))
        .unwrap()
        .leases
        .iter()
        .any(|l| l.agent == b.actor.name));
}

#[test]
fn an_actor_cannot_adopt_a_lapsed_server_with_a_closed_port() {
    use std::sync::atomic::Ordering;

    let start = 1_800_000_000_000;
    let (clock, time) = Clock::manual(start);
    let store = Store::open_in_memory(clock).unwrap();
    let participant = store.enroll_participant().unwrap();
    let owner = store
        .register_actor(&participant, "owner", "owner", None)
        .unwrap();
    let borrower = store
        .register_actor(&participant, "borrower", "borrower", None)
        .unwrap();
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let registered = act(
        &store,
        &owner.proof,
        "resource",
        CompatibilityAction::RegisterResource {
            name: "shared-server".into(),
            kind: ResourceKind::DevServer,
            endpoint: Some(format!("http://{}", listener.local_addr().unwrap())),
            ttl_seconds: Some(60),
        },
    )
    .unwrap();
    let resource_id = registered["projection"]["resource"]["resource_id"]
        .as_str()
        .unwrap()
        .to_string();
    time.store(start + 61_000, Ordering::SeqCst);
    drop(listener);
    let borrow = CompatibilityAction::Borrow {
        resource_id: resource_id.clone(),
        ttl_seconds: None,
    };
    let err = act(&store, &borrower.proof, "borrow", borrow).unwrap_err();
    let Error::Conflict(message) = err else {
        panic!("expected a conflict, got {err}");
    };
    #[cfg(not(windows))]
    assert_eq!(
        message,
        "the server is not running; start a new one and register it"
    );
    #[cfg(windows)]
    assert!(
        matches!(
            message.as_str(),
            "the server is not running; start a new one and register it"
                | "could not tell if the server is running; start a new one and register it"
        ),
        "unexpected borrow conflict: {message}"
    );
    let resource = store.resource(&ResourceRef::Id(resource_id)).unwrap();
    assert_eq!(resource.status, "lapsed");
    assert!(resource.leases.is_empty());
    assert!(store.right_leases().unwrap().iter().all(|lease| {
        lease.owner_actor_id != borrower.actor.actor_id
            || lease.subject_kind != SubjectKind::Resource
    }));
}

/// PR #296 review P2: the worker completes the creator's request through the contract;
/// the completion notice is sent as the authenticated worker, not refused as a name.
#[test]
fn a_worker_actor_completes_another_actors_request() {
    let s = Store::open_in_memory(Clock::System).unwrap();
    let p = s.enroll_participant().unwrap();
    let a = s.register_actor(&p, "a", "a", None).unwrap();
    let b = s.register_actor(&p, "b", "b", None).unwrap();
    let message = act(
        &s,
        &a.proof,
        "send",
        CompatibilityAction::Send {
            to: vec![b.actor.name.clone()],
            subject: "do work".into(),
            body: "request".into(),
            create_request: true,
            due_in_seconds: None,
        },
    )
    .unwrap();
    let rid = message["projection"]["request_id"]
        .as_str()
        .unwrap()
        .to_string();
    let claim = act(
        &s,
        &b.proof,
        "claim",
        CompatibilityAction::ClaimRequest {
            request_id: rid.clone(),
        },
    )
    .unwrap();
    let lease: RightLease = serde_json::from_value(
        claim["leases"]
            .as_array()
            .unwrap()
            .iter()
            .find(|v| v["subject_kind"] == "request")
            .unwrap()
            .clone(),
    )
    .unwrap();
    act(
        &s,
        &b.proof,
        "complete",
        CompatibilityAction::Request {
            request_id: rid.clone(),
            request_action: RequestAction::Complete,
            ttl_seconds: None,
            lease: Some(LeaseRef::from(&lease)),
            note: None,
        },
    )
    .unwrap();
    assert_eq!(s.request(&rid).unwrap().status, RequestStatus::Done);
    let inbox = s.inbox(&a.actor.name, InboxQuery::default()).unwrap();
    assert!(
        inbox
            .messages
            .iter()
            .any(|m| m.message.subject.starts_with("Done:")),
        "the creator gets the completion notice"
    );
}

/// Gemini PR #329 review P1-3: a request whose earlier claim was released or expired is
/// open again, so any eligible actor completes it without a lease reference. A stale
/// reference to the ended claim is still refused.
#[test]
fn an_open_request_completes_after_an_earlier_claim_ended() {
    let (clock, now) = Clock::manual(1_800_000_000_000);
    let s = Store::open_in_memory(clock).unwrap();
    let p = s.enroll_participant().unwrap();
    let a = s.register_actor(&p, "a", "a", None).unwrap();
    let b = s.register_actor(&p, "b", "b", None).unwrap();
    let c = s.register_actor(&p, "c", "c", None).unwrap();
    let open = |id: &str| {
        act(
            &s,
            &a.proof,
            id,
            CompatibilityAction::Send {
                to: vec![b.actor.name.clone(), c.actor.name.clone()],
                subject: "do work".into(),
                body: "request".into(),
                create_request: true,
                due_in_seconds: None,
            },
        )
        .unwrap()["projection"]["request_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let claim = |id: &str, rid: &str| -> LeaseRef {
        let claim = act(
            &s,
            &b.proof,
            id,
            CompatibilityAction::ClaimRequest {
                request_id: rid.into(),
            },
        )
        .unwrap();
        let lease: RightLease = serde_json::from_value(
            claim["leases"]
                .as_array()
                .unwrap()
                .iter()
                .find(|v| v["subject_kind"] == "request")
                .unwrap()
                .clone(),
        )
        .unwrap();
        LeaseRef::from(&lease)
    };
    let complete = |actor: &ActorProof, id: &str, rid: &str, lease: Option<LeaseRef>| {
        act(
            &s,
            actor,
            id,
            CompatibilityAction::Request {
                request_id: rid.into(),
                request_action: RequestAction::Complete,
                ttl_seconds: None,
                lease,
                note: None,
            },
        )
    };

    // Expired claim.
    let expired = open("send-expired");
    let stale = claim("claim-expired", &expired);
    now.fetch_add(121_000, std::sync::atomic::Ordering::SeqCst);
    assert!(
        complete(&b.proof, "complete-stale", &expired, Some(stale)).is_err(),
        "a stale reference to the ended claim is refused"
    );
    complete(&c.proof, "complete-expired", &expired, None).unwrap();
    assert_eq!(s.request(&expired).unwrap().status, RequestStatus::Done);

    // Released claim.
    let released = open("send-released");
    let lease = claim("claim-released", &released);
    act(
        &s,
        &b.proof,
        "release",
        CompatibilityAction::Request {
            request_id: released.clone(),
            request_action: RequestAction::Release,
            ttl_seconds: None,
            lease: Some(lease),
            note: None,
        },
    )
    .unwrap();
    assert_eq!(s.request(&released).unwrap().status, RequestStatus::Open);
    complete(&c.proof, "complete-released", &released, None).unwrap();
    assert_eq!(s.request(&released).unwrap().status, RequestStatus::Done);
}

/// PR #296 review P2: mail from a minted actor on a spoke is delivered on the hub; the
/// actor's public directory entry travels with federation sync.
#[test]
fn a_minted_actors_mail_is_delivered_across_federation() {
    let hub = Store::open_in_memory(Clock::System).unwrap();
    let spoke = Store::open_in_memory(Clock::System).unwrap();
    hub.set_node_name("hub").unwrap();
    spoke.set_node_name("spoke").unwrap();
    test_support::pair(&hub, &spoke, &Perm::ALL);
    hub.register_agent(RegisterAgent {
        name: "owner".into(),
        program: Program::Other,
        project: None,
        model: None,
        description: None,
    })
    .unwrap();
    let page = hub.pull_for(spoke.node_id(), 0, 10_000).unwrap();
    let imported = spoke
        .ingest(hub.node_id(), &page.events, &page.nodes)
        .unwrap();
    assert!(imported.rejected.is_empty());
    let grant = spoke.enroll_participant().unwrap();
    let actor = spoke
        .register_actor(&grant, "spoke-root", "worker", None)
        .unwrap();
    act(
        &spoke,
        &actor.proof,
        "remote-mail",
        CompatibilityAction::Send {
            to: vec!["owner@@hub".into()],
            subject: "remote work".into(),
            body: "hello".into(),
            create_request: false,
            due_in_seconds: None,
        },
    )
    .unwrap();
    let (events, _) = spoke.outbound_events(0, 10_000).unwrap();
    let report = hub
        .ingest(spoke.node_id(), &events, &[spoke.node_entry().unwrap()])
        .unwrap();
    assert!(report.rejected.is_empty());
    let inbox = hub.inbox("owner", InboxQuery::default()).unwrap();
    assert_eq!(
        inbox.messages.len(),
        1,
        "the hub recipient got the actor's mail"
    );
    // The directory entry is the public id only; no proof travels.
    let wire = serde_json::to_string(&events).unwrap();
    assert!(!wire.contains(&actor.proof.secret));
}

#[test]
fn a_relative_file_subject_is_refused_not_resolved_from_the_serving_process() {
    let store = Store::open_in_memory(Clock::System).unwrap();
    let participant = store.enroll_participant().unwrap();
    let actor = store
        .register_actor(&participant, "root", "codex", None)
        .unwrap();
    for refused in [
        store
            .checkout_right(
                &actor.proof,
                "relative",
                CheckoutRight {
                    subject_kind: SubjectKind::File,
                    subject_key: "src/a.rs".into(),
                    ttl_seconds: None,
                },
            )
            .map(|_| ()),
        store
            .begin_actor_edit(&actor.proof, "edit", &["src/a.rs".into()], None)
            .map(|_| ()),
    ] {
        match refused {
            Err(Error::Invalid(m)) => assert!(m.contains("absolute"), "{m}"),
            other => panic!("expected a refusal, got {:?}", other.err()),
        }
    }
    assert!(store.right_leases().unwrap().is_empty());
}

/// Gemini PR #329 P0-1: contract, actor, lease and edit records, and an actor session's
/// close and resume, stay on their node. They name exact local paths, private outbox and
/// inbox directories and participant ids. The directory entry an actor needs for mail
/// still federates, and the local feed shows each record without its payload.
#[test]
fn contract_lease_and_edit_records_never_federate_and_the_feed_shows_no_payload() {
    const LOCAL_ONLY: [&str; 8] = [
        "contract.enrolled",
        "actor.registered",
        "lease.checked_out",
        "lease.renewed",
        "lease.released",
        "edit.completed",
        "session.closed",
        "session.resumed",
    ];
    let dir = tempfile::tempdir().unwrap();
    let vault = dir.path().join("private-vault");
    std::fs::create_dir(&vault).unwrap();
    let secret_file = vault.join("tax-return-2026.pdf");
    let secret_path = secret_file.to_string_lossy().into_owned();
    let other_path = vault.join("ledger.txt").to_string_lossy().into_owned();

    // Every B7 record, written on the node it happens on.
    let exercise = |store: &Store, key: &str| {
        let grant = store.enroll_participant().unwrap();
        let actor = store.register_actor(&grant, key, "worker", None).unwrap();
        let receipt = store
            .begin_actor_edit(
                &actor.proof,
                "edit-1",
                std::slice::from_ref(&secret_path),
                None,
            )
            .unwrap();
        store
            .complete_actor_edit(&actor.proof, "edit-1", EditOutcome::Success)
            .unwrap();
        store
            .renew_right(&actor.proof, "renew-1", receipt.targets[0].clone())
            .unwrap();
        let lease = store
            .checkout_right(
                &actor.proof,
                "checkout-1",
                CheckoutRight {
                    subject_kind: SubjectKind::File,
                    subject_key: other_path.clone(),
                    ttl_seconds: None,
                },
            )
            .unwrap();
        store
            .release_right(&actor.proof, "release-1", LeaseRef::from(&lease))
            .unwrap();
        store.end_actor_session(&actor.proof, "end-1").unwrap();
        store.resume_actor(&actor.proof, None).unwrap();
        (grant, actor)
    };

    let hub = Store::open_in_memory(Clock::System).unwrap();
    let spoke = Store::open_in_memory(Clock::System).unwrap();
    let peer = Store::open_in_memory(Clock::System).unwrap();
    hub.set_node_name("hub").unwrap();
    spoke.set_node_name("spoke").unwrap();
    peer.set_node_name("peer").unwrap();
    for joiner in [&spoke, &peer] {
        test_support::pair(&hub, joiner, &Perm::ALL);
    }

    // Push: the spoke's records never leave it.
    let (grant, spoke_actor) = exercise(&spoke, "spoke-root");
    let (pushed, _) = spoke.outbound_events(0, 10_000).unwrap();
    let pushed_kinds: Vec<&str> = pushed.iter().map(|e| e.kind.as_str()).collect();
    assert!(
        pushed_kinds.contains(&"agent.registered"),
        "the actor's directory entry still federates: {pushed_kinds:?}"
    );
    for kind in LOCAL_ONLY {
        assert!(
            !pushed_kinds.contains(&kind),
            "{kind} was pushed: {pushed_kinds:?}"
        );
    }
    let wire = serde_json::to_string(&pushed).unwrap();
    assert!(
        !wire.contains("private-vault"),
        "a local path left the node"
    );
    assert!(
        !wire.contains(&grant.participant_id),
        "a participant id left the node"
    );
    let report = hub
        .ingest(spoke.node_id(), &pushed, &[spoke.node_entry().unwrap()])
        .unwrap();
    assert!(report.rejected.is_empty());

    // Pull: the hub's own records never reach a reader, and neither do the spoke's.
    exercise(&hub, "hub-root");
    let page = hub.pull_for(peer.node_id(), 0, 10_000).unwrap();
    let pulled_kinds: Vec<&str> = page.events.iter().map(|e| e.kind.as_str()).collect();
    for kind in LOCAL_ONLY {
        assert!(
            !pulled_kinds.contains(&kind),
            "{kind} was pulled: {pulled_kinds:?}"
        );
    }
    assert!(!serde_json::to_string(&page.events)
        .unwrap()
        .contains("private-vault"));
    peer.ingest(hub.node_id(), &page.events, &page.nodes)
        .unwrap();
    let seen = serde_json::to_string(&peer.activity(ActivityQuery::default()).unwrap()).unwrap();
    assert!(!seen.contains("private-vault"), "{seen}");

    // The local feed lists each record without its payload: no path, no participant.
    let feed = spoke
        .activity(ActivityQuery {
            limit: 500,
            ..ActivityQuery::default()
        })
        .unwrap();
    let local: Vec<&ActivityItem> = feed
        .items
        .iter()
        .filter(|i| LOCAL_ONLY.contains(&i.kind.as_str()))
        .collect();
    let local_kinds: Vec<&str> = local.iter().map(|i| i.kind.as_str()).collect();
    for kind in LOCAL_ONLY {
        assert!(
            local_kinds.contains(&kind),
            "{kind} missing from the local feed"
        );
    }
    let shown = serde_json::to_string(&local).unwrap();
    assert!(!shown.contains("private-vault"), "{shown}");
    assert!(!shown.contains(&grant.participant_id), "{shown}");
    assert!(!shown.contains(&spoke_actor.proof.secret));

    // A remote reader's feed leaves the node's private records out entirely.
    let shared = spoke
        .shared_activity(ActivityQuery {
            limit: 500,
            ..ActivityQuery::default()
        })
        .unwrap();
    assert!(!shared.items.is_empty());
    for item in &shared.items {
        assert!(
            !LOCAL_ONLY.contains(&item.kind.as_str()),
            "{} reached a remote reader",
            item.kind
        );
    }
}

/// Gemini PR #329 review P1-2 and D55: a file that is itself a link is checked both as the
/// link and as its target, whichever spelling each actor names and whichever entry point
/// (edit admission, a single checkout or a compatibility hold) it uses.
#[cfg(unix)]
#[test]
fn a_link_and_its_target_are_one_subject_for_every_entry_point() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(work.join("src")).unwrap();
    let project = work.to_string_lossy().into_owned();
    let real = work.join("src/real.rs");
    let link = work.join("src/link.rs");
    std::fs::write(&real, "fn real() {}\n").unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let real = real.to_string_lossy().into_owned();
    let link = link.to_string_lossy().into_owned();
    let conflict = |what: &str, result: Result<()>| match result {
        Err(Error::Conflict(m)) => assert!(m.contains("subject held by actor"), "{what}: {m}"),
        Err(e) => panic!("{what}: expected a held-subject conflict, got {e}"),
        Ok(()) => panic!("{what}: admitted concurrently on the same file"),
    };
    let checkout = |store: &Store, proof: &ActorProof, id: &str, key: &str| {
        store
            .checkout_right(
                proof,
                id,
                CheckoutRight {
                    subject_kind: SubjectKind::File,
                    subject_key: key.into(),
                    ttl_seconds: None,
                },
            )
            .map(|_| ())
    };
    // Each case starts on a fresh node: A takes the first spelling, B tries the second.
    let fresh = || {
        let store = Store::open_in_memory(Clock::System).unwrap();
        let grant = store.enroll_participant().unwrap();
        let a = store.register_actor(&grant, "root-a", "a", None).unwrap();
        let b = store.register_actor(&grant, "root-b", "b", None).unwrap();
        (store, a.proof, b.proof)
    };

    let (store, a, b) = fresh();
    store
        .begin_actor_edit(&a, "a", std::slice::from_ref(&real), None)
        .unwrap();
    conflict(
        "edit real, then edit link",
        store
            .begin_actor_edit(&b, "b", std::slice::from_ref(&link), None)
            .map(|_| ()),
    );

    let (store, a, b) = fresh();
    checkout(&store, &a, "a", &real).unwrap();
    conflict(
        "checkout real, then checkout link",
        checkout(&store, &b, "b", &link),
    );

    let (store, a, b) = fresh();
    checkout(&store, &a, "a", &link).unwrap();
    conflict(
        "checkout link, then edit real",
        store
            .begin_actor_edit(&b, "b", std::slice::from_ref(&real), None)
            .map(|_| ()),
    );

    let (store, a, b) = fresh();
    store
        .begin_actor_edit(&a, "a", std::slice::from_ref(&link), None)
        .unwrap();
    conflict(
        "edit link, then checkout real",
        checkout(&store, &b, "b", &real),
    );
    store
        .clone()
        .unguarded_repair()
        .ensure_project("operator", &project)
        .unwrap();
    let hold = act(
        &store,
        &b,
        "hold-link",
        CompatibilityAction::Hold {
            project: project.clone(),
            paths: vec!["src/link.rs".into()],
            ttl_seconds: Some(600),
        },
    );
    match hold {
        Err(Error::Conflict(m)) => assert!(m.contains("subject held by actor"), "{m}"),
        Err(e) => panic!("edit link, then hold link: expected a conflict, got {e}"),
        Ok(v) => assert!(
            v["projection"]["granted"]
                .as_array()
                .is_none_or(|g| g.is_empty()),
            "edit link, then hold link: granted concurrently: {v}"
        ),
    }
}

/// Gemini PR #329 review P1-4: a child's address is its label under its parent's, so two
/// children of one parent with one label, or a grandchild and a child whose dotted
/// labels spell the same address, would share a name. The second registration is a
/// typed conflict, never a raw database error, and the first stays usable.
#[test]
fn a_child_label_that_repeats_an_actor_name_is_a_typed_conflict() {
    let s = Store::open_in_memory(Clock::System).unwrap();
    let p = s.enroll_participant().unwrap();
    let parent = s.register_actor(&p, "root-1", "claude", None).unwrap();
    let first = s
        .register_actor(&p, "child-1", "worker", Some(&parent.proof))
        .unwrap();
    let taken = |result: Result<RegisteredActor>| match result {
        Err(Error::Conflict(m)) => assert!(m.contains("different label"), "{m}"),
        Err(e) => panic!("expected a typed conflict, got {e:?}"),
        Ok(a) => panic!("registered a second actor named {}", a.actor.name),
    };
    taken(s.register_actor(&p, "child-2", "worker", Some(&parent.proof)));
    // A grandchild `a` under child `b` and a child `a.b` share an address.
    let b = s
        .register_actor(&p, "child-b", "b", Some(&parent.proof))
        .unwrap();
    s.register_actor(&p, "grandchild-a", "a", Some(&b.proof))
        .unwrap();
    taken(s.register_actor(&p, "child-ab", "a.b", Some(&parent.proof)));
    // Re-registering the first child's native key returns it unchanged.
    let again = s
        .register_actor(&p, "child-1", "worker", Some(&parent.proof))
        .unwrap();
    assert_eq!(again.actor.actor_id, first.actor.actor_id);
    assert_eq!(
        s.contract_actors().unwrap().len(),
        4,
        "a refused registration leaves no actor behind"
    );
}
