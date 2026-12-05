//! Alert detectors (part 2): stale agents, runaway and duplicate processes, host pressure.
//! The host is a scripted probe here; every secret is a throwaway written by the test.

use std::cell::{Cell, RefCell};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use another_core::alerts::*;
use another_core::detectors::*;
use another_core::*;
use serde_json::Value;

const T0: i64 = 1_800_000_000_000;
const MIN: i64 = 60_000;
const GIB: u64 = 1024 * 1024 * 1024;

/// A webhook endpoint that answers 200 and keeps the bodies.
#[derive(Default)]
struct Sink {
    bodies: RefCell<Vec<Value>>,
}

impl WebhookSender for Sink {
    fn post(&self, _: &str, _: &[(&str, String)], body: &[u8], _: Duration) -> PostOutcome {
        self.bodies
            .borrow_mut()
            .push(serde_json::from_slice(body).unwrap());
        PostOutcome::Status(200)
    }
}

impl Sink {
    /// The bodies received since the last call, as (event, status, summary).
    fn take(&self) -> Vec<(String, String, String)> {
        self.bodies
            .borrow_mut()
            .drain(..)
            .map(|b| {
                (
                    b["event"].as_str().unwrap_or_default().to_string(),
                    b["status"].as_str().unwrap_or_default().to_string(),
                    b["summary"].as_str().unwrap_or_default().to_string(),
                )
            })
            .collect()
    }
}

/// A scripted host.
#[derive(Default)]
struct Probe {
    host: RefCell<Option<HostSample>>,
    procs: RefCell<Vec<ProcSample>>,
    looked: Cell<u32>,
}

impl HostProbe for Probe {
    fn host(&self) -> Option<HostSample> {
        self.looked.set(self.looked.get() + 1);
        *self.host.borrow()
    }

    fn processes(&self) -> Vec<ProcSample> {
        self.looked.set(self.looked.get() + 1);
        self.procs.borrow().clone()
    }
}

struct Fx {
    _dir: tempfile::TempDir,
    root: PathBuf,
    home: PathBuf,
    store: Store,
    clock: Arc<AtomicI64>,
    secret: PathBuf,
    sink: Sink,
    probe: Probe,
}

impl Fx {
    fn new() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let home = root.join("home");
        let (clock, handle) = Clock::manual(T0);
        let store = Store::open_with_clock(&home, clock)
            .unwrap()
            .unguarded_repair();
        let secret = root.join("hook.secret");
        std::fs::write(&secret, "detector-test-secret-0123456789\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o600)).unwrap();
        }
        Fx {
            _dir: dir,
            root,
            home,
            store,
            clock: handle,
            secret,
            sink: Sink::default(),
            probe: Probe::default(),
        }
    }

    fn advance(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    fn subscribe(&self, events: &[&str]) {
        self.store
            .subscribe(
                &self.home,
                &SubscribeCaller::Owner,
                NewSubscription {
                    label: "watch".into(),
                    subscriber: Some("fleshapron".into()),
                    events: events.iter().map(|s| s.to_string()).collect(),
                    scopes: vec!["all".into()],
                    channels: vec![AlertChannel::Webhook {
                        url: "https://hooks.example.test/another".into(),
                        secret_file: self.secret.clone(),
                    }],
                },
            )
            .unwrap();
    }

    fn pass(&self) -> PassReport {
        let jitter = || 0.0;
        Dispatcher {
            home: &self.home,
            sender: &self.sink,
            policy: RetryPolicy::default(),
            jitter: &jitter,
        }
        .pass_with_probe(&self.store, &self.probe)
        .unwrap()
    }

    /// Run one pass every `step` for `total`, and return what was delivered.
    fn run(&self, total: i64, step: i64) -> Vec<(String, String, String)> {
        let mut t = 0;
        while t < total {
            self.advance(step);
            t += step;
            self.pass();
        }
        self.sink.take()
    }

    fn project(&self, name: &str) -> PathBuf {
        let p = self.root.join(name);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    fn legacy_agent(&self, name: &str, project: &std::path::Path) -> Agent {
        self.store
            .register_agent(RegisterAgent {
                name: name.into(),
                program: Program::Claude,
                project: Some(project.to_string_lossy().into_owned()),
                model: None,
                description: None,
            })
            .unwrap()
    }
}

fn proc(pid: u32, ppid: u32, exe: &str, command: &str, cwd: &std::path::Path) -> ProcSample {
    ProcSample {
        pid,
        ppid,
        started: u64::from(pid) * 10,
        exe: exe.into(),
        verb: command.split(' ').nth(1).map(str::to_string),
        command_hash: command.into(),
        cwd: Some(cwd.to_path_buf()),
        rss_bytes: 100 * 1024 * 1024,
        cpu_seconds: 0.0,
    }
}

fn host(load1: f64, memory_percent: f64, swap_percent: Option<f64>) -> HostSample {
    HostSample {
        load1,
        cores: 8,
        memory_percent,
        swap_percent,
    }
}

#[test]
fn a_rule_raises_once_after_its_hold_and_clears_once_below_the_clear_limit() {
    let rule = Rule {
        raise_at: 10.0,
        clear_below: 5.0,
        raise_after_s: 60,
        clear_after_s: 30,
    };
    let mut t = Track::default();
    // Over, but not yet for the hold time; a dip resets the wait.
    assert_eq!(rule.step(&mut t, 12.0, 0), None);
    assert_eq!(rule.step(&mut t, 12.0, 50_000), None);
    assert_eq!(rule.step(&mut t, 9.0, 55_000), None);
    assert_eq!(rule.step(&mut t, 12.0, 60_000), None);
    assert_eq!(rule.step(&mut t, 12.0, 119_000), None);
    assert_eq!(rule.step(&mut t, 12.0, 120_000), Some(Crossing::Raised));
    // Still over: no repeat.
    for at in (130_000..400_000).step_by(10_000) {
        assert_eq!(rule.step(&mut t, 15.0, at), None);
    }
    // Between the limits: still raised, no clear.
    assert_eq!(rule.step(&mut t, 7.0, 400_000), None);
    assert_eq!(rule.step(&mut t, 7.0, 900_000), None);
    // Under the clear limit, but not for the hold time; a rise resets it.
    assert_eq!(rule.step(&mut t, 4.0, 910_000), None);
    assert_eq!(rule.step(&mut t, 6.0, 930_000), None);
    assert_eq!(rule.step(&mut t, 4.0, 940_000), None);
    assert_eq!(rule.step(&mut t, 4.0, 969_000), None);
    assert_eq!(rule.step(&mut t, 4.0, 970_000), Some(Crossing::Cleared));
    assert_eq!(rule.step(&mut t, 1.0, 999_000), None);
}

/// A dedicated joined actor with no hooks, no
/// Herdr pane, no transport session. It goes stale and recovers on Another's own clock.
#[test]
fn a_joined_agent_with_no_pane_or_hooks_goes_stale_and_recovers() {
    let fx = Fx::new();
    fx.subscribe(&["agent.stale"]);
    let actor = fx.store.join_actor("worker").unwrap();
    let name = actor.actor.name.clone();
    assert!(fx.store.transport_sessions().unwrap().is_empty());
    // Heartbeats every 10 minutes keep it fresh.
    for _ in 0..6 {
        assert!(fx.run(10 * MIN, MIN).is_empty());
        fx.store.actor_heartbeat(&actor.proof).unwrap();
    }
    // Silent: one alert at 15 minutes, then nothing more.
    let got = fx.run(14 * MIN, MIN);
    assert!(got.is_empty(), "{got:?}");
    let got = fx.run(MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, "agent.stale");
    assert_eq!(got[0].1, "raised");
    assert!(got[0].2.contains(&name), "{got:?}");
    assert!(fx.run(60 * MIN, MIN).is_empty());
    assert!(fx
        .store
        .joined_actors_with_thresholds(900, 900)
        .unwrap()
        .iter()
        .any(|joined| joined.name == name && joined.stale));
    // Attributed activity on Another's clock clears the alert.
    fx.store.actor_activity(&actor.proof).unwrap();
    let got = fx.run(5 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(
        (got[0].0.as_str(), got[0].1.as_str()),
        ("agent.stale", "cleared")
    );
    // A second episode is its own alert.
    let got = fx.run(40 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].1, "raised");
    // Ending the session while stale closes the episode once.
    fx.store.end_actor_session(&actor.proof, "bye").unwrap();
    let got = fx.run(5 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].1, "ended");
    assert!(fx.run(60 * MIN, MIN).is_empty());
}

/// Needs and the webhook share one away flag. `(stale, hung)`.
fn needs_flags(store: &Store, name: &str) -> (bool, bool) {
    let row = store
        .joined_actors()
        .unwrap()
        .into_iter()
        .find(|actor| actor.name == name)
        .unwrap_or_else(|| panic!("no joined actor {name}"));
    assert_eq!(
        row.away, row.stale,
        "needs away and stale diverged for {name}"
    );
    (row.stale, row.hung)
}

fn one_alert(got: Vec<(String, String, String)>, event: &str, status: &str) -> String {
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, event, "{got:?}");
    assert_eq!(got[0].1, status, "{got:?}");
    got[0].2.clone()
}

/// A non-default per-actor away threshold raises and clears once, at the same
/// moment `another needs` lists the actor.
#[test]
fn a_non_default_joined_away_threshold_drives_needs_and_the_webhook_once() {
    let fx = Fx::new();
    fx.subscribe(&["agent.stale"]);
    let actor = fx.store.join_actor("worker").unwrap();
    let name = actor.actor.name.clone();
    // Two minutes. The node-wide detector default is 15 minutes.
    fx.store.set_actor_away_after(&actor.proof, 120).unwrap();
    assert!(fx.store.transport_sessions().unwrap().is_empty());

    assert!(fx.run(MIN, MIN).is_empty());
    assert_eq!(needs_flags(&fx.store, &name), (false, false));

    let summary = one_alert(fx.run(MIN, MIN), "agent.stale", "raised");
    assert!(summary.contains(&name), "{summary}");
    assert!(summary.contains("limit 120 s"), "{summary}");
    assert_eq!(needs_flags(&fx.store, &name), (true, false));
    // Still away: the episode does not repeat.
    assert!(fx.run(MIN, MIN).is_empty());
    assert_eq!(needs_flags(&fx.store, &name), (true, false));

    fx.store.actor_heartbeat(&actor.proof).unwrap();
    let summary = one_alert(fx.run(MIN, MIN), "agent.stale", "cleared");
    assert!(summary.contains(&name), "{summary}");
    assert_eq!(needs_flags(&fx.store, &name), (false, false));
    // Still inside the two minute window: the clear does not repeat.
    assert!(fx.run(30_000, 30_000).is_empty());
    assert_eq!(needs_flags(&fx.store, &name), (false, false));
    // The next crossing is a new episode, once.
    let summary = one_alert(fx.run(30_000, 30_000), "agent.stale", "raised");
    assert!(summary.contains("limit 120 s"), "{summary}");
    assert_eq!(needs_flags(&fx.store, &name), (true, false));
    assert!(fx.run(30_000, 30_000).is_empty());
}

/// Hung uses the shared hung threshold while the actor's own away threshold is
/// still open. Raise, clear, a later away episode, and session end each fire once.
#[test]
fn joined_hung_and_away_each_raise_and_clear_once_on_the_webhook() {
    let fx = Fx::new();
    fx.subscribe(&["agent.stale", "agent.hung"]);
    let actor = fx.store.join_actor("worker").unwrap();
    let name = actor.actor.name.clone();
    // Longer than the 15 minute hung default, and longer than the node-wide
    // 15 minute stale rule, so a node-wide sample would go stale too early.
    fx.store
        .set_actor_away_after(&actor.proof, 30 * 60)
        .unwrap();
    fx.store
        .set_actor_work(&actor.proof, Some("review the checkout"))
        .unwrap();
    fx.store.actor_progress(&actor.proof).unwrap();

    assert!(fx.run(14 * MIN, MIN).is_empty());
    assert_eq!(needs_flags(&fx.store, &name), (false, false));
    let summary = one_alert(fx.run(MIN, MIN), "agent.hung", "raised");
    assert!(
        summary.contains(&name) && summary.contains("limit 900 s"),
        "{summary}"
    );
    assert!(summary.contains("review the checkout"), "{summary}");
    assert_eq!(needs_flags(&fx.store, &name), (false, true));
    assert!(fx.run(MIN, MIN).is_empty());

    // A heartbeat keeps the actor inside the away window and is not progress.
    fx.store.actor_heartbeat(&actor.proof).unwrap();
    assert!(fx.run(MIN, MIN).is_empty());
    assert_eq!(needs_flags(&fx.store, &name), (false, true));

    fx.store.actor_progress(&actor.proof).unwrap();
    let summary = one_alert(fx.run(MIN, MIN), "agent.hung", "cleared");
    assert!(summary.contains(&name), "{summary}");
    assert_eq!(needs_flags(&fx.store, &name), (false, false));

    // No declared work, so hung cannot start again. Fifteen minutes of silence
    // is the node-wide rule and must not raise. Thirty minutes is this actor's rule.
    fx.store.set_actor_work(&actor.proof, None).unwrap();
    assert!(fx.run(15 * MIN, MIN).is_empty());
    assert_eq!(needs_flags(&fx.store, &name), (false, false));
    assert!(fx.run(14 * MIN, MIN).is_empty());
    assert_eq!(needs_flags(&fx.store, &name), (false, false));
    let summary = one_alert(fx.run(MIN, MIN), "agent.stale", "raised");
    assert!(
        summary.contains(&name) && summary.contains("limit 1800 s"),
        "{summary}"
    );
    assert_eq!(needs_flags(&fx.store, &name), (true, false));
    assert!(fx.run(MIN, MIN).is_empty());

    fx.store.actor_heartbeat(&actor.proof).unwrap();
    one_alert(fx.run(MIN, MIN), "agent.stale", "cleared");
    assert_eq!(needs_flags(&fx.store, &name), (false, false));
    assert!(fx.run(MIN, MIN).is_empty());

    // A new hung episode, then the session ends: one `ended`, and nothing after.
    fx.store
        .set_actor_work(&actor.proof, Some("review the checkout"))
        .unwrap();
    fx.store.actor_progress(&actor.proof).unwrap();
    assert!(fx.run(14 * MIN, MIN).is_empty());
    one_alert(fx.run(MIN, MIN), "agent.hung", "raised");
    assert_eq!(needs_flags(&fx.store, &name), (false, true));
    fx.store.end_actor_session(&actor.proof, "bye").unwrap();
    one_alert(fx.run(MIN, MIN), "agent.hung", "ended");
    assert!(fx
        .store
        .joined_actors()
        .unwrap()
        .iter()
        .all(|actor| actor.name != name));
    assert!(fx.run(30 * MIN, MIN).is_empty());
}

/// The body names the agent by its Another address and carries the minimal fields.
#[test]
fn a_stale_alert_body_is_minimal_and_names_the_actor() {
    let fx = Fx::new();
    let shop = fx.project("shop");
    let agent = fx.legacy_agent("ann", &shop);
    fx.subscribe(&["agent.stale"]);
    fx.pass();
    fx.advance(31 * MIN);
    fx.pass();
    let bodies = fx.sink.bodies.borrow();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    let b = &bodies[0];
    assert_eq!(b["event"], "agent.stale");
    assert_eq!(b["status"], "raised");
    assert_eq!(b["agent"], agent.address.as_str());
    assert_eq!(b["subject"], agent.address.as_str());
    assert_eq!(b["project"], "shop");
    let summary = b["summary"].as_str().unwrap();
    assert!(
        summary.contains("31 min") && summary.contains("limit 15"),
        "{summary}"
    );
    assert!(b["pane"].is_null(), "no pane is involved");
}

/// A legacy agent's heartbeat and its own events in the log both count as alive.
#[test]
fn a_legacy_heartbeat_or_activity_in_the_log_keeps_an_agent_fresh() {
    let fx = Fx::new();
    let shop = fx.project("shop");
    let ann = fx.legacy_agent("ann", &shop);
    let bob = fx.legacy_agent("bob", &shop);
    // Registered and never heard from again: the control.
    let cid = fx.legacy_agent("cid", &shop);
    fx.subscribe(&["agent.stale"]);
    let mut got = Vec::new();
    for _ in 0..4 {
        got.extend(fx.run(10 * MIN, MIN));
        fx.store.heartbeat(&ann.address, false).unwrap();
        fx.store
            .send_message(SendMessage {
                from: bob.address.clone(),
                to: vec![ann.address.clone()],
                subject: "status".into(),
                body: "still here".into(),
                ..Default::default()
            })
            .unwrap();
    }
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].2.starts_with(&cid.address), "{got:?}");
}

/// Agents that were already silent when the detector was turned on are not reported.
#[test]
fn turning_the_stale_detector_on_does_not_report_old_silence() {
    let fx = Fx::new();
    let shop = fx.project("shop");
    let ann = fx.legacy_agent("ann", &shop);
    let departing = fx.store.join_actor("departing").unwrap();
    fx.advance(5 * 24 * 60 * MIN);
    fx.subscribe(&["agent.stale"]);
    assert!(fx.run(120 * MIN, MIN).is_empty());

    fx.store.heartbeat(&ann.address, false).unwrap();
    fx.store.end_actor_session(&departing.proof, "bye").unwrap();
    let got = fx.run(MIN, MIN);
    assert!(got.is_empty(), "{got:?}");

    let got = fx.run(16 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].1, "raised");
    assert!(got[0].2.starts_with(&ann.address), "{got:?}");
    fx.store.heartbeat(&ann.address, false).unwrap();
    let got = fx.run(MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].1, "cleared");
}

#[test]
fn a_process_over_the_memory_limit_alerts_once_and_clears_with_hysteresis() {
    let fx = Fx::new();
    let shop = fx.project("shop");
    let ann = fx.legacy_agent("ann", &shop);
    fx.subscribe(&["process.runaway"]);
    let mut p = proc(4242, 1, "cargo", "cargo test -p another-core", &shop);
    p.rss_bytes = 4 * GIB;
    fx.probe.procs.replace(vec![p.clone()]);
    // Not before 15 minutes over.
    assert!(fx.run(14 * MIN, MIN).is_empty());
    let got = fx.run(2 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(
        (got[0].0.as_str(), got[0].1.as_str()),
        ("process.runaway", "raised")
    );
    assert!(
        got[0].2.contains("pid 4242 cargo") && got[0].2.contains("4.0 GiB"),
        "{got:?}"
    );
    assert!(fx.run(60 * MIN, MIN).is_empty(), "repeated while over");
    // Between the limits (2.7 GiB): no clear.
    p.rss_bytes = 27 * GIB / 10;
    fx.probe.procs.replace(vec![p.clone()]);
    assert!(fx.run(30 * MIN, MIN).is_empty());
    // Under 2.5 GiB for 5 minutes: one clear.
    p.rss_bytes = 2 * GIB;
    fx.probe.procs.replace(vec![p.clone()]);
    assert!(fx.run(4 * MIN, MIN).is_empty());
    let got = fx.run(2 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].1, "cleared");
    // A new episode, then the process exits while raised: one `gone`.
    p.rss_bytes = 5 * GIB;
    fx.probe.procs.replace(vec![p.clone()]);
    let got = fx.run(16 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    fx.probe.procs.replace(Vec::new());
    let got = fx.run(2 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].1, "gone");
    assert!(fx.run(30 * MIN, MIN).is_empty());
    let _ = ann;
}

#[test]
fn a_runaway_process_is_attributed_to_the_agent_of_its_directory() {
    let fx = Fx::new();
    let shop = fx.project("shop");
    let ann = fx.legacy_agent("ann", &shop);
    let worktree = shop.join("crates").join("core");
    std::fs::create_dir_all(&worktree).unwrap();
    fx.subscribe(&["process.runaway"]);
    let mut p = proc(77, 1, "python3", "python3 train.py", &worktree);
    p.rss_bytes = 6 * GIB;
    fx.probe.procs.replace(vec![p]);
    for _ in 0..16 {
        fx.advance(MIN);
        fx.pass();
    }
    let bodies = fx.sink.bodies.borrow();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert_eq!(bodies[0]["agent"], ann.address.as_str());
    assert_eq!(bodies[0]["project"], "shop");
    assert_eq!(bodies[0]["path"], worktree.display().to_string().as_str());
    // The command line is never sent, only the executable.
    let text = bodies[0].to_string();
    assert!(!text.contains("train.py"), "{text}");
}

#[test]
fn a_process_busy_on_cpu_for_the_hold_time_alerts_once_and_clears() {
    let fx = Fx::new();
    let shop = fx.project("shop");
    fx.subscribe(&["process.runaway"]);
    let mut p = proc(900, 1, "node", "node build.js", &shop);
    // One full core: one CPU second per second.
    for _ in 0..14 {
        fx.advance(MIN);
        p.cpu_seconds += 60.0;
        fx.probe.procs.replace(vec![p.clone()]);
        fx.pass();
    }
    assert!(fx.sink.take().is_empty());
    for _ in 0..3 {
        fx.advance(MIN);
        p.cpu_seconds += 60.0;
        fx.probe.procs.replace(vec![p.clone()]);
        fx.pass();
    }
    let got = fx.sink.take();
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].2.contains("CPU 100%"), "{got:?}");
    // Idle for 5 minutes: one clear.
    for _ in 0..7 {
        fx.advance(MIN);
        p.cpu_seconds += 1.0;
        fx.probe.procs.replace(vec![p.clone()]);
        fx.pass();
    }
    let got = fx.sink.take();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].1, "cleared");
}

#[test]
fn two_runs_of_one_job_in_one_directory_alert_once_and_clear_when_one_is_left() {
    let fx = Fx::new();
    let wt = fx.project("another-pr292-sync");
    let other = fx.project("elsewhere");
    let ann = fx.legacy_agent("ann", &wt);
    fx.subscribe(&["process.duplicate"]);
    let cmd = "cargo test -p another-core";
    let first = proc(100, 1, "cargo", cmd, &wt);
    let second = proc(200, 1, "cargo", cmd, &wt);
    // A child of the first run with the same command line is that run, not a third.
    let child = proc(101, 100, "cargo", cmd, &wt);
    // The same command elsewhere and a different job here are not duplicates.
    let elsewhere = proc(300, 1, "cargo", cmd, &other);
    let build = proc(400, 1, "cargo", "cargo build", &wt);
    let not_a_job = proc(500, 1, "rustc", "rustc x", &wt);
    let twin = proc(501, 1, "rustc", "rustc x", &wt);
    fx.probe.procs.replace(vec![
        first.clone(),
        second.clone(),
        child.clone(),
        elsewhere,
        build,
        not_a_job,
        twin,
    ]);
    assert!(fx.run(4 * MIN, MIN).is_empty());
    let got = fx.run(2 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(
        (got[0].0.as_str(), got[0].1.as_str()),
        ("process.duplicate", "raised")
    );
    assert!(got[0].2.starts_with("2 runs of cargo test in"), "{got:?}");
    assert!(
        got[0].2.contains("100") && got[0].2.contains("200"),
        "{got:?}"
    );
    assert!(
        fx.run(60 * MIN, MIN).is_empty(),
        "repeated while duplicated"
    );
    // The second run ends: one clear after the hold.
    fx.probe.procs.replace(vec![first, child]);
    assert!(fx.run(MIN, MIN).is_empty());
    let got = fx.run(2 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].1, "cleared");
    let _ = ann;
}

#[test]
fn runs_whose_command_line_could_not_be_read_are_never_duplicates() {
    // macOS and Windows can read a process's name and directory but not its command line.
    // The probe then leaves the hash empty: two unrelated jobs must not match on that.
    let fx = Fx::new();
    let wt = fx.project("unread");
    fx.subscribe(&["process.duplicate"]);
    let unread = |pid| ProcSample {
        verb: None,
        ..proc(pid, 1, "make", "", &wt)
    };
    fx.probe
        .procs
        .replace(vec![unread(100), unread(200), unread(300)]);
    assert!(fx.run(4 * MIN, MIN).is_empty());
    assert!(fx.run(60 * MIN, MIN).is_empty());
}

#[test]
fn host_pressure_alerts_once_per_measure_and_clears_with_hysteresis() {
    let fx = Fx::new();
    fx.subscribe(&["host.pressure"]);
    // 8 cores: load 30 is 3.75 per core, over 3; memory 95%; swap 85%.
    fx.probe.host.replace(Some(host(30.0, 95.0, Some(85.0))));
    assert!(fx.run(4 * MIN, MIN).is_empty());
    let mut got = fx.run(2 * MIN, MIN);
    got.sort();
    assert_eq!(got.len(), 3, "{got:?}");
    assert!(got
        .iter()
        .all(|g| g.0 == "host.pressure" && g.1 == "raised"));
    assert!(
        got.iter().any(|g| g.2.contains("host load 30.0 over 24.0")),
        "{got:?}"
    );
    assert!(got.iter().any(|g| g.2.contains("memory 95%")), "{got:?}");
    assert!(got.iter().any(|g| g.2.contains("swap 85%")), "{got:?}");
    assert!(fx.run(60 * MIN, MIN).is_empty(), "repeated while over");
    // Load between the limits (2.5 per core), memory and swap well under: only those clear.
    fx.probe.host.replace(Some(host(20.0, 50.0, Some(10.0))));
    let got = fx.run(30 * MIN, MIN);
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(got.iter().all(|g| g.1 == "cleared"));
    assert!(!got.iter().any(|g| g.2.contains("load")), "{got:?}");
    // Load under 2 per core for 5 minutes: the last clear.
    fx.probe.host.replace(Some(host(8.0, 50.0, Some(10.0))));
    let got = fx.run(6 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].2.contains("load"), "{got:?}");
}

#[test]
fn a_host_without_swap_has_no_swap_alert() {
    let fx = Fx::new();
    fx.subscribe(&["host.pressure"]);
    fx.probe.host.replace(Some(host(1.0, 10.0, None)));
    assert!(fx.run(30 * MIN, MIN).is_empty());
}

/// Nothing is read from the host unless a subscription asks for a detector type.
#[test]
fn detectors_do_not_look_at_the_host_unless_subscribed() {
    let fx = Fx::new();
    fx.subscribe(&["queue.done"]);
    fx.probe.host.replace(Some(host(100.0, 99.0, Some(99.0))));
    fx.run(30 * MIN, MIN);
    assert_eq!(fx.probe.looked.get(), 0);
}

/// Samples are taken at most every `sample_every_s`, whatever the pass rate.
#[test]
fn the_host_is_sampled_at_most_every_sample_interval() {
    let fx = Fx::new();
    fx.subscribe(&["host.pressure"]);
    fx.probe.host.replace(Some(host(1.0, 10.0, None)));
    fx.run(5 * MIN, 2_000);
    assert_eq!(fx.probe.looked.get(), 10);
}

#[test]
fn detector_limits_come_from_the_settings_file_and_a_bad_file_stops_only_the_detectors() {
    let fx = Fx::new();
    fx.subscribe(&["host.pressure", "queue.proposed"]);
    let file = fx.home.join(ALERTS_DIR).join(DETECTORS_FILE);
    std::fs::write(
        &file,
        r#"{"sample_every_s": 60,
            "host_memory_percent": {"raise_at": 50, "clear_below": 40, "raise_after_s": 0, "clear_after_s": 0}}"#,
    )
    .unwrap();
    assert_eq!(
        load_config(&fx.home).unwrap().host_memory_percent.raise_at,
        50.0
    );
    fx.probe.host.replace(Some(host(1.0, 60.0, None)));
    let got = fx.run(2 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    assert!(got[0].2.contains("memory 60%"), "{got:?}");
    // A limit whose clear is not below its raise is refused, and named.
    std::fs::write(
        &file,
        r#"{"host_swap_percent": {"raise_at": 50, "clear_below": 50, "raise_after_s": 0, "clear_after_s": 0}}"#,
    )
    .unwrap();
    let report = fx.pass();
    assert_eq!(report.problems.len(), 1, "{report:?}");
    assert!(
        report.problems[0].contains("host_swap_percent"),
        "{report:?}"
    );
    // Other alerts are still delivered.
    let proposed = fx.store.queue_propose(
        &QueueCaller::Owner,
        ProposeItem {
            title: "Fix it".into(),
            scope: Some("M7".into()),
            done_when: Some("tests pass".into()),
            ..Default::default()
        },
    );
    assert!(proposed.is_ok(), "{proposed:?}");
    fx.advance(MIN);
    fx.pass();
    let got = fx.sink.take();
    assert_eq!(got.len(), 1, "{got:?}");
    assert_eq!(got[0].0, "queue.proposed");
}

/// Part 1 bodies keep their exact shape: the detector fields appear only on detector alerts.
#[test]
fn bodies_of_other_alerts_have_no_detector_fields() {
    let ev = AlertEvent {
        event: "queue.done".into(),
        event_id: "ev1".into(),
        source: "another".into(),
        ..Default::default()
    };
    let body: Value = serde_json::from_slice(&webhook_body("sub_1", &ev)).unwrap();
    for field in ["subject", "summary", "path"] {
        assert!(body.get(field).is_none(), "{field} in {body}");
    }
}

/// A part 1 alerts database (schema v2, no detector tables) gains them on open, and the
/// detectors work on it.
#[test]
fn a_v2_alerts_database_is_upgraded_for_the_detectors() {
    let fx = Fx::new();
    fx.subscribe(&["host.pressure"]);
    AlertStore::open(&fx.home).unwrap();
    let path = fx.home.join(ALERTS_DIR).join(ALERTS_DB);
    let db = rusqlite::Connection::open(&path).unwrap();
    db.execute_batch(
        "DROP TABLE detector_state;
         DROP TABLE actor_seen;
         PRAGMA user_version = 2;",
    )
    .unwrap();
    drop(db);
    fx.probe.host.replace(Some(host(1.0, 95.0, None)));
    let got = fx.run(6 * MIN, MIN);
    assert_eq!(got.len(), 1, "{got:?}");
    let db = rusqlite::Connection::open(&path).unwrap();
    let v: i64 = db
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(v, 3);
}
