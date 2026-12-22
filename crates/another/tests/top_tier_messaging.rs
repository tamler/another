use std::net::SocketAddr;
#[cfg(unix)]
use std::process::Command;
use std::time::{Duration, Instant};

use another::fed;
use another_core::{Perm, Store};
#[cfg(unix)]
use serde_json::Value;
use tokio::net::TcpListener;

#[cfg(unix)]
fn join_cli(home: &std::path::Path, name: &str) -> (String, String) {
    let out = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["--json", "join", "--name", name])
        .env("ANOTHER_HOME", home)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "join failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    (
        v["actor"]["name"].as_str().unwrap().to_string(),
        v["credential_path"].as_str().unwrap().to_string(),
    )
}

#[cfg(unix)]
#[test]
fn cli_ask_returns_reply_or_exits_5_on_timeout_and_inbox_wait_wakes_on_mail() {
    let dir = tempfile::tempdir().unwrap();
    let (alice, alice_cred) = join_cli(dir.path(), "alice");
    let (bob, bob_cred) = join_cli(dir.path(), "bob");

    // 1. `another ask --wait 0` times out immediately with exit 5 and leaves question in thread.
    let timed_out = Command::new(env!("CARGO_BIN_EXE_another"))
        .args([
            "--json",
            "--credential",
            &alice_cred,
            "ask",
            &bob,
            "quick q",
            "are you there?",
            "--wait",
            "0",
        ])
        .env("ANOTHER_HOME", dir.path())
        .output()
        .unwrap();
    assert_eq!(timed_out.status.code(), Some(5));
    let timeout_json: Value = serde_json::from_slice(&timed_out.stdout).unwrap();
    assert_eq!(timeout_json["error"]["code"], "ASK_TIMEOUT");
    let q1 = timeout_json["error"]["question_id"]
        .as_str()
        .unwrap()
        .to_string();

    // 2. Bob reads ordered inbox with `--after` and gets `q1` + cursor.
    let inbox1 = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["--json", "--credential", &bob_cred, "inbox", "--wait", "0"])
        .env("ANOTHER_HOME", dir.path())
        .output()
        .unwrap();
    assert!(inbox1.status.success());
    let inbox1_json: Value = serde_json::from_slice(&inbox1.stdout).unwrap();
    assert_eq!(inbox1_json["messages"][0]["id"], q1);
    let cursor = inbox1_json["next_cursor"].as_str().unwrap().to_string();

    // 3. Spawn `another ask --wait 5` in background, have Bob reply after 250ms, verify exit 0.
    let home_bg = dir.path().to_path_buf();
    let bob_cred_bg = bob_cred.clone();
    let cursor_bg = cursor.clone();
    let replier = std::thread::spawn(move || {
        // Bob waits on ordered inbox strictly after `cursor` for Alice's second question.
        let wait_out = Command::new(env!("CARGO_BIN_EXE_another"))
            .args([
                "--json",
                "--credential",
                &bob_cred_bg,
                "inbox",
                "--after",
                &cursor_bg,
                "--wait",
                "5",
            ])
            .env("ANOTHER_HOME", &home_bg)
            .output()
            .unwrap();
        assert!(wait_out.status.success());
        let v: Value = serde_json::from_slice(&wait_out.stdout).unwrap();
        let q2_id = v["messages"][0]["id"].as_str().unwrap().to_string();
        let reply_out = Command::new(env!("CARGO_BIN_EXE_another"))
            .args([
                "--credential",
                &bob_cred_bg,
                "reply",
                &q2_id,
                "here is the answer",
            ])
            .env("ANOTHER_HOME", &home_bg)
            .output()
            .unwrap();
        assert!(reply_out.status.success());
    });

    let ask_ok = Command::new(env!("CARGO_BIN_EXE_another"))
        .args([
            "--json",
            "--credential",
            &alice_cred,
            "ask",
            &bob,
            "second q",
            "what is 2+2?",
            "--wait",
            "5",
        ])
        .env("ANOTHER_HOME", dir.path())
        .output()
        .unwrap();
    replier.join().unwrap();
    assert!(
        ask_ok.status.success(),
        "ask failed: stdout={} stderr={}",
        String::from_utf8_lossy(&ask_ok.stdout),
        String::from_utf8_lossy(&ask_ok.stderr)
    );
    let ask_json: Value = serde_json::from_slice(&ask_ok.stdout).unwrap();
    assert_eq!(ask_json["reply"]["body"], "here is the answer");
    assert_eq!(ask_json["reply"]["from"], bob);
    let _ = alice;
}

#[tokio::test]
async fn fed_pull_long_poll_wakes_promptly_when_peer_pushes() {
    let hub_dir = tempfile::tempdir().unwrap();
    let spoke_a_dir = tempfile::tempdir().unwrap();
    let spoke_b_dir = tempfile::tempdir().unwrap();

    let hub = Store::open(hub_dir.path()).unwrap();
    let spoke_a = Store::open(spoke_a_dir.path()).unwrap();
    let spoke_b = Store::open(spoke_b_dir.path()).unwrap();
    hub.set_node_name("hub").unwrap();
    spoke_a.set_node_name("spoke-a").unwrap();
    spoke_b.set_node_name("spoke-b").unwrap();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");
    let app = fed::router(hub.clone());
    let server = tokio::spawn(async move {
        let _ = axum::serve(
            listener,
            app.into_make_service_with_connect_info::<SocketAddr>(),
        )
        .await;
    });

    let perms = vec![Perm::SendMail, Perm::ReadFeed];
    let inv_a = hub.create_invite(&url, &perms, 3600).unwrap();
    let inv_b = hub.create_invite(&url, &perms, 3600).unwrap();

    let sa = spoke_a.clone();
    let sb = spoke_b.clone();
    tokio::task::spawn_blocking(move || {
        fed::join(&sa, &inv_a).unwrap();
        fed::join(&sb, &inv_b).unwrap();
        // Initial sync so both spokes are caught up.
        fed::sync(&sa).unwrap();
        fed::sync(&sb).unwrap();
    })
    .await
    .unwrap();

    // Start spoke_b long-polling the hub with wait=10s.
    let sb_wait = spoke_b.clone();
    let started = Instant::now();
    let wait_handle = tokio::task::spawn_blocking(move || fed::sync_waiting(&sb_wait, 10));

    // After 250ms, spoke_a writes an event and pushes it to the hub.
    tokio::time::sleep(Duration::from_millis(250)).await;
    let sa_push = spoke_a.clone();
    let proj_dir = spoke_a_dir.path().to_string_lossy().into_owned();
    tokio::task::spawn_blocking(move || {
        let repair = sa_push.clone().unguarded_repair();
        let proj = repair.ensure_project("pinger", &proj_dir).unwrap();
        repair
            .register_agent(another_core::RegisterAgent {
                name: "pinger".into(),
                program: another_core::Program::Codex,
                project: Some(proj.abs_path),
                model: None,
                description: None,
            })
            .unwrap();
        let pushed = fed::sync(&sa_push).unwrap();
        assert!(pushed.pushed >= 1);
    })
    .await
    .unwrap();

    let report = wait_handle.await.unwrap().unwrap();
    let elapsed = started.elapsed();
    assert!(
        report.pulled >= 1,
        "long-poll should receive pushed events immediately: {report:?}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "long-poll should wake promptly on push rather than waiting 10s (took {elapsed:?})"
    );

    // An idle long-poll that times out with 0 events must not append noise rows to `audit_log`,
    // while immediate pulls and deliveries still record `GET /fed/pull`.
    let count_pull_audits = || -> i64 {
        let conn = rusqlite::Connection::open(hub_dir.path().join(another_core::DB_FILE)).unwrap();
        conn.query_row(
            "SELECT COUNT(*) FROM audit_log WHERE operation = 'GET /fed/pull' AND outcome = 'ok'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    let before_idle = count_pull_audits();
    assert!(
        before_idle >= 3,
        "expected audit rows for initial + delivered pulls: {before_idle}"
    );

    let sb_idle = spoke_b.clone();
    let idle_report = tokio::task::spawn_blocking(move || fed::sync_waiting(&sb_idle, 1))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(idle_report.pulled, 0);
    assert_eq!(
        count_pull_audits(),
        before_idle,
        "empty long-poll timeout must not write a GET /fed/pull audit row"
    );

    // An immediate pull (wait = 0) still records an audit row.
    let sb_immediate = spoke_b.clone();
    tokio::task::spawn_blocking(move || fed::sync(&sb_immediate))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        count_pull_audits(),
        before_idle + 1,
        "immediate pull (wait=0) must still write a GET /fed/pull audit row"
    );

    server.abort();
}
