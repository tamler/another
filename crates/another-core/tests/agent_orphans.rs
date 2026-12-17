use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use another_core::detectors::{HostProbe, SystemProbe};
use another_core::{
    AgentEnvelope, AgentOperation, AgentOrphanState, BoardQuery, Clock, CompatibilityAction,
    PresenceClaim, Program, RegisterAgent, Store,
};

const T0: i64 = 1_800_000_000_000;

struct Fixture {
    store: Store,
    repair: Store,
    now: Arc<AtomicI64>,
    project: String,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("work/app").to_string_lossy().into_owned();
        let (clock, now) = Clock::manual(T0);
        let store = Store::open_in_memory(clock).unwrap();
        let repair = store.unguarded_repair();
        repair.ensure_project("test", &project).unwrap();
        repair
            .register_agent(RegisterAgent {
                name: "owner".into(),
                program: Program::Claude,
                project: None,
                model: None,
                description: None,
            })
            .unwrap();
        Self {
            store,
            repair,
            now,
            project,
        }
    }

    fn join(&self, claim: &PresenceClaim) -> another_core::RegisteredActor {
        self.store
            .join_actor_with_presence("shell", Some(claim))
            .unwrap()
    }

    fn hold(&self, proof: &another_core::ActorProof, path: &str) {
        let result = self
            .store
            .agent_contract(AgentEnvelope {
                major: 1,
                minor: 0,
                request_id: format!("hold-{path}"),
                required_features: vec![],
                presence: None,
                operation: AgentOperation::Compatibility {
                    actor: proof.clone(),
                    action: CompatibilityAction::Hold {
                        project: self.project.clone(),
                        paths: vec![path.into()],
                        ttl_seconds: Some(300),
                    },
                },
            })
            .unwrap();
        assert_eq!(
            result["result"]["projection"]["granted"]
                .as_array()
                .unwrap()
                .len(),
            1
        );
    }

    fn orphan_events(&self) -> Vec<another_core::Event> {
        self.store
            .events(100)
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "agent.orphaned")
            .collect()
    }

    fn cleared_events(&self) -> Vec<another_core::Event> {
        self.store
            .events(100)
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "agent.orphan_cleared")
            .collect()
    }
}

fn hostname() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let mut buf = [0u8; 256];
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc != 0 {
            return None;
        }
        let len = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        std::str::from_utf8(&buf[..len])
            .ok()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    }
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME")
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

fn live_claim() -> PresenceClaim {
    let host = hostname();
    let process = SystemProbe
        .processes()
        .into_iter()
        .find(|sample| sample.pid == std::process::id())
        .unwrap();
    PresenceClaim {
        hostname: host,
        pid: Some(process.pid),
        started: Some(process.started),
    }
}

#[test]
fn gone_process_with_holds_is_flagged_once_without_releasing_them() {
    let fx = Fixture::new();
    let claim = PresenceClaim {
        hostname: hostname(),
        pid: Some(4242),
        started: Some(77),
    };
    let joined = fx.join(&claim);
    fx.hold(&joined.proof, "src/lib.rs");

    let before_holds = fx.repair.holds(Default::default()).unwrap();
    let before_leases = fx.store.right_leases().unwrap();
    let flags = fx.store.observe_agent_orphans().unwrap();
    assert_eq!(flags.len(), 1);
    assert_eq!(flags[0].state, AgentOrphanState::Orphaned);
    assert_eq!(flags[0].reason, "pid_missing");
    assert_eq!(flags[0].held_items.len(), 1);
    assert!(flags[0].held_items.iter().all(|item| item.kind == "hold"));
    assert_eq!(fx.orphan_events().len(), 1);

    let after_holds = fx.repair.holds(Default::default()).unwrap();
    let after_leases = fx.store.right_leases().unwrap();
    assert_eq!(before_holds.len(), after_holds.len());
    assert_eq!(before_holds[0].hold_id, after_holds[0].hold_id);
    assert_eq!(before_leases.len(), after_leases.len());

    fx.now.store(T0 + 1_000, Ordering::SeqCst);
    assert_eq!(fx.store.observe_agent_orphans().unwrap().len(), 1);
    assert_eq!(fx.orphan_events().len(), 1);
}

#[test]
fn pid_reuse_is_flagged_when_the_started_token_changes() {
    let fx = Fixture::new();
    let live = live_claim();
    let joined = fx.join(&live);
    fx.hold(&joined.proof, "src/lib.rs");
    fx.store
        .note_actor_presence(
            &joined.proof,
            &PresenceClaim {
                hostname: live.hostname.clone(),
                pid: live.pid,
                started: live.started.map(|started| started + 1),
            },
            "test",
        )
        .unwrap();

    let flags = fx.store.observe_agent_orphans().unwrap();
    assert_eq!(flags.len(), 1);
    assert_eq!(flags[0].state, AgentOrphanState::Orphaned);
    assert_eq!(flags[0].reason, "pid_reused");
    assert_eq!(fx.orphan_events().len(), 1);
}

#[test]
fn live_process_with_holds_is_not_flagged() {
    let fx = Fixture::new();
    let joined = fx.join(&live_claim());
    fx.hold(&joined.proof, "src/lib.rs");

    assert!(fx.store.observe_agent_orphans().unwrap().is_empty());
    assert!(fx.orphan_events().is_empty());
}

#[test]
fn remote_and_process_unknown_agents_are_reported_unknown_not_orphaned() {
    let fx = Fixture::new();
    let remote = fx.join(&PresenceClaim {
        hostname: Some("some-other-host".into()),
        pid: Some(4242),
        started: Some(77),
    });
    fx.hold(&remote.proof, "src/remote.rs");
    let unknown = fx.join(&PresenceClaim {
        hostname: hostname(),
        pid: None,
        started: None,
    });
    fx.hold(&unknown.proof, "src/unknown.rs");

    let flags = fx.store.observe_agent_orphans().unwrap();
    assert_eq!(flags.len(), 2);
    assert!(flags
        .iter()
        .all(|flag| flag.state == AgentOrphanState::Unknown));
    assert!(flags.iter().any(|flag| flag.reason == "remote"));
    assert!(flags.iter().any(|flag| flag.reason == "process_unknown"));
    assert!(fx.orphan_events().is_empty());
}

#[test]
fn board_reports_orphan_flags_without_recording_events() {
    let fx = Fixture::new();
    let joined = fx.join(&PresenceClaim {
        hostname: hostname(),
        pid: Some(4242),
        started: Some(77),
    });
    fx.hold(&joined.proof, "src/lib.rs");

    let before = fx.store.events(100).unwrap().len();
    let board = fx
        .store
        .board(BoardQuery {
            project: None,
            since_ms: Some(T0 - 1_000),
            limit: 20,
            confined: false,
            scope: None,
        })
        .unwrap();
    let agent = board
        .agents
        .iter()
        .find(|agent| agent.address.contains("shell@"))
        .unwrap();
    assert_eq!(agent.orphan_flag, Some(AgentOrphanState::Orphaned));
    assert_eq!(agent.orphan_reason.as_deref(), Some("pid_missing"));
    assert_eq!(fx.store.events(100).unwrap().len(), before);
}

#[test]
fn orphan_flag_clears_when_the_agent_returns() {
    let fx = Fixture::new();
    let missing = PresenceClaim {
        hostname: hostname(),
        pid: Some(4242),
        started: Some(77),
    };
    let joined = fx.join(&missing);
    fx.hold(&joined.proof, "src/lib.rs");
    assert_eq!(fx.store.observe_agent_orphans().unwrap().len(), 1);
    assert_eq!(fx.orphan_events().len(), 1);

    fx.now.store(T0 + 1_000, Ordering::SeqCst);
    fx.store
        .actor_heartbeat_with_presence(&joined.proof, Some(&live_claim()))
        .unwrap();

    assert!(fx.store.agent_orphan_flags().unwrap().is_empty());
    assert_eq!(fx.cleared_events().len(), 1);
}
