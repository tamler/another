//! Wake by headless resume, with a notification fallback (docs/WAKE.md, "Resume wake and notification fallback").
//!
//! The harness and the notifier are fake scripts in a temp directory that record their
//! arguments and working directory. No shell is involved in the code under test, so an
//! argument with shell syntax in it must arrive as one untouched argument.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use another::transport::resume::{resume_argv, ResumeTransport};
use another::transport::{Transport, WakeOutcome};
use another::wake::Waker;
use another_core::*;

const RECORDER: &str = r#"#!/bin/sh
out='@OUT@'
{ pwd; for a in "$@"; do printf '%s\n' "$a"; done; } > "$out"
@TAIL@
"#;

struct Fx {
    _dir: tempfile::TempDir,
    root: PathBuf,
    store: Store,
    clock: Arc<AtomicI64>,
    waker: Waker,
}

fn script(path: &Path, out: &Path, tail: &str) {
    let text = RECORDER
        .replace("@OUT@", &out.display().to_string())
        .replace("@TAIL@", tail);
    std::fs::write(path, text).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

impl Fx {
    fn new(tail: &str) -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("work")).unwrap();
        script(&root.join("harness"), &root.join("harness.out"), tail);
        script(&root.join("notify"), &root.join("notify.out"), "exit 0");
        let (clock, handle) = Clock::manual(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as i64,
        );
        let store = Store::open_with_clock(&root.join("home"), clock)
            .unwrap()
            .unguarded_repair();
        for name in ["sender", "worker"] {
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
        let mut waker = Waker::with_transports(Vec::new());
        waker.settle = Duration::ZERO;
        waker.resume_program = Some(root.join("harness"));
        waker.resume_window = Some(Duration::from_millis(300));
        waker.notifier.program = Some(root.join("notify"));
        Fx {
            _dir: dir,
            root,
            store,
            clock: handle,
            waker,
        }
    }

    fn stamp(&self, client: &str, target: &str) {
        let cwd = self.root.join("work");
        self.store
            .stamp_transport_session(
                "worker",
                "sess-1",
                "resume",
                target,
                client,
                cwd.to_str().unwrap(),
            )
            .unwrap();
    }

    fn mail(&self, subject: &str) {
        self.store
            .send_message(SendMessage {
                from: "sender".into(),
                to: vec!["worker".into()],
                subject: subject.into(),
                body: "body".into(),
                ..Default::default()
            })
            .unwrap();
    }

    fn tick(&mut self) -> Vec<(String, String)> {
        self.clock.fetch_add(3000, Ordering::SeqCst);
        self.waker
            .tick(&self.store)
            .unwrap()
            .into_iter()
            .map(|e| (e.action, e.detail))
            .collect()
    }

    fn recorded(&self, name: &str) -> Option<Vec<String>> {
        std::fs::read_to_string(self.root.join(name))
            .ok()
            .map(|t| t.lines().map(String::from).collect())
    }
}

#[test]
fn argv_per_harness_is_one_argument_per_value() {
    let line = "mail; $(touch x) `id`";
    assert_eq!(
        resume_argv("claude", "S", line).unwrap(),
        ["claude", "--resume", "S", "-p", line]
    );
    assert_eq!(
        resume_argv("codex", "S", line).unwrap(),
        ["codex", "exec", "resume", "S", line]
    );
    assert_eq!(
        resume_argv("grok", "S", line).unwrap(),
        ["grok", "--resume", "S", "-p", line]
    );
    assert_eq!(
        resume_argv("agy", "S", line).unwrap(),
        ["agy", "--conversation", "S", "-p", line]
    );
    assert!(resume_argv("cursor", "S", line).is_none());
}

#[test]
fn ended_session_is_resumed_in_its_directory_without_a_shell() {
    let mut fx = Fx::new("exec sleep 2");
    fx.stamp("claude", "ended");
    fx.mail("Review `rm -rf /` please");
    let events = fx.tick();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].0, "started", "{events:?}");
    let seen = fx.recorded("harness.out").expect("harness ran");
    assert_eq!(seen[0], fx.root.join("work").display().to_string());
    assert_eq!(&seen[1..4], ["--resume", "sess-1", "-p"], "{seen:?}");
    assert!(seen[4].starts_with("Another:"), "{seen:?}");
    assert_eq!(seen.len(), 5, "the line is one argument: {seen:?}");
    assert!(fx.recorded("notify.out").is_none());
}

#[test]
fn dead_process_chain_is_resumed_and_a_failing_harness_is_undelivered() {
    let mut fx = Fx::new("exit 3");
    let mut child = std::process::Command::new("true").spawn().unwrap();
    child.wait().unwrap();
    fx.stamp("codex", &format!("pids:{}", child.id()));
    fx.mail("hello");
    let events = fx.tick();
    assert_eq!(events[0].0, "undelivered", "{events:?}");
    let seen = fx.recorded("harness.out").unwrap();
    assert_eq!(&seen[1..4], ["exec", "resume", "sess-1"], "{seen:?}");
}

#[test]
fn live_process_is_never_resumed_and_gets_one_notification_per_batch() {
    let mut fx = Fx::new("exit 0");
    fx.stamp("claude", &format!("pids:{}", std::process::id()));
    fx.mail("first");
    let events = fx.tick();
    assert_eq!(events[0].0, "notified", "{events:?}");
    assert!(
        fx.recorded("harness.out").is_none(),
        "no resume of a live session"
    );
    let shown = fx.recorded("notify.out").expect("notifier ran");
    assert!(shown.iter().any(|a| a.contains("first")), "{shown:?}");
    // The same batch, and new mail inside the gap, say nothing more.
    assert!(fx.tick().iter().all(|e| e.0 == "skipped"));
    fx.mail("second");
    let again = fx.tick();
    assert!(again.iter().all(|e| e.0 == "skipped"), "{again:?}");
    std::fs::remove_file(fx.root.join("notify.out")).unwrap();
    fx.clock.fetch_add(6 * 60_000, Ordering::SeqCst);
    let later = fx.tick();
    assert_eq!(later[0].0, "notified", "{later:?}");
    assert!(fx.recorded("harness.out").is_none());
}

#[test]
fn no_evidence_or_no_resume_flag_means_notify_only() {
    for (client, target) in [("claude", "unknown"), ("cursor", "ended")] {
        let mut fx = Fx::new("exit 0");
        fx.stamp(client, target);
        fx.mail("hello");
        let events = fx.tick();
        assert_eq!(events[0].0, "notified", "{client}: {events:?}");
        assert!(fx.recorded("harness.out").is_none(), "{client}");
    }
}

#[test]
fn transport_refuses_live_and_option_like_input() {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_str().unwrap();
    let mut rt = ResumeTransport::new("claude", "sess", cwd);
    rt.program = Some(PathBuf::from("/nonexistent/never-run"));
    let live = format!("pids:{}", std::process::id());
    assert_eq!(
        rt.wake(&live, "hi", None).outcome,
        WakeOutcome::RefusedBlocked
    );
    assert_eq!(
        rt.wake("unknown", "hi", None).outcome,
        WakeOutcome::RefusedBlocked
    );
    assert_eq!(
        rt.wake("ended", "--help", None).outcome,
        WakeOutcome::Undelivered
    );
    assert_eq!(
        rt.wake("ended", "hi", None).outcome,
        WakeOutcome::Undelivered
    );
    let gone = ResumeTransport::new("claude", "sess", "/nonexistent/dir");
    assert_eq!(
        gone.wake("ended", "hi", None).outcome,
        WakeOutcome::Undelivered
    );
    let dashed = ResumeTransport::new("claude", "--evil", cwd);
    assert_eq!(
        dashed.wake("ended", "hi", None).outcome,
        WakeOutcome::Undelivered
    );
}

#[test]
fn session_end_keeps_the_row_as_ended_and_a_new_run_replaces_it() {
    let fx = Fx::new("exit 0");
    fx.stamp("claude", "pids:99999999");
    assert!(fx.store.end_resume_session("worker", "sess-1").unwrap());
    let row = &fx.store.transport_sessions().unwrap()[0];
    assert_eq!(row.target, "ended");
    fx.stamp("claude", "pids:4242");
    assert_eq!(
        fx.store.transport_sessions().unwrap()[0].target,
        "pids:4242"
    );
    assert!(!fx.store.end_resume_session("worker", "other").unwrap());
}

#[test]
fn shell_syntax_in_the_line_arrives_literally_and_runs_nothing() {
    let fx = Fx::new("exit 0");
    let marker = fx.root.join("pwned");
    let line = format!(
        "hi `touch {0}` $(touch {0}); touch {0}\nsecond",
        marker.display()
    );
    let mut rt = ResumeTransport::new(
        "claude",
        "sess-9",
        &fx.root.join("work").display().to_string(),
    );
    rt.program = Some(fx.root.join("harness"));
    rt.window = Duration::from_millis(300);
    let _ = rt.wake("ended", &line, None);
    let seen = fx.recorded("harness.out").expect("harness ran");
    assert_eq!(seen.len(), 5, "{seen:?}");
    assert!(
        seen[4].contains("`touch") && seen[4].contains("$(touch"),
        "{seen:?}"
    );
    assert!(!seen[4].contains('\n'), "{seen:?}");
    assert!(!marker.exists());
    assert_eq!(
        rt.wake_argv("ended", &line)[0][0],
        fx.root.join("harness").display().to_string()
    );
}

#[test]
fn a_fast_clean_exit_is_unconfirmed() {
    let fx = Fx::new("exit 0");
    let mut rt = ResumeTransport::new("claude", "s", &fx.root.join("work").display().to_string());
    rt.program = Some(fx.root.join("harness"));
    rt.window = Duration::from_secs(2);
    assert_eq!(
        rt.wake("ended", "Another: x", None).outcome,
        WakeOutcome::Unconfirmed
    );
}

#[test]
fn a_corrupt_pid_record_is_refused() {
    let fx = Fx::new("exit 0");
    let rt = ResumeTransport::new("claude", "s", &fx.root.join("work").display().to_string());
    assert_eq!(
        rt.wake("pids:bad,99999999", "Another: x", None).outcome,
        WakeOutcome::RefusedBlocked
    );
}
