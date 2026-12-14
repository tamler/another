//! Orphan listing and human-approved reaping.
//!
//! Agents (MCP) can only list orphans and *request* a reap; they never terminate anything.
//! A reap runs only from the CLI with `--confirm`, only after a grace period, only for
//! processes owned by the current user, and never for system processes.

use another_core::{Resource, ResourceFilter, ResourceRef, Store};
use serde::Serialize;

use crate::scan::{self, Listener, ScanResult};

/// Default minimum time an orphan must have been orphaned (or alive) before a reap.
pub const DEFAULT_GRACE_SECONDS: i64 = 10 * 60;

fn accounts_for_listener(resource: &Resource, pid: u32, port: u16) -> bool {
    resource.node.is_none() && (resource.pid == Some(pid) || resource.port == Some(port))
}

#[cfg(test)]
mod listener_accounting_tests {
    use super::*;
    use another_core::{
        AgentEnvelope, AgentOperation, Clock, CompatibilityAction, PresenceClaim, Program,
        RegisterAgent,
    };
    use another_core::{LeaseMode, ResourceKind};

    #[test]
    fn only_local_resources_account_for_local_pid_or_port() {
        let mut resource = Resource {
            resource_id: "fixture".into(),
            node_id: "fixture-node".into(),
            kind: ResourceKind::DevServer,
            name: "fixture".into(),
            endpoint: None,
            port: Some(5173),
            pid: Some(1234),
            pid_unverified: false,
            project: None,
            purpose: None,
            mode: LeaseMode::Shared,
            owner: None,
            leases: vec![],
            refcount: 0,
            status: "live".into(),
            lapsed_since: None,
            metadata: serde_json::json!({}),
            created_at: String::new(),
            node: Some("peer".into()),
            reachable: None,
            liveness: None,
        };
        assert!(!accounts_for_listener(&resource, 1234, 9000));
        assert!(!accounts_for_listener(&resource, 5678, 5173));
        resource.node = None;
        assert!(accounts_for_listener(&resource, 1234, 9000));
        assert!(accounts_for_listener(&resource, 5678, 5173));
        assert!(!accounts_for_listener(&resource, 5678, 9000));
    }

    #[test]
    fn orphans_report_lists_agent_flags_separately_from_resource_orphans() {
        let dir = tempfile::tempdir().unwrap();
        let project = dir.path().join("work/app").to_string_lossy().into_owned();
        let (clock, _) = Clock::manual(1_800_000_000_000);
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
        let joined = store
            .join_actor_with_presence(
                "shell",
                Some(&PresenceClaim {
                    hostname: Some("some-other-host".into()),
                    pid: Some(4242),
                    started: Some(77),
                }),
            )
            .unwrap();
        let held = store
            .agent_contract(AgentEnvelope {
                major: 1,
                minor: 0,
                request_id: "hold".into(),
                required_features: vec![],
                presence: None,
                operation: AgentOperation::Compatibility {
                    actor: joined.proof.clone(),
                    action: CompatibilityAction::Hold {
                        project,
                        paths: vec!["src/lib.rs".into()],
                        ttl_seconds: Some(300),
                    },
                },
            })
            .unwrap();
        assert_eq!(
            held["result"]["projection"]["granted"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let report = orphans(&store, false).unwrap();
        assert!(report.orphans.is_empty());
        assert_eq!(report.agent_orphan_flags.len(), 1);
        assert_eq!(
            report.agent_orphan_flags[0].state,
            another_core::AgentOrphanState::Unknown
        );
        assert!(store
            .events(100)
            .unwrap()
            .iter()
            .all(|event| event.kind != "agent.orphaned"));
    }
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Orphan {
    /// `lapsed_lease` (registered, no live lease) or `unregistered_listener` (scan only).
    pub source: String,
    /// What to pass to `another reap`.
    pub target: String,
    pub resource: Option<Resource>,
    pub pid: Option<u32>,
    pub port: Option<u16>,
    pub command: Option<String>,
    /// Seconds since the lease lapsed, or the process age for listeners.
    pub age_seconds: Option<i64>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct OrphanReport {
    pub orphans: Vec<Orphan>,
    pub agent_orphan_flags: Vec<another_core::AgentOrphanFlag>,
    /// Listener scan details (omitted when scanning was skipped).
    pub scan: Option<ScanResult>,
}

/// Registered resources without a live lease, plus (optionally) listening processes that no
/// registered resource accounts for.
pub fn orphans(store: &Store, scan_listeners: bool) -> another_core::Result<OrphanReport> {
    let registered = store.find_resources(ResourceFilter::default())?;
    Ok(orphans_among(store, registered, scan_listeners))
}

/// [`orphans`] for `another doctor`, which must change nothing: the same findings from the
/// same scan, using the last recorded lease state and skipping network probes.
pub fn orphans_unswept(store: &Store) -> another_core::Result<OrphanReport> {
    let registered = store.resources_unswept(ResourceFilter::default())?;
    Ok(orphans_among(store, registered, true))
}

fn lapse_age(store: &Store, resource: &Resource) -> Option<i64> {
    let since = another_core::parse_ts(resource.lapsed_since.as_deref()?)?;
    Some(store.now().saturating_sub(since).max(0) / 1000)
}

fn orphans_among(store: &Store, registered: Vec<Resource>, scan_listeners: bool) -> OrphanReport {
    let mut orphans = Vec::new();
    let agent_orphan_flags = store.agent_orphan_flags().unwrap_or_default();
    for r in registered.iter().filter(|r| r.status == "lapsed") {
        orphans.push(Orphan {
            source: "lapsed_lease".into(),
            target: r.resource_id.clone(),
            resource: Some(r.clone()),
            pid: r.pid,
            port: r.port,
            command: r
                .pid
                .filter(|_| r.node.is_none() && !r.pid_unverified)
                .and_then(scan::process_info)
                .map(|p| p.command),
            age_seconds: lapse_age(store, r),
        });
    }
    let scan = scan_listeners.then(scan::scan_listeners);
    if let Some(result) = &scan {
        let me = std::process::id();
        for l in &result.listeners {
            let known = registered
                .iter()
                .any(|r| accounts_for_listener(r, l.pid, l.port));
            if known || l.pid == me || scan::is_system(&l.command) {
                continue;
            }
            let info = scan::process_info(l.pid);
            orphans.push(Orphan {
                source: "unregistered_listener".into(),
                target: format!("pid:{}", l.pid),
                resource: None,
                pid: Some(l.pid),
                port: Some(l.port),
                command: Some(
                    info.as_ref()
                        .map_or(l.command.clone(), |i| i.command.clone()),
                ),
                age_seconds: info.map(|i| i.elapsed_seconds),
            });
        }
    }
    OrphanReport {
        orphans,
        agent_orphan_flags,
        scan,
    }
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct ReapPlan {
    pub target: String,
    pub resource_id: Option<String>,
    pub pid: Option<u32>,
    pub command: Option<String>,
    pub age_seconds: Option<i64>,
    pub grace_seconds: i64,
    /// True when every safety check passes; a human still has to confirm.
    pub eligible: bool,
    /// Why the reap cannot run (empty when eligible).
    pub blockers: Vec<String>,
    pub executed: bool,
    pub outcome: Option<String>,
    #[cfg(windows)]
    #[serde(skip)]
    #[schemars(skip)]
    windows_identity: Option<scan::WindowsProcessIdentity>,
}

fn listener_for(pid: u32, listeners: &[Listener]) -> Option<&Listener> {
    listeners.iter().find(|l| l.pid == pid)
}

fn observe_for_plan(plan: &mut ReapPlan, pid: u32) -> Option<scan::ProcInfo> {
    #[cfg(windows)]
    {
        let (info, identity) = scan::windows_observe_process(pid)?;
        plan.windows_identity = Some(identity);
        Some(info)
    }
    #[cfg(not(windows))]
    {
        let _ = plan;
        scan::process_info(pid)
    }
}

/// Work out what a reap of `target` (a resource id, `kind:name`, or `pid:N`) would do.
pub fn plan(store: &Store, target: &str, grace_seconds: i64) -> anyhow::Result<ReapPlan> {
    let mut plan = ReapPlan {
        target: target.to_string(),
        resource_id: None,
        pid: None,
        command: None,
        age_seconds: None,
        grace_seconds,
        eligible: false,
        blockers: Vec::new(),
        executed: false,
        outcome: None,
        #[cfg(windows)]
        windows_identity: None,
    };
    if grace_seconds < 0 {
        anyhow::bail!("grace must not be negative");
    }
    if let Some(raw) = target.strip_prefix("pid:") {
        let pid: u32 = raw
            .parse()
            .map_err(|_| anyhow::anyhow!("invalid pid {raw:?}"))?;
        plan.pid = Some(pid);
        let scan = scan::scan_listeners();
        let registered = store.find_resources(ResourceFilter::default())?;
        match listener_for(pid, &scan.listeners) {
            None => plan.blockers.push(format!(
                "pid {pid} is not a listening process found by {} (only unregistered listeners can be reaped by pid; registered resources are reaped by id)",
                scan.scanner
            )),
            Some(l) => {
                if registered
                    .iter()
                    .any(|r| accounts_for_listener(r, pid, l.port))
                {
                    plan.blockers.push(format!(
                        "pid {pid} belongs to a registered resource; reap that resource by id"
                    ));
                }
            }
        }
        match observe_for_plan(&mut plan, pid) {
            Some(info) => {
                plan.age_seconds = Some(info.elapsed_seconds);
                plan.command = Some(info.command);
            }
            None => plan.blockers.push(format!("pid {pid} is not running")),
        }
    } else {
        let resource = store.resource(&ResourceRef::parse(target)?)?;
        plan.resource_id = Some(resource.resource_id.clone());
        if let Some(node) = &resource.node {
            plan.blockers.push(format!(
                "{} belongs to node {node}; reaping happens only on the owning node",
                resource.name
            ));
            plan.eligible = false;
            return Ok(plan);
        }
        plan.pid = resource.pid;
        if resource.status != "lapsed" {
            plan.blockers.push(format!(
                "{} {} is {} (leases: {}); only resources with no live lease can be reaped",
                resource.kind.as_str(),
                resource.name,
                resource.status,
                resource
                    .leases
                    .iter()
                    .map(|l| l.agent.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        plan.age_seconds = lapse_age(store, &resource);
        let release_stopped = format!(
            "another --unguarded-repair release {} --stopped --agent <agent>",
            resource.resource_id
        );
        match resource.pid {
            None => plan.blockers.push(
                "no pid is registered for this resource; stop it by hand, then `another release --stopped`"
                    .into(),
            ),
            Some(pid) => match observe_for_plan(&mut plan, pid) {
                Some(info) => plan.command = Some(info.command),
                None => plan.blockers.push(format!(
                    "pid {pid} is not running; mark it gone with `{release_stopped}` using any registered agent"
                )),
            },
        }
        if let Some(pid) = resource.pid {
            if store.resource_pid_unverified(&resource.resource_id)? {
                plan.blockers.push(format!(
                    "pid {pid} was recorded before the v20 upgrade and may now belong to another process; check it, stop it by hand, then as the operator run `{release_stopped}` with any registered agent"
                ));
            }
        }
    }
    if plan.age_seconds.unwrap_or(0) < grace_seconds {
        plan.blockers.push(format!(
            "orphaned for {}s, grace period is {grace_seconds}s",
            plan.age_seconds.unwrap_or(0)
        ));
    }
    if let Some(pid) = plan.pid {
        if pid <= 1 || pid == std::process::id() {
            plan.blockers.push(format!("refusing to signal pid {pid}"));
        }
        #[cfg(not(windows))]
        if let Some(info) = scan::process_info(pid) {
            if scan::is_system(&info.command) {
                plan.blockers
                    .push(format!("{} is a protected system process", info.command));
            }
            match scan::current_user() {
                Some(me) if me == info.user => {}
                _ => plan.blockers.push(format!(
                    "pid {pid} is owned by {}, not the current user",
                    info.user
                )),
            }
        }
    }
    #[cfg(windows)]
    if plan.pid.is_some() {
        match plan.windows_identity.as_ref() {
            Some(identity)
                if scan::current_user().as_deref() == Some(identity.owner.as_str())
                    && !scan::is_system(&identity.image) => {}
            _ => plan
                .blockers
                .push("process identity or ownership could not be verified".into()),
        }
    }
    plan.eligible = plan.blockers.is_empty();
    Ok(plan)
}

/// Stop the verified process on Windows. This is a hard termination.
#[cfg(windows)]
pub fn execute(store: &Store, mut plan: ReapPlan, _force: bool) -> anyhow::Result<ReapPlan> {
    if !plan.eligible {
        anyhow::bail!("not eligible for reaping: {}", plan.blockers.join("; "));
    }
    let pid = plan
        .pid
        .ok_or_else(|| anyhow::anyhow!("no pid to terminate"))?;
    let identity = plan
        .windows_identity
        .as_ref()
        .ok_or_else(|| anyhow::anyhow!("process identity was not verified"))?;
    let detail = format!("pid {pid} {}", plan.command.as_deref().unwrap_or_default());
    store.guarded_reap(
        plan.resource_id.as_deref(),
        pid,
        plan.grace_seconds,
        detail.trim(),
        || {
            scan::windows_terminate_exact(pid, identity)
                .map(|()| true)
                .map_err(another_core::Error::Io)
        },
    )?;
    plan.executed = true;
    plan.outcome = Some(format!("pid {pid} terminated (Windows hard stop)"));
    Ok(plan)
}

/// Terminate the planned process (SIGTERM, then SIGKILL only with `force`). Callers must
/// only invoke this on explicit human confirmation.
#[cfg(not(windows))]
pub fn execute(store: &Store, mut plan: ReapPlan, force: bool) -> anyhow::Result<ReapPlan> {
    #[cfg(target_os = "macos")]
    let _ = force;
    if !plan.eligible {
        anyhow::bail!("not eligible for reaping: {}", plan.blockers.join("; "));
    }
    let pid = plan
        .pid
        .ok_or_else(|| anyhow::anyhow!("no pid to signal"))?;
    let detail = format!("pid {pid} {}", plan.command.as_deref().unwrap_or_default());
    let mut how = String::new();
    let terminated = store.guarded_reap(plan.resource_id.as_deref(), pid, plan.grace_seconds, detail.trim(), || {
    let signal = |sig: &str| {
        std::process::Command::new("kill")
            .args([sig, &pid.to_string()])
            .status()
            .is_ok_and(|s| s.success())
    };
    if !signal("-TERM") && process_running_or_unknown(pid) {
        return Err(another_core::Error::Invalid(format!("could not signal pid {pid}")));
    }
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while process_running_or_unknown(pid) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    #[cfg(target_os = "macos")]
    let stop_description = "terminated (SIGTERM)";
    #[cfg(not(target_os = "macos"))]
    let mut stop_description = "terminated (SIGTERM)";
    if process_running_or_unknown(pid) {
        #[cfg(target_os = "macos")]
        {
            how = format!("pid {pid} is still running after SIGTERM; stop it manually");
            return Ok(false);
        }
        #[cfg(not(target_os = "macos"))]
        {
            if !force {
                how = format!("pid {pid} is still running after SIGTERM; re-run with --force to send SIGKILL");
                return Ok(false);
            }
            if !signal("-KILL") && !linux_process_gone(std::path::Path::new("/proc"), pid) {
                return Err(another_core::Error::Invalid(format!("could not force-stop pid {pid}")));
            }
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !linux_process_gone(std::path::Path::new("/proc"), pid) && std::time::Instant::now() < deadline {
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
            if !linux_process_gone(std::path::Path::new("/proc"), pid) {
                how = format!("pid {pid} termination could not be confirmed");
                return Ok(false);
            }
            stop_description = "killed (SIGKILL)";
        }
    }
    how = stop_description.into();
    Ok(true)
    })?;
    if !terminated {
        plan.outcome = Some(how);
        return Ok(plan);
    }
    plan.executed = true;
    plan.outcome = Some(format!("pid {pid} {how}"));
    Ok(plan)
}

#[cfg(target_os = "linux")]
fn process_running_or_unknown(pid: u32) -> bool {
    !linux_process_gone(std::path::Path::new("/proc"), pid)
}

#[cfg(all(not(windows), not(target_os = "linux")))]
fn process_running_or_unknown(pid: u32) -> bool {
    scan::alive(pid)
}

#[cfg(any(all(not(windows), not(target_os = "macos")), test))]
fn linux_process_gone(proc_root: &std::path::Path, pid: u32) -> bool {
    if std::fs::metadata(proc_root.join("self/stat")).is_err() {
        return false;
    }
    match std::fs::read_to_string(proc_root.join(pid.to_string()).join("stat")) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Ok(stat) => {
            stat.rsplit_once(')')
                .and_then(|(_, rest)| rest.split_whitespace().next())
                == Some("Z")
        }
        Err(_) => false,
    }
}

#[cfg(test)]
mod process_exit_tests {
    use super::*;

    #[test]
    fn missing_proc_or_unknown_state_cannot_confirm_exit() {
        let temp = tempfile::tempdir().unwrap();
        assert!(!linux_process_gone(temp.path(), 42));
        std::fs::create_dir(temp.path().join("self")).unwrap();
        std::fs::write(temp.path().join("self/stat"), "self").unwrap();
        std::fs::create_dir(temp.path().join("42")).unwrap();
        std::fs::write(temp.path().join("42/stat"), "42 (name) R 0").unwrap();
        assert!(!linux_process_gone(temp.path(), 42));
        std::fs::write(temp.path().join("42/stat"), "bad").unwrap();
        assert!(!linux_process_gone(temp.path(), 42));
        std::fs::write(temp.path().join("42/stat"), "42 (name with ) paren) Z 0").unwrap();
        assert!(linux_process_gone(temp.path(), 42));
        assert!(linux_process_gone(temp.path(), 99));
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn termination_without_verified_identity_is_refused() {
        let home = tempfile::tempdir().unwrap();
        let store = Store::open(home.path()).unwrap();
        let plan = ReapPlan {
            target: "pid:123".into(),
            resource_id: None,
            pid: Some(123),
            command: None,
            age_seconds: Some(100),
            grace_seconds: 0,
            eligible: true,
            blockers: vec![],
            executed: false,
            outcome: None,
            windows_identity: None,
        };
        assert!(execute(&store, plan, false).is_err());
    }
}
