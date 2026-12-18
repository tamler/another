//! Acceptance tests for notification-only wakes (Another never starts or resumes a harness).
//!
//! Uses a process-start sentinel (fake harness binary) to prove that mail, decision requests,
//! and alerts never invoke a harness process even when an older home has `resume-wake.json`
//! configured, while delivery continues through inbox, hook lines, desktop notifications, and
//! signed webhooks.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use another::hooks::{self, Client, HookEnv, HookEvent, HookInput};
use another::transport::resume::{Notifier, ResumeTransport};
use another::transport::{ListResult, Observation, State, Transport, WakeOutcome, WakeResult};
use another::wake::{wake_alert_with, Waker};
use another_core::alerts::{
    AlertChannel, EmitCaller, ExternalFact, NewSubscription, SubscribeCaller,
};
use another_core::crypto::hmac_sha256_hex;
use another_core::{
    Clock, InboxQuery, NewRequest, Program, ProposeItem, QueueCaller, RegisterAgent, SendMessage,
    Store, Tri,
};
use serde_json::{json, Value};

const WEBHOOK_SECRET: &str = "notify-only-test-secret-0123456789abcdef";

#[derive(Clone, Default)]
struct RecordingHerdr {
    calls: Arc<Mutex<Vec<String>>>,
}

impl RecordingHerdr {
    fn take(&self) -> Vec<String> {
        let mut calls = self.calls.lock().unwrap();
        std::mem::take(&mut *calls)
    }

    fn record(&self, call: String) {
        self.calls.lock().unwrap().push(call);
    }
}

impl Transport for RecordingHerdr {
    fn name(&self) -> &str {
        "herdr"
    }

    fn wake(
        &self,
        target: &str,
        line: &str,
        _cancel: Option<&std::sync::atomic::AtomicBool>,
    ) -> WakeResult {
        self.record(format!("wake {target} {line}"));
        WakeResult::new(WakeOutcome::Started, "unexpected test wake")
    }

    fn status(&self, target: &str, _cancel: Option<&std::sync::atomic::AtomicBool>) -> Observation {
        self.record(format!("status {target}"));
        Observation {
            state: State::Idle,
            session_id: Some("test-session".into()),
            program: Some("claude".into()),
            cwd: Some("/work/test".into()),
            detail: "test status".into(),
        }
    }

    fn list(&self, _cancel: Option<&std::sync::atomic::AtomicBool>) -> ListResult {
        self.record("list".into());
        ListResult::Sessions(Vec::new())
    }

    fn wake_argv(&self, target: &str, line: &str) -> Vec<Vec<String>> {
        vec![["herdr", "agent", "prompt", target, line]
            .into_iter()
            .map(str::to_string)
            .collect()]
    }
}

fn executable_path(dir: &Path, stem: &str) -> PathBuf {
    if cfg!(windows) {
        dir.join(format!("{stem}.cmd"))
    } else {
        dir.join(stem)
    }
}

fn write_executable(path: &Path, unix_body: &str, windows_body: &str) {
    let body = if cfg!(windows) {
        windows_body
    } else {
        unix_body
    };
    std::fs::write(path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn make_sentinel(dir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let bin_dir = dir.join("fake-bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let marker = dir.join("sentinel.started");
    let sentinel = executable_path(&bin_dir, "harness-sentinel");
    let unix = format!(
        "#!/bin/sh\nprintf '%s %s\\n' \"$0\" \"$*\" >> '{}'\nexit 0\n",
        marker.display()
    );
    let windows = format!(
        "@echo off\r\necho %~f0 %*>> \"{}\"\r\nexit /b 0\r\n",
        marker.display()
    );
    write_executable(&sentinel, &unix, &windows);
    for name in ["claude", "codex", "grok", "agy"] {
        write_executable(&executable_path(&bin_dir, name), &unix, &windows);
    }
    (bin_dir, sentinel, marker)
}

fn make_notifier(dir: &Path) -> (PathBuf, PathBuf) {
    let out = dir.join("notify.out");
    let bin = executable_path(dir, "fake-notify");
    let unix = format!(
        "#!/bin/sh\nfor a in \"$@\"; do printf '%s\\n' \"$a\"; done >> '{}'\nexit 0\n",
        out.display()
    );
    let windows = format!(
        "@echo off\r\n:loop\r\nif \"%~1\"==\"\" goto done\r\necho %~1>> \"{}\"\r\nshift\r\ngoto loop\r\n:done\r\nexit /b 0\r\n",
        out.display()
    );
    write_executable(&bin, &unix, &windows);
    (bin, out)
}

fn write_legacy_resume_opt_in(home: &Path, agents: &[&str]) {
    let path = home.join("resume-wake.json");
    let body = serde_json::to_string_pretty(&agents).unwrap();
    std::fs::write(&path, body).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
}

fn extend_path(bin_dir: &Path) -> std::ffi::OsString {
    let joined = std::env::join_paths(std::iter::once(bin_dir.to_path_buf()).chain(
        std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default()),
    ))
    .unwrap();
    joined
}

fn dead_process() -> std::process::Child {
    if cfg!(windows) {
        Command::new("cmd")
            .args(["/C", "exit", "0"])
            .spawn()
            .unwrap()
    } else {
        Command::new("true").spawn().unwrap()
    }
}

struct ReceivedWebhook {
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

fn start_loopback_receiver() -> (
    String,
    mpsc::Receiver<ReceivedWebhook>,
    std::thread::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    let handle = std::thread::spawn(move || {
        listener.set_nonblocking(false).unwrap();
        // Accept up to 2 webhook deliveries, then exit cleanly.
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept() else {
                break;
            };
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            if reader.read_line(&mut request_line).is_err() {
                break;
            }
            let mut headers = Vec::new();
            let mut content_len: usize = 0;
            loop {
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    break;
                }
                let trimmed = line.trim_end_matches(['\r', '\n']);
                if trimmed.is_empty() {
                    break;
                }
                if let Some((k, v)) = trimmed.split_once(':') {
                    let k = k.trim().to_string();
                    let v = v.trim().to_string();
                    if k.eq_ignore_ascii_case("content-length") {
                        content_len = v.parse().unwrap_or(0);
                    }
                    headers.push((k, v));
                }
            }
            let mut body = vec![0u8; content_len];
            let _ = reader.read_exact(&mut body);
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
            let _ = stream.flush();
            let _ = tx.send(ReceivedWebhook { headers, body });
        }
    });
    (format!("http://{addr}/hook"), rx, handle)
}

#[test]
fn prior_resume_opt_in_never_starts_harness_for_mail_decision_or_alert() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let home = root.join("home");
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();

    let (_bin_dir, sentinel, marker) = make_sentinel(&root);
    let (notify_bin, notify_out) = make_notifier(&root);

    let (clock, handle) = Clock::manual(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as i64,
    );
    let store = Store::open_with_clock(&home, clock)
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

    // Prior resume opt-in from an older build.
    write_legacy_resume_opt_in(&home, &["worker"]);

    let herdr = RecordingHerdr::default();
    let mut waker = Waker::with_transports(vec![Box::new(herdr.clone())]);
    waker.settle = Duration::ZERO;
    waker.resume_program = Some(sentinel.clone());
    waker.resume_window = Some(Duration::from_millis(200));
    waker.notifier.program = Some(notify_bin.clone());

    // 1. Absent session: send new mail and a decision request.
    store
        .send_message(SendMessage {
            from: "sender".into(),
            to: vec!["worker".into()],
            subject: "new mail absent".into(),
            body: "mail body".into(),
            ..Default::default()
        })
        .unwrap();
    store
        .send_message(SendMessage {
            from: "sender".into(),
            to: vec!["worker".into()],
            subject: "decision request absent".into(),
            body: "please decide".into(),
            request: Some(NewRequest {
                due_in_seconds: None,
            }),
            ..Default::default()
        })
        .unwrap();
    handle.fetch_add(5_000, Ordering::SeqCst);
    let _ = waker.tick(&store).unwrap();
    assert!(
        !marker.exists(),
        "harness sentinel must never start for an absent session"
    );

    // 2. Idle / ended resume session with prior opt-in: mail + decision request + alert.
    store
        .stamp_transport_session(
            "worker",
            "sess-ended",
            "resume",
            "ended",
            "claude",
            work.to_str().unwrap(),
        )
        .unwrap();
    handle.fetch_add(3 * 60_000, Ordering::SeqCst);
    let events = waker.tick(&store).unwrap();
    assert_eq!(events.len(), 1, "{events:?}");
    assert_eq!(events[0].action, "notified", "{events:?}");
    assert!(
        !marker.exists(),
        "harness sentinel must never start for an ended session with prior opt-in"
    );
    let notified = std::fs::read_to_string(&notify_out).unwrap();
    assert!(
        notified.contains("Another: mail for worker"),
        "expected desktop notification fallback: {notified}"
    );

    // 3. Dead pids resume session with prior opt-in.
    let mut exited = dead_process();
    exited.wait().unwrap();
    store
        .stamp_transport_session(
            "worker",
            "sess-ended",
            "resume",
            &format!("pids:{}", exited.id()),
            "codex",
            work.to_str().unwrap(),
        )
        .unwrap();
    store
        .send_message(SendMessage {
            from: "sender".into(),
            to: vec!["worker".into()],
            subject: "decision after dead pid".into(),
            body: "decide again".into(),
            request: Some(NewRequest {
                due_in_seconds: None,
            }),
            ..Default::default()
        })
        .unwrap();
    handle.fetch_add(6 * 60_000, Ordering::SeqCst);
    let events = waker.tick(&store).unwrap();
    assert_eq!(events[0].action, "notified", "{events:?}");
    assert!(
        !marker.exists(),
        "harness sentinel must never start for a dead-pid session"
    );

    // 4. Alert delivery on the resume row notifies and never starts the harness.
    let notifier = Notifier {
        program: Some(notify_bin),
    };
    let alert_result = wake_alert_with(&store, "worker", "queue.proposed Q1", &notifier);
    assert_eq!(alert_result, Tri::Yes);
    assert!(
        !marker.exists(),
        "harness sentinel must never start for an alert"
    );

    // 5. Even calling ResumeTransport::wake directly never invokes the harness sentinel.
    let mut rt = ResumeTransport::new("claude", "sess-ended", work.to_str().unwrap());
    rt.program = Some(sentinel);
    let direct = rt.wake("ended", "Another: direct check", None);
    assert_eq!(direct.outcome, WakeOutcome::Undelivered);
    assert!(
        !marker.exists(),
        "direct ResumeTransport::wake must never invoke a harness"
    );

    // 6. All messages and decision requests stay unread in the inbox (never lost).
    let inbox = store
        .inbox(
            "worker",
            InboxQuery {
                unread_only: true,
                urgent_only: false,
                limit: 10,
            },
        )
        .unwrap();
    assert_eq!(inbox.unread, 3, "no message lost: {inbox:?}");
    assert_eq!(
        inbox.requests.len(),
        2,
        "no decision request lost: {inbox:?}"
    );
    assert!(
        herdr.take().is_empty(),
        "notification-only flow must not call Herdr"
    );
}

#[test]
fn messages_decisions_and_alerts_deliver_via_inbox_hook_and_signed_webhook() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let home = root.join("home");
    let user_home = root.join("user");
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    std::fs::create_dir_all(&user_home).unwrap();

    let (bin_dir, sentinel, marker) = make_sentinel(&root);
    let (notify_bin, _notify_out) = make_notifier(&root);
    let secret_file = root.join("webhook.secret");
    std::fs::write(&secret_file, WEBHOOK_SECRET).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&secret_file, std::fs::Permissions::from_mode(0o600)).unwrap();
    }

    let store = Store::open(&home).unwrap();
    let env = HookEnv {
        home: user_home,
        another_home: home.clone(),
        exe: std::env::current_exe().unwrap(),
    };
    let hook = |event: HookEvent, payload: Value| -> String {
        hooks::run(
            &store,
            &env,
            event,
            Client::Claude,
            HookInput::parse(&payload.to_string()),
        )
        .unwrap()
    };

    // Start a native Claude session (outside Herdr), then end it so it is absent/idle.
    let _ = hook(
        HookEvent::SessionStart,
        json!({"session_id": "s-1", "cwd": work}),
    );
    let actor = store.contract_actors().unwrap().remove(0);

    // Configure prior resume opt-in for this actor.
    write_legacy_resume_opt_in(&home, &[&actor.name]);

    let path_env = extend_path(&bin_dir);
    // Initialize the alert dispatcher cursor before emitting the events under test.
    let init_flush = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&home)
        .args(["subscribe", "flush", "--json"])
        .env("PATH", &path_env)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        init_flush.status.success(),
        "initial flush failed: {}",
        String::from_utf8_lossy(&init_flush.stderr)
    );

    // Subscribe to queue.proposed (decision) and lane.done (alert) across inbox, hook, wake,
    // and signed loopback webhook.
    let (url, rx, server) = start_loopback_receiver();
    store
        .subscribe(
            &home,
            &SubscribeCaller::Owner,
            NewSubscription {
                label: "notify-only-sub".into(),
                subscriber: Some(actor.name.clone()),
                events: vec!["queue.proposed".into(), "lane.done".into()],
                scopes: vec!["all".into()],
                channels: vec![
                    AlertChannel::Inbox,
                    AlertChannel::Hook,
                    AlertChannel::Wake,
                    AlertChannel::Webhook {
                        url,
                        secret_file: secret_file.clone(),
                    },
                ],
            },
        )
        .unwrap();

    // Prompt once so the native hook binds the outside-pane `resume` wake row, then end.
    let _ = hook(
        HookEvent::Prompt,
        json!({"session_id": "s-1", "cwd": work, "prompt": "ready"}),
    );
    let _ = hook(
        HookEvent::SessionEnd,
        json!({"session_id": "s-1", "cwd": work, "event_id": "end-1"}),
    );

    // Register a sender and deliver new mail, a decision request, a queue proposal, and an alert.
    let repair = store.clone().unguarded_repair();
    repair
        .register_agent(RegisterAgent {
            name: "coordinator".into(),
            program: Program::Codex,
            project: None,
            model: None,
            description: None,
        })
        .unwrap();
    repair
        .send_message(SendMessage {
            from: "coordinator".into(),
            to: vec![actor.name.clone()],
            subject: "status update".into(),
            body: "plain mail body".into(),
            ..Default::default()
        })
        .unwrap();
    repair
        .send_message(SendMessage {
            from: "coordinator".into(),
            to: vec![actor.name.clone()],
            subject: "approve migration".into(),
            body: "needs decision".into(),
            request: Some(NewRequest {
                due_in_seconds: None,
            }),
            ..Default::default()
        })
        .unwrap();
    repair
        .queue_propose(
            &QueueCaller::agent("coordinator"),
            ProposeItem {
                title: "Decision item".into(),
                scope: Some("M12".into()),
                done_when: Some("Reviewed".into()),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .emit_external(
            &home,
            &EmitCaller::Owner,
            "lane.done",
            ExternalFact {
                lane: Some("lane-d".into()),
                status: Some("completed".into()),
                ..Default::default()
            },
        )
        .unwrap();

    // Run waker tick and alert flush with sentinel binaries first on PATH.
    let herdr = RecordingHerdr::default();
    let mut waker = Waker::with_transports(vec![Box::new(herdr.clone())]);
    waker.settle = Duration::ZERO;
    waker.resume_program = Some(sentinel);
    waker.notifier.program = Some(notify_bin);
    let _ = waker.tick(&store).unwrap();

    let flush = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&home)
        .args(["subscribe", "flush", "--json"])
        .env("PATH", &path_env)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        flush.status.success(),
        "flush failed: {}",
        String::from_utf8_lossy(&flush.stderr)
    );
    assert!(
        !marker.exists(),
        "harness sentinel must never start during wake or alert flush"
    );
    assert!(
        herdr.take().is_empty(),
        "notification-only flow must not call Herdr"
    );

    // 1. Verify signed webhooks arrived on loopback with valid HMAC-SHA256.
    let mut webhook_events = Vec::new();
    for _ in 0..2 {
        let ReceivedWebhook { headers, body } = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("expected signed webhook delivery");
        let sig = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("x-hub-signature-256"))
            .map(|(_, v)| v.as_str())
            .expect("X-Hub-Signature-256 header");
        let want = format!(
            "sha256={}",
            hmac_sha256_hex(WEBHOOK_SECRET.as_bytes(), &body)
        );
        assert_eq!(sig, want, "HMAC signature mismatch");
        let parsed: Value = serde_json::from_slice(&body).unwrap();
        webhook_events.push(parsed["event"].as_str().unwrap().to_string());
    }
    server.join().unwrap();
    webhook_events.sort();
    assert_eq!(webhook_events, vec!["lane.done", "queue.proposed"]);

    // 2. Verify mail, decision request, and alert inbox messages are stored in inbox.
    let inbox = store
        .inbox(
            &actor.name,
            InboxQuery {
                unread_only: true,
                urgent_only: false,
                limit: 10,
            },
        )
        .unwrap();
    let subjects: Vec<&str> = inbox
        .messages
        .iter()
        .map(|m| m.message.subject.as_str())
        .collect();
    assert!(subjects.contains(&"status update"), "{subjects:?}");
    assert!(subjects.contains(&"approve migration"), "{subjects:?}");
    assert!(
        subjects.iter().any(|s| s.starts_with("Another alert")),
        "expected inbox alert: {subjects:?}"
    );
    assert_eq!(inbox.requests.len(), 1, "expected open decision request");

    // 3. Reopen the actor (next natural contact) and verify hook line delivers mail and alerts.
    let new_session = hook(
        HookEvent::SessionStart,
        json!({"session_id": "s-2", "cwd": work}),
    );
    // Start a fresh session and check the hook delivery for a new message + hook alert on s-2.
    let actor2 = store
        .contract_actors()
        .unwrap()
        .into_iter()
        .find(|a| a.name != actor.name)
        .unwrap();
    store
        .subscribe(
            &home,
            &SubscribeCaller::Owner,
            NewSubscription {
                label: "hook-check".into(),
                subscriber: Some(actor2.name.clone()),
                events: vec!["lane.done".into()],
                scopes: vec!["all".into()],
                channels: vec![AlertChannel::Hook],
            },
        )
        .unwrap();
    repair
        .send_message(SendMessage {
            from: "coordinator".into(),
            to: vec![actor2.name.clone()],
            subject: "next turn delivery".into(),
            body: "delivered on natural hook".into(),
            ..Default::default()
        })
        .unwrap();
    store
        .emit_external(
            &home,
            &EmitCaller::Owner,
            "lane.done",
            ExternalFact {
                lane: Some("lane-hook".into()),
                status: Some("completed".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let flush2 = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&home)
        .args(["subscribe", "flush", "--json"])
        .env("PATH", &path_env)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(flush2.status.success());

    let prompt_out = hook(
        HookEvent::Prompt,
        json!({"session_id": "s-2", "cwd": work, "prompt": "check inbox"}),
    );
    assert!(
        prompt_out.contains("next turn delivery"),
        "expected mail hook line on natural turn: {prompt_out} (start was {new_session})"
    );
    assert!(
        prompt_out.contains("lane.done") && prompt_out.contains("lane-hook"),
        "expected alert hook line on natural turn: {prompt_out}"
    );
    assert!(
        !marker.exists(),
        "harness sentinel must never start at any point"
    );
    let original = store
        .inbox(
            &actor.name,
            InboxQuery {
                unread_only: true,
                urgent_only: false,
                limit: 10,
            },
        )
        .unwrap();
    assert_eq!(
        original.requests.len(),
        1,
        "original request stayed with its actor"
    );
    assert!(
        original
            .messages
            .iter()
            .any(|m| m.message.subject == "approve migration"),
        "original actor kept the pending request: {original:?}"
    );
}

#[test]
fn upgrade_from_home_with_resume_opt_in_does_not_start_or_error_and_doctor_warns() {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let home = root.join("home");
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    let (_bin_dir, sentinel, marker) = make_sentinel(&root);
    let (notify_bin, _notify_out) = make_notifier(&root);

    let store = Store::open(&home).unwrap().unguarded_repair();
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
    store
        .stamp_transport_session(
            "worker",
            "sess-upgrade",
            "resume",
            "ended",
            "claude",
            work.to_str().unwrap(),
        )
        .unwrap();
    write_legacy_resume_opt_in(&home, &["worker", "reviewer"]);

    // resume_enabled always reports false even with resume-wake.json present.
    assert!(!another::wake::resume_enabled(&store, "worker"));

    // Enabling headless resume is refused cleanly.
    assert!(another::wake::set_resume_enabled(&store, "worker", true).is_err());
    let enable_cli = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&home)
        .args(["wake", "resume", "--agent", "worker"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!enable_cli.status.success());
    let err = String::from_utf8_lossy(&enable_cli.stderr);
    assert!(
        err.contains("disabled") && err.contains("notification-only"),
        "expected clear disabled message: {err}"
    );

    // Normal CLI commands succeed without error on the upgraded home.
    for args in [
        vec!["status"],
        vec!["transport", "status"],
        vec!["--json", "doctor"],
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_another"))
            .arg("--home")
            .arg(&home)
            .args(&args)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "command {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // `another doctor --json` succeeds (ok: true) and warns about the inert resume-wake.json.
    let doc_out = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&home)
        .args(["--json", "doctor"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(doc_out.status.success());
    let report: Value = serde_json::from_slice(&doc_out.stdout).unwrap();
    assert_eq!(report["ok"], true, "{report}");
    let resume_row = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "resume wake")
        .expect("expected resume wake row in doctor output");
    assert_eq!(resume_row["status"], "warn", "{resume_row}");
    let detail = resume_row["detail"].as_str().unwrap();
    assert!(
        detail.contains("resume-wake.json")
            && detail.contains("inert")
            && detail.contains("worker"),
        "{detail}"
    );

    // Running waker tick on an upgraded home with mail never errors and never starts harness.
    store
        .send_message(SendMessage {
            from: "sender".into(),
            to: vec!["worker".into()],
            subject: "post-upgrade mail".into(),
            body: "hello".into(),
            ..Default::default()
        })
        .unwrap();
    let herdr = RecordingHerdr::default();
    let mut waker = Waker::with_transports(vec![Box::new(herdr.clone())]);
    waker.settle = Duration::ZERO;
    waker.resume_program = Some(sentinel);
    waker.notifier.program = Some(notify_bin);
    let events = waker.tick(&store).unwrap();
    assert_eq!(events[0].action, "notified", "{events:?}");
    assert!(!marker.exists(), "upgrade must never start a harness");

    // Clearing the inert entries removes resume-wake.json and clears the doctor warning.
    another::wake::set_resume_enabled(&store, "worker", false).unwrap();
    another::wake::set_resume_enabled(&store, "reviewer", false).unwrap();
    assert!(!home.join("resume-wake.json").exists());
    let doc_clean = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&home)
        .args(["--json", "doctor"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(doc_clean.status.success());
    let clean_report: Value = serde_json::from_slice(&doc_clean.stdout).unwrap();
    assert!(
        !clean_report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "resume wake"),
        "expected no resume wake row once resume-wake.json is removed: {clean_report}"
    );

    // Corrupt resume-wake.json on an upgraded home also does not error or start processes.
    std::fs::write(home.join("resume-wake.json"), "{corrupt").unwrap();
    let doc_corrupt = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&home)
        .args(["--json", "doctor"])
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(doc_corrupt.status.success());
    assert!(
        herdr.take().is_empty(),
        "notification-only flow must not call Herdr"
    );
    let corrupt_report: Value = serde_json::from_slice(&doc_corrupt.stdout).unwrap();
    assert_eq!(corrupt_report["ok"], true, "{corrupt_report}");
    assert!(
        corrupt_report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|c| c["name"] == "resume wake" && c["status"] == "warn"),
        "{corrupt_report}"
    );
    assert!(!marker.exists());
}
