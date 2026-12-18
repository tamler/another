//! `another subscribe` and `another event` end to end: a loopback listener receives a
//! signed webhook and checks the signature; redirects are refused; owner-only commands
//! need a terminal; doctor and needs show alerting's health. Secrets are throwaways.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::mpsc;
use std::time::Duration;

use another_core::alerts::{AlertStore, ALERTS_DB, ALERTS_DIR};
use another_core::crypto::hmac_sha256_hex;
use serde_json::{json, Value};

const SECRET: &str = "cli-test-secret-0123456789abcdef";

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[cfg(unix)]
#[test]
fn alert_wake_keeps_idle_herdr_sessions_notification_only() {
    use another_core::alerts::{
        AlertChannel, EmitCaller, ExternalFact, NewSubscription, SubscribeCaller,
    };
    use std::os::unix::fs::PermissionsExt;

    let fx = Fx::new();
    let store = another_core::Store::open(&fx.home).unwrap();
    let actor = store.join_actor("wake-test").unwrap();
    let shim = fx.shop.join("test-herdr");
    let captures = fx.shop.join("wakes");
    std::fs::write(&shim, r#"#!/bin/sh
case "$2" in
    get)
        printf '%s\n' "$3" >> "$TEST_ALERT_WAKES"
        printf '%s\n' '{"result":{"agent":{"agent":"claude","agent_status":"idle","agent_session":{"kind":"id","value":"alert-test-session"}}}}'
        ;;
    prompt)
        printf '%s\n' "prompt $3 $4" >> "$TEST_ALERT_WAKES"
        printf '%s\n' '{"result":{"type":"agent_prompted","agent":{"agent_status":"working"}}}'
        ;;
    *) exit 1 ;;
esac
"#).unwrap();
    std::fs::set_permissions(&shim, std::fs::Permissions::from_mode(0o700)).unwrap();
    fx.ok(&["subscribe", "flush"]);
    store
        .stamp_actor_transport_session(
            &actor.proof,
            "alert-test-session",
            "herdr",
            "test:p1",
            "claude",
            &fx.shop.to_string_lossy(),
        )
        .unwrap();
    store
        .subscribe(
            &fx.home,
            &SubscribeCaller::Owner,
            NewSubscription {
                label: "wake".into(),
                subscriber: Some(actor.actor.name),
                events: vec!["lane.done".into()],
                scopes: vec!["all".into()],
                channels: vec![AlertChannel::Wake],
            },
        )
        .unwrap();
    store
        .emit_external(
            &fx.home,
            &EmitCaller::Owner,
            "lane.done",
            ExternalFact {
                lane: Some("wake-lane".into()),
                status: Some("completed".into()),
                receipt_path: Some("/fixture/DONE.md".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let flush = || {
        let output = Command::new(env!("CARGO_BIN_EXE_another"))
            .arg("--home")
            .arg(&fx.home)
            .args(["subscribe", "flush", "--json"])
            .env("HERDR_BIN_PATH", &shim)
            .env("TEST_ALERT_WAKES", &captures)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output.stderr));
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    let first = flush();
    assert_eq!(first["delivered"], 1, "{first}");
    assert_eq!(first["retried"], 0, "{first}");
    let seen = std::fs::read_to_string(captures).unwrap_or_default();
    assert!(
        seen.lines().all(|line| !line.starts_with("prompt ")),
        "{seen}"
    );
}

/// One request a listener received.
struct Received {
    request_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Received {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// A loopback HTTP listener that answers each request with `status` (and a Location
/// header for a 3xx) and hands what it received to the test.
fn listener(status: u16) -> (String, mpsc::Receiver<Received>) {
    listener_with_responses(std::iter::repeat(status))
}

fn listener_with_responses(
    statuses: impl Iterator<Item = u16> + Send + 'static,
) -> (String, mpsc::Receiver<Received>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = server.local_addr().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for (status, stream) in statuses.zip(server.incoming()) {
            let Ok(mut stream) = stream else { return };
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request_line = String::new();
            reader.read_line(&mut request_line).unwrap();
            let mut headers = Vec::new();
            let mut length = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let line = line.trim_end();
                if line.is_empty() {
                    break;
                }
                if let Some((k, v)) = line.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        length = v.trim().parse().unwrap();
                    }
                    headers.push((k.trim().to_string(), v.trim().to_string()));
                }
            }
            let mut body = vec![0u8; length];
            reader.read_exact(&mut body).unwrap();
            let location = if (300..400).contains(&status) {
                format!("Location: http://{addr}/elsewhere\r\n")
            } else {
                String::new()
            };
            let _ = write!(
                stream,
                "HTTP/1.1 {status} X\r\n{location}Content-Length: 0\r\nConnection: close\r\n\r\n"
            );
            let _ = tx.send(Received {
                request_line: request_line.trim_end().to_string(),
                headers,
                body,
            });
        }
    });
    (format!("http://{addr}/hook"), rx)
}

struct Fx {
    _dir: tempfile::TempDir,
    home: PathBuf,
    shop: PathBuf,
    secret: PathBuf,
}

impl Fx {
    fn new() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let shop = dir.path().join("shop");
        std::fs::create_dir_all(&shop).unwrap();
        let secret = dir.path().join("hook.secret");
        write_secret(&secret, 0o600);
        let fx = Fx {
            _dir: dir,
            home,
            shop,
            secret,
        };
        fx.ok(&["init"]);
        for name in ["lead", "worker"] {
            fx.repair(&[
                "agent",
                "register",
                name,
                "--program",
                "claude",
                "--project",
                ".",
            ]);
        }
        fx
    }

    fn cmd(&self, repair: bool, args: &[&str]) -> Output {
        let mut c = Command::new(env!("CARGO_BIN_EXE_another"));
        if repair {
            c.arg("--unguarded-repair");
        }
        c.args(args)
            .current_dir(&self.shop)
            .env("ANOTHER_HOME", &self.home)
            .env_remove("ANOTHER_AGENT")
            .env_remove("ANOTHER_EMIT_KEY")
            .env_remove("ANOTHER_LOG")
            .stdin(Stdio::null())
            .output()
            .expect("run another")
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.cmd(false, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    fn repair(&self, args: &[&str]) -> String {
        let out = self.cmd(true, args);
        assert!(out.status.success(), "{args:?}: {}", text(&out.stderr));
        text(&out.stdout)
    }

    fn fail(&self, repair: bool, args: &[&str]) -> String {
        let out = self.cmd(repair, args);
        assert!(
            !out.status.success(),
            "{args:?} succeeded: {}",
            text(&out.stdout)
        );
        text(&out.stderr)
    }

    /// A subscription the owner wrote into the config file by hand.
    fn configure(&self, url: &str, events: &[&str]) {
        let dir = self.home.join(ALERTS_DIR);
        std::fs::create_dir_all(&dir).unwrap();
        let file = json!({"subscriptions": [{
            "id": "sub_cfg1",
            "label": "fleshapron",
            "subscriber": "fleshapron",
            "events": events,
            "scopes": ["all"],
            "channels": [{"kind": "webhook", "url": url, "secret_file": self.secret}],
        }]});
        std::fs::write(
            dir.join("subscriptions.json"),
            serde_json::to_string_pretty(&file).unwrap(),
        )
        .unwrap();
    }

    fn propose(&self) {
        self.repair(&[
            "queue",
            "propose",
            "--agent",
            "lead",
            "--title",
            "Fix it",
            "--scope",
            "M7",
            "--done-when",
            "tests pass",
        ]);
    }
}

fn write_secret(path: &Path, mode: u32) {
    std::fs::write(path, format!("{SECRET}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = mode;
}

#[test]
fn status_filters_survive_reload_and_retry_only_matching_facts() {
    use another_core::alerts::{EmitCaller, ExternalFact};
    let fx = Fx::new();
    let (url, received) = listener_with_responses([503, 200].into_iter());
    let add = [
        "subscribe",
        "add",
        "--agent",
        "lead",
        "--label",
        "quiet",
        "--event",
        "lane.done,queue.done,agent.stale,agent.hung,agent.blocked",
        "--webhook",
        &url,
        "--secret-file",
        fx.secret.to_str().unwrap(),
        "--status",
    ];
    for bad in [
        "missing",
        "queue.done=",
        "queue.done=raised",
        "agent.stale=typo",
        "lane.done=Bad",
        "review.verdict=approve",
        "agent.done=ended",
    ] {
        fx.fail(true, &[&add[..], &[bad]].concat());
    }
    fx.repair(
        &[
            &add[..],
            &[
                "lane.done=completed",
                "--status",
                "lane.done=success",
                "--status",
                "queue.done=completed",
                "--status",
                "agent.stale=raised",
                "--status",
                "agent.hung=raised",
            ],
        ]
        .concat(),
    );
    let list: Value = serde_json::from_str(&fx.ok(&["subscribe", "list", "--json"])).unwrap();
    let filters = &list[0]["subscription"]["statuses"];
    assert_eq!(
        filters["lane.done"],
        serde_json::json!(["completed", "success"])
    );
    assert_eq!(filters["queue.done"], serde_json::json!(["completed"]));
    assert_eq!(filters["agent.stale"], serde_json::json!(["raised"]));
    for shown in [
        fx.ok(&["subscribe", "show", "quiet"]),
        fx.ok(&["subscribe", "list"]),
    ] {
        assert!(
            shown.contains("lane.done statuses completed,success"),
            "{shown}"
        );
        assert!(shown.contains("queue.done statuses completed"), "{shown}");
        assert!(shown.contains("agent.stale statuses raised"), "{shown}");
    }
    let flush =
        || -> Value { serde_json::from_str(&fx.ok(&["subscribe", "flush", "--json"])).unwrap() };
    flush();
    let store = another_core::Store::open(&fx.home).unwrap();
    let emit = |lane: &str, status: Option<&str>| {
        store
            .emit_external(
                &fx.home,
                &EmitCaller::Owner,
                "lane.done",
                ExternalFact {
                    lane: Some(lane.into()),
                    status: status.map(String::from),
                    receipt_path: Some("/fixture/DONE.md".into()),
                    ..Default::default()
                },
            )
            .unwrap();
    };
    fx.repair(&["subscribe", "pause", "quiet", "--agent", "lead"]);
    emit("lead@shop", Some("completed"));
    assert_eq!(flush()["queued"], 0);
    fx.repair(&["subscribe", "resume", "quiet", "--agent", "lead"]);
    let saved = another_core::alerts::find_subscription(&fx.home, "quiet").unwrap();
    for (event, status, expected) in [
        ("queue.admitted", None, false),
        ("queue.claimed", None, false),
        ("queue.done", Some("completed"), true),
        ("queue.done", Some("rejected"), false),
        ("agent.stale", Some("raised"), true),
        ("agent.stale", Some("cleared"), false),
        ("agent.stale", Some("ended"), false),
        ("agent.hung", Some("raised"), true),
        ("agent.hung", Some("cleared"), false),
        ("agent.blocked", Some("blocked"), true),
        ("lane.done", Some("success"), true),
    ] {
        let alert = another_core::alerts::AlertEvent {
            event: event.into(),
            status: status.map(String::from),
            agent: Some("lead@shop".into()),
            ts_ms: i64::MAX,
            ..Default::default()
        };
        assert_eq!(saved.wants(&alert), expected, "{event} {status:?}");
    }
    emit("lead@shop", None);
    emit("lead@shop", Some("rejected"));
    emit("worker@shop", Some("completed"));
    emit("lead@shop", Some("completed"));
    let first = flush();
    assert_eq!(first["queued"], 1, "{first}");
    assert_eq!(first["retried"], 1, "{first}");
    let mut seen = std::collections::HashSet::new();
    for attempt in 0..2 {
        if attempt == 1 {
            std::thread::sleep(Duration::from_secs(5));
            assert_eq!(flush()["delivered"], 1);
        }
        let got = received.recv_timeout(Duration::from_secs(5)).unwrap();
        let signature = format!("sha256={}", hmac_sha256_hex(SECRET.as_bytes(), &got.body));
        assert_eq!(got.header("x-hub-signature-256"), Some(signature.as_str()));
        let body: Value = serde_json::from_slice(&got.body).unwrap();
        assert_eq!(body["status"], "completed");
        assert_eq!(body["lane"], "lead@shop");
        assert_eq!(
            seen.insert(body["event_id"].as_str().unwrap().to_owned()),
            attempt == 0
        );
    }
    assert_eq!(flush()["delivered"], 0);
    assert_eq!(
        AlertStore::open(&fx.home)
            .unwrap()
            .outbox(10)
            .unwrap()
            .len(),
        1
    );
}

#[test]
fn a_loopback_subscriber_receives_a_signed_alert_it_can_verify() {
    let fx = Fx::new();
    let (url, received) = listener(200);
    fx.configure(&url, &["queue.proposed"]);
    fx.ok(&["subscribe", "flush"]); // the cursor starts at the end of the log
    fx.propose();
    let out = fx.ok(&["--json", "subscribe", "flush"]);
    let report: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(report["delivered"], 1, "{report}");
    let got = received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(got.request_line, "POST /hook HTTP/1.1");
    assert_eq!(got.header("content-type"), Some("application/json"));
    // The subscriber's own check: HMAC-SHA256 of the exact body bytes under the secret.
    let expected = format!("sha256={}", hmac_sha256_hex(SECRET.as_bytes(), &got.body));
    assert_eq!(got.header("x-hub-signature-256"), Some(expected.as_str()));
    let body: Value = serde_json::from_slice(&got.body).unwrap();
    assert_eq!(body["event"], "queue.proposed");
    assert_eq!(body["subscription"], "sub_cfg1");
    assert_eq!(body["scope"], "M7");
    assert_eq!(got.header("x-another-event"), Some("queue.proposed"));

    // The log shows the outcome and status, never the URL, body or secret.
    let log = fx.ok(&["subscribe", "log"]);
    assert!(
        log.contains("delivered") && log.contains("HTTP 200"),
        "{log}"
    );
    assert!(!log.contains("127.0.0.1") && !log.contains(SECRET) && !log.contains("Fix it"));

    // A second flush delivers nothing again.
    let out = fx.ok(&["--json", "subscribe", "flush"]);
    assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["delivered"], 0);
    assert!(received.recv_timeout(Duration::from_millis(200)).is_err());
}

#[test]
fn subscribe_test_sends_one_signed_test_alert() {
    let fx = Fx::new();
    let (url, received) = listener(204);
    fx.configure(&url, &["queue.done"]);
    let out = fx.ok(&["subscribe", "test", "fleshapron"]);
    assert!(
        out.contains("delivered") && out.contains("HTTP 204"),
        "{out}"
    );
    let got = received.recv_timeout(Duration::from_secs(5)).unwrap();
    let body: Value = serde_json::from_slice(&got.body).unwrap();
    assert_eq!(body["event"], "alert.test");
    assert_eq!(
        got.header("x-hub-signature-256").unwrap(),
        format!("sha256={}", hmac_sha256_hex(SECRET.as_bytes(), &got.body))
    );
}

#[test]
fn a_redirect_is_not_followed() {
    let fx = Fx::new();
    let (url, received) = listener(302);
    fx.configure(&url, &["queue.done"]);
    let out = fx.cmd(false, &["subscribe", "test", "fleshapron"]);
    assert!(!out.status.success());
    assert!(
        text(&out.stdout).contains("redirect"),
        "{}",
        text(&out.stdout)
    );
    // Exactly one request: the Location was not visited.
    let got = received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert_eq!(got.request_line, "POST /hook HTTP/1.1");
    assert!(received.recv_timeout(Duration::from_millis(300)).is_err());
}

#[test]
fn changing_subscriptions_needs_the_owner_at_a_terminal_or_an_agent_in_repair() {
    let fx = Fx::new();
    let secret = fx.secret.to_string_lossy().into_owned();
    let add = |extra: &[&str]| {
        let mut args = vec![
            "subscribe",
            "add",
            "--label",
            "mine",
            "--event",
            "agent.done",
            "--webhook",
            "https://hooks.example.test/x",
            "--secret-file",
            &secret,
        ];
        args.extend_from_slice(extra);
        args.iter().map(|s| s.to_string()).collect::<Vec<_>>()
    };
    // No terminal: the owner flag is refused.
    let err = fx.fail(false, &refs(&add(&["--owner", "--scope", "all"])));
    assert!(err.contains("terminal"), "{err}");
    // A name is not authority outside repair.
    let err = fx.fail(false, &refs(&add(&["--agent", "lead"])));
    assert!(err.contains("NO_ACTOR") && err.contains("--owner"), "{err}");
    // In repair, an agent may subscribe only to what it may read.
    let err = fx.fail(
        true,
        &refs(&add(&["--agent", "lead", "--scope", "agent:worker"])),
    );
    assert!(err.contains("may not subscribe"), "{err}");
    let out = fx.repair(&refs(&add(&["--agent", "lead"])));
    assert!(out.contains("subscribed mine"), "{out}");
    let list = fx.ok(&["--json", "subscribe", "list"]);
    let list: Value = serde_json::from_str(&list).unwrap();
    assert_eq!(list[0]["subscription"]["scopes"][0], "agent:lead@shop");
    // The secret path is listed, never the secret.
    assert!(!list.to_string().contains(SECRET));
    let err = fx.fail(false, &["subscribe", "remove", "mine", "--owner"]);
    assert!(err.contains("terminal"), "{err}");
    fx.repair(&["subscribe", "remove", "mine", "--agent", "lead"]);
}

#[test]
fn emitting_needs_a_key_and_cannot_write_internal_types() {
    let fx = Fx::new();
    let err = fx.fail(false, &["event", "emit", "lane.done", "--lane", "lane-a"]);
    assert!(err.contains("ANOTHER_EMIT_KEY"), "{err}");
    let err = fx.fail(false, &["event", "emitter", "add", "ci"]);
    assert!(err.contains("--owner"), "{err}");
    let key = AlertStore::open(&fx.home)
        .unwrap()
        .add_emitter("ci", 0)
        .unwrap()
        .key;
    let emit = |ty: &str| {
        Command::new(env!("CARGO_BIN_EXE_another"))
            .args([
                "--json", "event", "emit", ty, "--lane", "lane-a", "--pr", "#5",
            ])
            .env("ANOTHER_HOME", &fx.home)
            .env("ANOTHER_EMIT_KEY", &key)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    let refused = emit("queue.done");
    assert!(!refused.status.success());
    let ok = emit("lane.done");
    assert!(ok.status.success(), "{}", text(&ok.stderr));
    let events = fx.ok(&["--json", "events", "--limit", "5"]);
    assert!(
        events.contains("external.lane.done") && events.contains("emitter:ci"),
        "{events}"
    );
    assert!(!events.contains(&key));
    let list = fx.ok(&["event", "emitter", "list"]);
    assert!(list.contains("ci") && !list.contains(&key), "{list}");
}

#[test]
fn quiet_routing_examples_send_decisions_and_failures_to_fleshapron_and_done_to_the_owner_bot() {
    use another_core::alerts::{
        AlertChannel, EmitCaller, ExternalFact, NewSubscription, SubscribeCaller,
    };
    use another_core::InboxQuery;

    let fx = Fx::new();
    let store = another_core::Store::open(&fx.home).unwrap();
    let fleshapron = store.join_actor("fleshapron").unwrap();
    let alpha = store.join_actor("alpha-bot").unwrap();
    let beta = store.join_actor("beta-bot").unwrap();
    let subscribe = |label: &str, subscriber: &str, events: Vec<&str>, scopes: Vec<String>| {
        store
            .subscribe(
                &fx.home,
                &SubscribeCaller::Owner,
                NewSubscription {
                    label: label.into(),
                    subscriber: Some(subscriber.to_string()),
                    events: events.into_iter().map(str::to_string).collect(),
                    scopes,
                    channels: vec![AlertChannel::Inbox],
                },
            )
            .unwrap();
    };
    subscribe(
        "fleshapron",
        &fleshapron.actor.name,
        vec!["queue.proposed", "lane.blocked"],
        vec!["all".into()],
    );
    subscribe(
        "alpha-done",
        &alpha.actor.name,
        vec!["lane.done"],
        vec!["agent:lane-alpha".into()],
    );
    subscribe(
        "beta-done",
        &beta.actor.name,
        vec!["lane.done"],
        vec!["agent:lane-beta".into()],
    );
    fx.ok(&["subscribe", "flush"]);

    fx.propose();
    store
        .emit_external(
            &fx.home,
            &EmitCaller::Owner,
            "lane.blocked",
            ExternalFact {
                lane: Some("lane-alpha".into()),
                status: Some("blocked".into()),
                ..Default::default()
            },
        )
        .unwrap();
    store
        .emit_external(
            &fx.home,
            &EmitCaller::Owner,
            "pr.ci_changed",
            ExternalFact {
                pr: Some("tamler/another#390".into()),
                head_sha: Some("836350b2".into()),
                status: Some("success".into()),
                ..Default::default()
            },
        )
        .unwrap();
    for lane in ["lane-alpha", "lane-beta"] {
        store
            .emit_external(
                &fx.home,
                &EmitCaller::Owner,
                "lane.done",
                ExternalFact {
                    lane: Some(lane.into()),
                    status: Some("completed".into()),
                    receipt_path: Some(format!("/tmp/{lane}/DONE.md")),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    let report: Value = serde_json::from_str(&fx.ok(&["--json", "subscribe", "flush"])).unwrap();
    assert_eq!(report["delivered"], 4, "{report}");

    let subjects = |who: &str| {
        store
            .inbox(
                who,
                InboxQuery {
                    unread_only: true,
                    urgent_only: false,
                    limit: 10,
                },
            )
            .unwrap()
            .messages
            .into_iter()
            .map(|m| m.message.subject)
            .collect::<Vec<_>>()
    };
    let flesh = subjects(&fleshapron.actor.name).join("\n");
    assert!(flesh.contains("queue.proposed"), "{flesh}");
    assert!(flesh.contains("lane.blocked"), "{flesh}");
    assert!(!flesh.contains("pr.ci_changed"), "{flesh}");
    assert!(!flesh.contains("lane.done"), "{flesh}");

    let alpha_subjects = subjects(&alpha.actor.name).join("\n");
    assert!(alpha_subjects.contains("lane.done"), "{alpha_subjects}");
    assert!(alpha_subjects.contains("lane-alpha"), "{alpha_subjects}");
    assert!(!alpha_subjects.contains("lane-beta"), "{alpha_subjects}");
    assert!(
        !alpha_subjects.contains("queue.proposed"),
        "{alpha_subjects}"
    );

    let beta_subjects = subjects(&beta.actor.name).join("\n");
    assert!(beta_subjects.contains("lane.done"), "{beta_subjects}");
    assert!(beta_subjects.contains("lane-beta"), "{beta_subjects}");
    assert!(!beta_subjects.contains("lane-alpha"), "{beta_subjects}");
    assert!(!beta_subjects.contains("queue.proposed"), "{beta_subjects}");
}

#[cfg(unix)]
#[test]
fn doctor_names_a_loose_secret_and_a_failing_subscription_and_needs_shows_it() {
    let fx = Fx::new();
    // A closed port: deliveries fail and are retried.
    let port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    fx.configure(
        &format!("http://127.0.0.1:{port}/hook"),
        &["queue.proposed"],
    );
    fx.ok(&["subscribe", "flush"]);
    fx.propose();
    fx.ok(&["subscribe", "flush"]);
    write_secret(&fx.secret, 0o644);
    let doctor = fx.cmd(false, &["--json", "doctor"]);
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let row = |name: &str| {
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .find(|c| c["name"] == name)
            .unwrap_or_else(|| panic!("no {name} row in {report}"))
            .clone()
    };
    assert_eq!(row("alert secrets")["status"], "fail");
    assert!(row("alert secrets")["detail"]
        .as_str()
        .unwrap()
        .contains("644"));
    assert_eq!(row("alerts")["status"], "warn");
    assert!(row("alerts")["detail"]
        .as_str()
        .unwrap()
        .contains("fleshapron"));
    assert!(!report.to_string().contains(SECRET));

    // Failing for over an hour: `another needs` lists it. The log is aged by hand.
    let db = rusqlite::Connection::open(fx.home.join(ALERTS_DIR).join(ALERTS_DB)).unwrap();
    db.execute("UPDATE delivery_log SET at = at - 7200000", [])
        .unwrap();
    let needs = fx.ok(&["--json", "needs"]);
    let needs: Value = serde_json::from_str(&needs).unwrap();
    let rows = needs["rows"].as_array().unwrap();
    let row = rows
        .iter()
        .find(|r| r["kind"] == "alert_failing")
        .unwrap_or_else(|| panic!("no alert row in {needs}"));
    assert!(row["next"][0].as_str().unwrap().contains("subscribe log"));
}

#[test]
fn invalid_hand_edited_status_is_visible_in_show_flush_and_doctor() {
    let fx = Fx::new();
    fx.configure("http://127.0.0.1:1/hook", &["queue.done"]);
    let path = fx.home.join(ALERTS_DIR).join("subscriptions.json");
    let mut file: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    file["subscriptions"][0]["statuses"] = json!({"queue.done": ["complted"]});
    std::fs::write(&path, file.to_string()).unwrap();
    let show = fx.fail(false, &["subscribe", "show", "fleshapron"]);
    let flush = fx.cmd(false, &["subscribe", "flush", "--json"]);
    let pass: Value = serde_json::from_slice(&flush.stdout).unwrap();
    let doctor = fx.cmd(false, &["doctor", "--json"]);
    assert!(!doctor.status.success());
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let row = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == "alerts")
        .unwrap();
    assert_eq!(row["status"], "fail");
    for message in [
        show.as_str(),
        pass["problems"][0].as_str().unwrap(),
        row["detail"].as_str().unwrap(),
    ] {
        assert!(
            message.contains("subscriptions.json") && message.contains("fleshapron"),
            "{message}"
        );
    }
}

#[test]
fn a_home_without_alerting_has_no_doctor_rows() {
    let fx = Fx::new();
    let doctor = fx.cmd(false, &["--json", "doctor"]);
    let report: Value = serde_json::from_slice(&doctor.stdout).unwrap();
    let names: Vec<&str> = report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["name"].as_str())
        .collect();
    for row in ["alerts", "alert secrets", "alert outbox"] {
        assert!(!names.contains(&row), "{row} in {names:?}");
    }
    // Nothing was created in the home either.
    assert!(!fx.home.join(ALERTS_DIR).exists());
}

fn refs(v: &[String]) -> Vec<&str> {
    v.iter().map(String::as_str).collect()
}

/// Review P1-4: a user name, password or query token in a hand-edited URL is never shown
/// by `list`, `show` or `test`, in text or JSON.
#[test]
fn a_url_credential_is_never_printed() {
    let fx = Fx::new();
    fx.configure(
        "https://bot:SYNTHETIC-CRED-51@hooks.example.test:8443/in?token=SYNTHETIC-CRED-52",
        &["queue.done"],
    );
    for args in [
        &["subscribe", "list"][..],
        &["subscribe", "list", "--json"],
        &["subscribe", "show", "fleshapron"],
        &["subscribe", "show", "fleshapron", "--json"],
    ] {
        let out = fx.ok(args);
        assert!(!out.contains("SYNTHETIC-CRED"), "{args:?}: {out}");
        assert!(
            out.contains("hooks.example.test:8443/..."),
            "{args:?}: {out}"
        );
    }
    let out = fx.cmd(false, &["subscribe", "test", "fleshapron"]);
    let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(!all.contains("SYNTHETIC-CRED"), "{all}");
    let log = fx.ok(&["subscribe", "log", "--json"]);
    assert!(!log.contains("SYNTHETIC-CRED"), "{log}");
}

/// Review rv2 P1-1: a token in a valid URL's path or query is never printed, not by
/// `list` or `show`, and not by the HTTP client's own trace logging during a real send.
#[test]
fn a_path_or_query_token_is_never_printed_even_with_http_tracing() {
    let fx = Fx::new();
    let (url, received) = listener(204);
    let url = format!("{url}/SYNTHETIC-PATH-61?token=SYNTHETIC-CRED-62");
    fx.configure(&url, &["queue.done"]);
    for args in [
        &["subscribe", "list"][..],
        &["subscribe", "list", "--json"],
        &["subscribe", "show", "fleshapron"],
        &["subscribe", "show", "fleshapron", "--json"],
    ] {
        let out = fx.ok(args);
        assert!(!out.contains("SYNTHETIC-"), "{args:?}: {out}");
        assert!(out.contains("127.0.0.1:"), "{args:?}: {out}");
    }
    let out = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["subscribe", "test", "fleshapron"])
        .current_dir(&fx.shop)
        .env("ANOTHER_HOME", &fx.home)
        .env("ANOTHER_LOG", "trace,ureq=trace,ureq_proto=trace")
        .env_remove("ANOTHER_AGENT")
        .output()
        .unwrap();
    let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert!(out.status.success(), "{all}");
    assert!(all.contains("delivered"), "{all}");
    assert!(!all.contains("SYNTHETIC-"), "{all}");
    // The request did go to the full URL.
    let got = received.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(
        got.request_line.contains("SYNTHETIC-PATH-61"),
        "{}",
        got.request_line
    );
}

/// Review rv3 P1-1: a directive for a module inside the HTTP client is more specific
/// than a cap on the crate, so it must not be able to turn the client's URL logging on.
#[test]
fn no_log_filter_can_print_a_webhook_token() {
    let fx = Fx::new();
    let (url, received) = listener(204);
    let url = format!("{url}/SYNTHETIC-PATH-63?token=SYNTHETIC-CRED-64");
    fx.configure(&url, &["queue.done"]);
    for filter in [
        "ureq::run=trace,ureq::util=trace",
        "trace,ureq::run=trace,ureq::unversioned=trace,ureq_proto::client=trace",
        "ureq_proto::client::flow=trace,ureq::pool=debug",
        "ureq[]=trace,ureq::run[]=trace",
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_another"))
            .args(["subscribe", "test", "fleshapron"])
            .current_dir(&fx.shop)
            .env("ANOTHER_HOME", &fx.home)
            .env("ANOTHER_LOG", filter)
            .env_remove("ANOTHER_AGENT")
            .output()
            .unwrap();
        let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
        assert!(out.status.success(), "{filter}: {all}");
        assert!(all.contains("delivered"), "{filter}: {all}");
        assert!(!all.contains("SYNTHETIC-"), "{filter}: {all}");
        let got = received.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(got.request_line.contains("SYNTHETIC-PATH-63"), "{filter}");
    }
}
