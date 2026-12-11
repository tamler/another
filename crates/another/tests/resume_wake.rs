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
        another::wake::set_resume_enabled(&store, "worker", true).unwrap();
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
        self.stamp_now(client, target);
        if target == "ended" {
            self.clock.fetch_add(3 * 60_000, Ordering::SeqCst);
        }
    }

    fn stamp_now(&self, client: &str, target: &str) {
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

fn only_target(fx: &Fx) -> String {
    fx.store.transport_sessions().unwrap()[0].target.clone()
}

#[test]
fn headless_resume_is_off_unless_the_owner_switched_it_on() {
    let mut fx = Fx::new("exit 0");
    another::wake::set_resume_enabled(&fx.store, "worker", false).unwrap();
    fx.stamp("claude", "ended");
    fx.mail("hello");
    let events = fx.tick();
    assert_eq!(events[0].0, "notified", "{events:?}");
    assert!(events[0].1.contains("off for this agent"));
    assert!(fx.recorded("harness.out").is_none(), "no resume while off");
}

#[test]
fn mail_from_another_node_never_starts_a_headless_turn() {
    let mut fx = Fx::new("exit 0");
    fx.stamp("claude", "ended");
    fx.mail("from afar");
    let db = rusqlite::Connection::open(fx.store.db_path().unwrap()).unwrap();
    db.pragma_update(None, "foreign_keys", false).unwrap();
    db.execute(
        "UPDATE agents SET node_id = 'peer-node' WHERE name = 'sender'",
        [],
    )
    .unwrap();
    drop(db);
    let events = fx.tick();
    assert_eq!(events[0].0, "notified", "{events:?}");
    assert!(events[0].1.contains("another node"), "{events:?}");
    assert!(fx.recorded("harness.out").is_none());
}

#[test]
fn resumes_are_rate_limited_per_agent() {
    let mut fx = Fx::new("exit 0");
    fx.stamp("claude", "ended");
    fx.mail("one");
    assert_eq!(fx.tick()[0].0, "unconfirmed");
    std::fs::remove_file(fx.root.join("harness.out")).unwrap();
    // Past the row gap, inside the agent's rate limit: a notification, no second run.
    fx.mail("two");
    fx.clock.fetch_add(2 * 60_000, Ordering::SeqCst);
    let events = fx.tick();
    assert_eq!(events[0].0, "notified", "{events:?}");
    assert!(events[0].1.contains("rate limit"), "{events:?}");
    assert!(fx.recorded("harness.out").is_none());
    fx.clock.fetch_add(11 * 60_000, Ordering::SeqCst);
    assert_eq!(fx.tick()[0].0, "unconfirmed");
    assert!(fx.recorded("harness.out").is_some());
}

#[test]
fn a_session_that_ended_a_moment_ago_may_be_resumed_by_hand_and_waits() {
    let mut fx = Fx::new("exit 0");
    fx.stamp_now("claude", "ended");
    fx.mail("hello");
    let events = fx.tick();
    assert_eq!(events[0].0, "skipped", "{events:?}");
    assert!(events[0].1.contains("by hand"), "{events:?}");
    assert!(fx.recorded("harness.out").is_none());
    assert!(
        fx.recorded("notify.out").is_none(),
        "no notification either"
    );
    fx.clock.fetch_add(3 * 60_000, Ordering::SeqCst);
    assert_eq!(fx.tick()[0].0, "unconfirmed");
}

#[test]
fn a_running_resume_is_the_sessions_process_and_blocks_a_second_one() {
    let mut fx = Fx::new("exec sleep 5");
    fx.stamp("claude", "ended");
    fx.mail("one");
    assert_eq!(fx.tick()[0].0, "started");
    let target = only_target(&fx);
    assert!(target.starts_with("pids:"), "{target}");
    std::fs::remove_file(fx.root.join("harness.out")).unwrap();
    fx.mail("two");
    fx.clock.fetch_add(15 * 60_000, Ordering::SeqCst);
    let events = fx.tick();
    assert_eq!(events[0].0, "notified", "{events:?}");
    assert!(fx.recorded("harness.out").is_none(), "no second writer");
}

#[test]
fn a_wake_is_recorded_on_its_session_even_when_a_hook_moved_the_target() {
    let fx = Fx::new("exit 0");
    fx.stamp("claude", "ended");
    // The resumed session's own hook ran during the watch window.
    fx.stamp_now("claude", "pids:4242");
    fx.store
        .record_transport_wake(&TransportWake {
            agent: "worker".into(),
            session_id: Some("sess-1".into()),
            transport: "resume".into(),
            target: "ended".into(),
            outcome: WakeOutcome::Started,
            detail: "x".into(),
            kind: WakeKind::Mail,
            message_ids: Vec::new(),
            trigger: "daemon".into(),
        })
        .unwrap();
    let rows = fx.store.transport_sessions().unwrap();
    assert_eq!(rows.len(), 1, "no phantom row: {rows:?}");
    assert_eq!(rows[0].last_wake_outcome.as_deref(), Some("started"));
}

#[test]
fn a_resume_row_moves_to_a_transport_even_when_the_target_text_matches() {
    let fx = Fx::new("exit 0");
    fx.stamp_now("claude", "unknown");
    fx.store
        .stamp_transport_session("worker", "sess-1", "herdr", "unknown", "claude", "/")
        .unwrap();
    assert_eq!(fx.store.transport_sessions().unwrap()[0].transport, "herdr");
}

#[test]
fn a_joined_actors_ended_resume_row_survives_session_end_and_can_be_reserved() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("home")).unwrap();
    let actor = store.join_actor("res-actor").unwrap();
    let cwd = dir.path().to_string_lossy().into_owned();
    store
        .stamp_actor_transport_session(
            &actor.proof,
            "s-1",
            "resume",
            "pids:99999999",
            "claude",
            &cwd,
        )
        .unwrap();
    assert!(store.end_actor_resume_session(&actor.proof, "s-1").unwrap());
    store.end_actor_session(&actor.proof, "end-1").unwrap();
    let rows = store.transport_sessions().unwrap();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(
        (rows[0].transport.as_str(), rows[0].target.as_str()),
        ("resume", "ended")
    );
    let reserved = store
        .reserve_alert_wake(&rows[0], true, (60_000, 600_000))
        .unwrap();
    assert!(
        !matches!(reserved, Reservation::Reserved(_)),
        "a closed scope is never resumed: {reserved:?}"
    );
}

fn cli(home: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(home)
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn resume_is_not_a_manual_wake_target_and_the_switch_is_the_owners() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    Store::open(&home).unwrap();
    let out = cli(
        &home,
        &[
            "--unguarded-repair",
            "wake",
            "set",
            "--agent",
            "worker",
            "--via",
            "resume",
            "--target",
            "x",
        ],
    );
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("belongs to the daemon"));
    let out = cli(&home, &["wake", "resume", "--agent", "worker"]);
    assert!(
        !out.status.success(),
        "no terminal, no typed yes, no switch"
    );
    assert!(!home.join("resume-wake.json").exists());
}

fn joined_ended(store: &Store, dir: &Path, name: &str) -> (RegisteredActor, TransportSession) {
    let actor = store.join_actor(name).unwrap();
    let cwd = dir.to_string_lossy().into_owned();
    store
        .stamp_actor_transport_session(
            &actor.proof,
            "s-1",
            "resume",
            "pids:99999999",
            "claude",
            &cwd,
        )
        .unwrap();
    assert!(store.end_actor_resume_session(&actor.proof, "s-1").unwrap());
    store.end_actor_session(&actor.proof, "end-1").unwrap();
    let row = store.transport_sessions().unwrap().remove(0);
    (actor, row)
}

#[test]
fn a_revoked_joined_actor_keeps_no_resume_row_and_is_never_reserved() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("home")).unwrap();
    let (actor, row) = joined_ended(&store, dir.path(), "revoked-actor");
    store.remove_joined_actor(&actor.actor.name).unwrap();
    assert!(store.transport_sessions().unwrap().is_empty());
    let r = store
        .reserve_alert_wake(&row, true, (60_000, 600_000))
        .unwrap();
    assert!(
        !matches!(r, Reservation::Reserved(_)),
        "revoked actor reserved"
    );
}

#[test]
fn a_resume_from_a_dead_pid_row_records_the_child_and_the_closed_scope_still_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("home")).unwrap();
    let (_actor, row) = joined_ended(&store, dir.path(), "again-actor");
    // First resume from "ended".
    assert!(store
        .mark_resume_child(&row.agent_id, "s-1", "ended", 4242)
        .unwrap());
    let moved = store.transport_sessions().unwrap().remove(0);
    assert_eq!(moved.target, "pids:4242");
    // The scope is still closed, so no alert reserves it again.
    let r = store.reserve_alert_wake(&moved, true, (0, 0)).unwrap();
    assert!(!matches!(r, Reservation::Reserved(_)), "closed: {r:?}");
    // A dead pids row is recorded too, not only an ended one.
    assert!(store
        .mark_resume_child(&row.agent_id, "s-1", "pids:4242", 4343)
        .unwrap());
    assert_eq!(store.transport_sessions().unwrap()[0].target, "pids:4343");
    assert!(!store
        .mark_resume_child(&row.agent_id, "s-1", "pids:4242", 1)
        .unwrap());
}

impl Fx {
    fn pane(&self, state: &str) {
        self.store
            .stamp_transport_session("worker", "sess-2", "herdr", "p-1", "claude", "/")
            .unwrap();
        let conn = rusqlite::Connection::open(self.store.db_path().unwrap()).unwrap();
        conn.execute(
            "UPDATE transport_sessions SET state = ?1 WHERE session_id = 'sess-2'",
            [state],
        )
        .unwrap();
    }
}

#[test]
fn a_working_pane_row_is_not_replaced_by_an_old_resume_row_in_the_pass() {
    let mut fx = Fx::new("exit 0");
    fx.stamp("claude", "ended");
    fx.pane("working");
    fx.mail("one");
    let events = fx.tick();
    assert_eq!(events[0].0, "working", "{events:?}");
    assert!(fx.recorded("harness.out").is_none());
    assert!(fx.recorded("notify.out").is_none());
}

#[test]
fn an_idle_pane_row_is_picked_over_a_newer_resume_row() {
    let mut fx = Fx::new("exit 0");
    fx.pane("idle");
    fx.clock.fetch_add(1000, Ordering::SeqCst);
    fx.stamp("claude", "ended");
    fx.mail("one");
    let events = fx.tick();
    // The pane row was chosen (no Herdr transport is registered here), not the resume row.
    assert_eq!(events[0].0, "skipped", "{events:?}");
    assert!(events[0].1.contains("no such transport"), "{events:?}");
    assert!(fx.recorded("harness.out").is_none());
    assert!(fx.recorded("notify.out").is_none());
}

#[test]
fn a_gone_pane_row_does_not_block_a_resume_row() {
    let mut fx = Fx::new("exit 0");
    fx.pane("gone");
    fx.clock.fetch_add(1000, Ordering::SeqCst);
    fx.stamp("claude", "ended");
    fx.mail("one");
    let events = fx.tick();
    assert!(events.iter().any(|e| e.0 == "unconfirmed"), "{events:?}");
    assert!(fx.recorded("harness.out").is_some());
}

#[test]
fn the_opt_in_file_is_kept_on_corrupt_input_and_the_name_is_checked() {
    let fx = Fx::new("exit 0");
    let file = fx.root.join("home").join("resume-wake.json");
    std::fs::write(&file, "{not json").unwrap();
    assert!(another::wake::set_resume_enabled(&fx.store, "other", true).is_err());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "{not json");
    std::fs::remove_file(&file).unwrap();
    assert!(another::wake::set_resume_enabled(&fx.store, "", true).is_err());
    assert!(another::wake::set_resume_enabled(&fx.store, "a\nb", true).is_err());
    another::wake::set_resume_enabled(&fx.store, "worker", true).unwrap();
    another::wake::set_resume_enabled(&fx.store, "other", true).unwrap();
    let mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    assert!(another::wake::resume_enabled(&fx.store, "worker"));
}

#[test]
fn a_participating_actor_never_aborts_the_pass_and_gets_no_message_wake() {
    let mut fx = Fx::new("exec sleep 2");
    let actor = fx.store.join_actor("aaa-actor").unwrap();
    let cwd = fx.root.join("work").to_string_lossy().into_owned();
    fx.store
        .stamp_actor_transport_session(
            &actor.proof,
            "s-9",
            "resume",
            "pids:99999999",
            "claude",
            &cwd,
        )
        .unwrap();
    assert!(fx
        .store
        .end_actor_resume_session(&actor.proof, "s-9")
        .unwrap());
    fx.store.end_actor_session(&actor.proof, "end-9").unwrap();
    another::wake::set_resume_enabled(&fx.store, "aaa-actor", true).unwrap();
    let _ = fx.store.send_message(SendMessage {
        from: "sender".into(),
        to: vec!["aaa-actor".into()],
        subject: "for the actor".into(),
        body: "b".into(),
        ..Default::default()
    });
    fx.stamp("claude", "ended");
    fx.mail("for the worker");
    fx.clock.fetch_add(3_000_000, Ordering::SeqCst);
    let events = fx.tick();
    assert!(
        events.iter().any(|e| e.0 == "started"),
        "the later agent is still woken: {events:?}"
    );
    let notified = fx.recorded("notify.out").unwrap_or_default().join("\n");
    assert!(!notified.contains("for the actor"), "{notified}");
    assert!(!notified.contains("aaa-actor"), "{notified}");
}

#[test]
fn an_alert_reservation_for_a_closed_actor_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("home")).unwrap();
    let (_actor, row) = joined_ended(&store, dir.path(), "closed-actor");
    let r = store.reserve_alert_wake(&row, true, (0, 0)).unwrap();
    assert!(matches!(r, Reservation::Refused(_)), "{r:?}");
}

/// The probe the test below runs in a child process, so the test binary's own
/// environment is never changed.
#[test]
#[ignore]
fn env_probe() {
    let mut fx = Fx::new("env > \"$(dirname \"$0\")/env.out\"; exec sleep 2");
    fx.stamp("claude", "ended");
    fx.mail("hello");
    let events = fx.tick();
    assert_eq!(events[0].0, "started", "{events:?}");
    let env = std::fs::read_to_string(fx.root.join("env.out")).unwrap();
    for gone in [
        "HERDR_PANE_ID",
        "TMUX_PANE",
        "ANOTHER_AGENT",
        "CLAUDE_CODE_SESSION_ID",
    ] {
        assert!(!env.contains(&format!("{gone}=")), "{gone} leaked: {env}");
    }
    assert!(env.contains("ANOTHER_RESUME_PARENT="));
    let home = fx.root.join("home");
    assert!(
        env.lines()
            .any(|l| l == format!("ANOTHER_HOME={}", home.display())),
        "wrong home: {env}"
    );
}

fn run_probe(other_home: Option<&Path>) {
    let mut cmd = std::process::Command::new(std::env::current_exe().unwrap());
    cmd.args(["--ignored", "--exact", "env_probe"])
        .env("HERDR_PANE_ID", "pane-x")
        .env("TMUX_PANE", "%9")
        .env("ANOTHER_AGENT", "someone")
        .env("CLAUDE_CODE_SESSION_ID", "other-session");
    match other_home {
        Some(h) => cmd.env("ANOTHER_HOME", h),
        None => cmd.env_remove("ANOTHER_HOME"),
    };
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn the_resumed_child_inherits_no_identity_and_gets_the_stores_home() {
    let other = tempfile::tempdir().unwrap();
    run_probe(None);
    run_probe(Some(other.path()));
}

#[test]
fn a_cancel_during_the_watch_window_still_records_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    script(
        &root.join("harness"),
        &root.join("harness.out"),
        "exec sleep 2",
    );
    let mut rt = ResumeTransport::new("claude", "sess", root.to_str().unwrap());
    rt.program = Some(root.join("harness"));
    let cancel = std::sync::atomic::AtomicBool::new(true);
    let r = rt.wake("ended", "hi", Some(&cancel));
    assert_eq!(r.outcome, WakeOutcome::Unconfirmed, "{r:?}");
    assert!(rt.started_pid().is_some());
}

#[test]
fn an_alert_never_resumes_and_notifies_once_for_a_resume_row() {
    let fx = Fx::new("exit 0");
    fx.stamp("claude", "ended");
    let notifier = another::transport::resume::Notifier {
        program: Some(fx.root.join("notify")),
    };
    let first = another::wake::wake_alert_with(&fx.store, "worker", "queue.proposed x", &notifier);
    assert_eq!(first, Tri::Yes);
    let again = another::wake::wake_alert_with(&fx.store, "worker", "queue.proposed y", &notifier);
    assert_eq!(again, Tri::Yes);
    // One notification, and the harness never ran.
    assert!(fx
        .recorded("notify.out")
        .unwrap()
        .join(" ")
        .contains("queue.proposed x"));
    assert!(fx.recorded("harness.out").is_none());
    // An agent with no session row gets nothing.
    let none = another::wake::wake_alert_with(&fx.store, "sender", "z", &notifier);
    assert_eq!(none, Tri::No);
}
