use another_core::*;

fn setup() -> (Store, ResourceRef, String) {
    let (store, id) = register(Clock::System);
    let target = ResourceRef::Id(id.clone());
    store.release_resource("alice", &target, false).unwrap();
    (store, target, id)
}

fn register(clock: Clock) -> (Store, String) {
    let store = Store::open_in_memory(clock).unwrap().unguarded_repair();
    for name in ["alice", "bob"] {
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
    let outcome = store
        .register_resource(RegisterResource {
            agent: "alice".into(),
            kind: ResourceKind::DevServer,
            name: "guard-test".into(),
            endpoint: None,
            port: None,
            pid: Some(std::process::id()),
            project: None,
            purpose: None,
            mode: LeaseMode::Shared,
            ttl_seconds: None,
            metadata: None,
        })
        .unwrap();
    (store, outcome.resource.resource_id)
}

#[test]
fn expired_unswept_resource_can_be_reaped_or_recorded() {
    use std::sync::atomic::Ordering;

    for guarded in [true, false] {
        let start = 1_800_000_000_000;
        let (clock, time) = Clock::manual(start);
        let (store, id) = register(clock);
        let pid = std::process::id();
        time.store(
            start + (DEFAULT_LEASE_TTL_SECONDS + 601) * 1000,
            Ordering::SeqCst,
        );
        assert_eq!(
            store.resource(&ResourceRef::Id(id.clone())).unwrap().status,
            "lapsed"
        );
        assert!(store.lapsed_for_ms(&id).unwrap().is_none());
        if guarded {
            assert!(store
                .guarded_reap(Some(&id), pid, 600, "test", || Ok(true))
                .unwrap());
        } else {
            store
                .record_reap("human", Some(&id), Some(pid), "test")
                .unwrap();
        }
        assert_eq!(
            store.resource(&ResourceRef::Id(id)).unwrap().status,
            "released"
        );
    }
}

#[test]
fn record_reap_never_releases_a_new_live_lease() {
    let (store, target, id) = setup();
    store.borrow_resource("bob", &target, None).unwrap();
    assert!(store
        .record_reap("human", Some(&id), Some(std::process::id()), "test")
        .is_err());
    assert_eq!(store.resource(&target).unwrap().status, "live");
}

#[test]
fn guarded_reap_refuses_live_lease_without_calling_stop() {
    let (store, target, id) = setup();
    store.borrow_resource("bob", &target, None).unwrap();
    let mut called = false;
    let result = store.guarded_reap(Some(&id), std::process::id(), 0, "test", || {
        called = true;
        Ok(true)
    });
    assert!(result.is_err());
    assert!(!called);
    assert_eq!(store.resource(&target).unwrap().status, "live");
}

#[test]
fn guarded_reap_serializes_borrow_until_after_release() {
    use std::sync::mpsc;
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap().unguarded_repair();
    for name in ["alice", "bob"] {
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
    let resource = store
        .register_resource(RegisterResource {
            agent: "alice".into(),
            kind: ResourceKind::DevServer,
            name: "guard-race".into(),
            endpoint: None,
            port: None,
            pid: Some(4242),
            project: None,
            purpose: None,
            mode: LeaseMode::Shared,
            ttl_seconds: None,
            metadata: None,
        })
        .unwrap()
        .resource;
    let id = resource.resource_id;
    let target = ResourceRef::Id(id.clone());
    store.release_resource("alice", &target, false).unwrap();
    let second = Store::open(dir.path()).unwrap().unguarded_repair();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let stop = std::thread::spawn(move || {
        store.guarded_reap(Some(&id), 4242, 0, "test", || {
            entered_tx.send(()).unwrap();
            continue_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(true)
        })
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let (borrow_tx, borrow_rx) = mpsc::channel();
    let (started_tx, started_rx) = mpsc::channel();
    let borrow = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        borrow_tx
            .send(second.borrow_resource("bob", &target, None))
            .unwrap();
    });
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(
        borrow_rx.recv_timeout(Duration::from_millis(150)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    continue_tx.send(()).unwrap();
    assert!(stop.join().unwrap().unwrap());
    assert!(borrow_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .is_err());
    borrow.join().unwrap();
}

#[test]
fn callback_error_reports_unknown_outcome_and_keeps_resource_lapsed() {
    let (store, target, id) = setup();
    let error = store
        .guarded_reap(Some(&id), std::process::id(), 0, "test", || {
            Err(Error::Invalid("injected stop failure".into()))
        })
        .unwrap_err();
    assert!(error.to_string().contains("outcome may be unknown"));
    assert_eq!(store.resource(&target).unwrap().status, "lapsed");
}

#[test]
fn guarded_reap_refuses_any_other_active_resource_with_same_pid() {
    let (store, _, id) = setup();
    let pid = std::process::id();
    store
        .register_resource(RegisterResource {
            agent: "bob".into(),
            kind: ResourceKind::DevServer,
            name: "other".into(),
            endpoint: None,
            port: None,
            pid: Some(pid),
            project: None,
            purpose: None,
            mode: LeaseMode::Shared,
            ttl_seconds: None,
            metadata: None,
        })
        .unwrap();
    let mut called = false;
    assert!(store
        .guarded_reap(Some(&id), pid, 0, "test", || {
            called = true;
            Ok(true)
        })
        .is_err());
    assert!(!called);
    assert!(store
        .guarded_reap(None, pid, 0, "test", || Ok(true))
        .is_err());
}

#[test]
fn guarded_reap_serializes_new_pid_alias_registration() {
    use std::sync::mpsc;
    use std::time::Duration;
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap().unguarded_repair();
    store
        .register_agent(RegisterAgent {
            name: "alice".into(),
            program: Program::Claude,
            project: None,
            model: None,
            description: None,
        })
        .unwrap();
    let second = Store::open(dir.path()).unwrap().unguarded_repair();
    let (entered_tx, entered_rx) = mpsc::channel();
    let (continue_tx, continue_rx) = mpsc::channel();
    let stop = std::thread::spawn(move || {
        store.guarded_reap(None, 4242, 0, "test", || {
            entered_tx.send(()).unwrap();
            continue_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            Ok(true)
        })
    });
    entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    let (started_tx, started_rx) = mpsc::channel();
    let (result_tx, result_rx) = mpsc::channel();
    let register = std::thread::spawn(move || {
        started_tx.send(()).unwrap();
        let outcome = second.register_resource(RegisterResource {
            agent: "alice".into(),
            kind: ResourceKind::DevServer,
            name: "new-alias".into(),
            endpoint: None,
            port: None,
            pid: Some(4242),
            project: None,
            purpose: None,
            mode: LeaseMode::Shared,
            ttl_seconds: None,
            metadata: None,
        });
        result_tx.send(outcome).unwrap();
    });
    started_rx.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(
        result_rx.recv_timeout(Duration::from_millis(150)),
        Err(mpsc::RecvTimeoutError::Timeout)
    ));
    continue_tx.send(()).unwrap();
    assert!(stop.join().unwrap().unwrap());
    let later = result_rx
        .recv_timeout(Duration::from_secs(5))
        .unwrap()
        .unwrap();
    assert_eq!(later.resource.status, "live");
    register.join().unwrap();
}

/// A resource whose pid predates the v20 upgrade carries `pid_unverified` (#336 review
/// P1-2): no confirmed reap stops it. Registering with a fresh pid clears the mark.
#[test]
fn guarded_reap_refuses_an_unverified_pid_until_an_adoption_supplies_one() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap().unguarded_repair();
    store
        .register_agent(RegisterAgent {
            name: "alice".into(),
            program: Program::Claude,
            project: None,
            model: None,
            description: None,
        })
        .unwrap();
    let register = |pid: Option<u32>| {
        store.register_resource(RegisterResource {
            agent: "alice".into(),
            kind: ResourceKind::DevServer,
            name: "migrated".into(),
            endpoint: None,
            port: None,
            pid,
            project: None,
            purpose: None,
            mode: LeaseMode::Shared,
            ttl_seconds: None,
            metadata: None,
        })
    };
    let old_pid = std::process::id();
    let id = register(Some(old_pid)).unwrap().resource.resource_id;
    let target = ResourceRef::Id(id.clone());
    store.release_resource("alice", &target, false).unwrap();
    rusqlite::Connection::open(store.db_path().unwrap())
        .unwrap()
        .execute(
            "UPDATE resources SET pid_unverified = 1 WHERE resource_id = ?1",
            [&id],
        )
        .unwrap();
    let try_reap = |pid: u32| {
        let mut called = false;
        let result = store.guarded_reap(Some(&id), pid, 0, "test", || {
            called = true;
            Ok(true)
        });
        (result.is_ok(), called)
    };

    assert!(store.resource_pid_unverified(&id).unwrap());
    assert_eq!(try_reap(old_pid), (false, false));
    assert_eq!(
        store.find_resources(ResourceFilter::default()).unwrap()[0].liveness,
        Some(ResourceLiveness::Unknown)
    );
    let err = store.borrow_resource("alice", &target, None).unwrap_err();
    assert!(err
        .to_string()
        .contains("could not tell if the server is running"));

    assert_eq!(register(None).unwrap_err().code(), "conflict");
    assert!(store.resource_pid_unverified(&id).unwrap());
    assert_eq!(try_reap(old_pid), (false, false));

    register(Some(4343)).unwrap();
    store.release_resource("alice", &target, false).unwrap();
    assert!(!store.resource_pid_unverified(&id).unwrap());
    assert_eq!(try_reap(4343), (true, true));
    assert_eq!(store.resource(&target).unwrap().status, "released");
}
