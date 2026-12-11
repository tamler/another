//! Resource CLI, orphan scanning, and human-approved reaping against real processes.

#[path = "common/hosted_ci.rs"]
mod hosted_ci;

use std::path::Path;
use std::process::{Child, Command, Output, Stdio};

use another::mcp::AnotherMcp;
use another_core::Store;
use rmcp::model::{CallToolRequestParams, ClientConfig};
use rmcp::ServiceExt;
use serde_json::{json, Value};

fn another(home: &Path, args: &[&str]) -> Output {
    {
        let mut legacy_fixture_command = Command::new(env!("CARGO_BIN_EXE_another"));
        legacy_fixture_command.arg("--unguarded-repair");
        legacy_fixture_command
    }
    .args(args)
    .env("ANOTHER_HOME", home)
    .env_remove("ANOTHER_AGENT")
    .stdin(Stdio::null())
    .output()
    .unwrap()
}

fn json(home: &Path, args: &[&str]) -> Value {
    let mut all = vec!["--json"];
    all.extend_from_slice(args);
    let out = another(home, &all);
    assert!(
        out.status.success(),
        "another {args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

fn sleeper() -> Child {
    Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "resource_cli_flow", "--nocapture"])
        .env("ANOTHER_RESOURCE_TEST_CHILD", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn process_fixture_exits_when_its_input_closes() {
    let mut child = sleeper();
    assert!(child.try_wait().unwrap().is_none());
    let info = another::scan::process_info(child.id()).expect("child process must be inspectable");
    assert_eq!(info.pid, child.id());
    assert_eq!(Some(info.user), another::scan::current_user());
    let executable = std::env::current_exe().unwrap();
    let name = executable.file_name().unwrap().to_str().unwrap();
    assert!(
        info.command.contains(name),
        "unexpected process image: {}",
        info.command
    );
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
}

fn setup(home: &Path) {
    json(home, &["agent", "register", "alice", "--program", "claude"]);
    json(home, &["agent", "register", "bob", "--program", "codex"]);
}

#[test]
fn resource_cli_flow() {
    if std::env::var_os("ANOTHER_RESOURCE_TEST_CHILD").as_deref() == Some(std::ffi::OsStr::new("1"))
    {
        std::io::copy(&mut std::io::stdin(), &mut std::io::sink()).unwrap();
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    setup(home);
    let reg = json(
        home,
        &[
            "resource",
            "register",
            "dev_server",
            "vite@5173",
            "--agent",
            "alice",
            "--endpoint",
            "http://127.0.0.1:5173",
            "--purpose",
            "frontend",
            "--meta",
            "framework=vite",
        ],
    );
    assert_eq!(reg["outcome"], "registered");
    assert_eq!(reg["resource"]["port"], 5173);
    assert_eq!(reg["resource"]["metadata"]["framework"], "vite");

    let found = json(home, &["resources", "--query", "5173"]);
    assert_eq!(found.as_array().unwrap().len(), 1);

    // A second agent finds it and borrows instead of starting another.
    let dup = another(
        home,
        &[
            "--json",
            "resource",
            "register",
            "dev_server",
            "vite@5173",
            "--agent",
            "bob",
        ],
    );
    assert!(!dup.status.success());
    let err: Value = serde_json::from_slice(&dup.stdout).unwrap();
    assert_eq!(err["error"]["code"], "conflict");
    let b = json(home, &["borrow", "dev_server:vite@5173", "--agent", "bob"]);
    assert_eq!(b["resource"]["refcount"], 2);
    json(home, &["resource", "heartbeat", "--agent", "bob"]);
    let rel = json(
        home,
        &["release", "dev_server:vite@5173", "--agent", "alice"],
    );
    assert_eq!(rel["outcome"], "transferred");
    assert_eq!(rel["resource"]["owner"], "bob");

    // The old keep flag no longer delays session release.
    json(home, &["heartbeat", "--agent", "bob", "--end", "--keep"]);
    assert_eq!(json(home, &["resources"])[0]["status"], "lapsed");
    json(home, &["heartbeat", "--agent", "bob", "--end"]);
    assert_eq!(json(home, &["resources"])[0]["status"], "lapsed");

    let orphans = json(home, &["orphans", "--no-scan"]);
    let list = orphans["orphans"].as_array().unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0]["source"], "lapsed_lease");
    assert!(orphans["scan"].is_null());

    // Human output renders.
    let text = another(home, &["resources"]);
    assert!(String::from_utf8_lossy(&text.stdout).contains("vite@5173"));
}

#[test]
fn reap_requires_lapse_grace_and_confirmation() {
    #[cfg(windows)]
    hosted_ci::require_hosted_runner();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    setup(home);
    let mut child = sleeper();
    let pid = child.id().to_string();
    let reg = json(
        home,
        &[
            "resource", "register", "long_job", "eval-run", "--agent", "alice", "--pid", &pid,
        ],
    );
    let id = reg["resource"]["resource_id"].as_str().unwrap().to_string();

    // Live: blocked even with --confirm.
    let plan = json(home, &["reap", &id, "--grace", "0"]);
    assert_eq!(plan["eligible"], false);
    assert!(plan["blockers"][0].as_str().unwrap().contains("is live"));
    let refused = another(home, &["reap", &id, "--grace", "0", "--confirm"]);
    assert!(!refused.status.success());
    assert!(child.try_wait().unwrap().is_none(), "still running");

    let db = rusqlite::Connection::open(home.join(another_core::DB_FILE)).unwrap();
    let set_expiry = |age_seconds: i64| {
        db.execute(
            "UPDATE resource_leases SET expires_at = ?1 WHERE resource_id = ?2",
            rusqlite::params![another_core::now_ms() - age_seconds * 1000, id],
        )
        .unwrap();
    };
    set_expiry(1);
    // Lapsed but inside the grace period: blocked without sweeping the lease.
    let plan = json(home, &["reap", &id]);
    assert_eq!(plan["eligible"], false);
    assert!(plan["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .any(|b| b.as_str().unwrap().contains("grace period is 600s")));

    // Move the unswept lease past grace. The plan still leaves it untouched.
    set_expiry(601);
    let plan = json(home, &["reap", &id]);
    assert_eq!(plan["eligible"], true, "{plan}");
    assert_eq!(plan["executed"], false);
    #[cfg(not(windows))]
    assert!(plan["command"]
        .as_str()
        .unwrap()
        .contains("resource_cli_flow"));
    #[cfg(windows)]
    assert_eq!(
        std::fs::canonicalize(plan["command"].as_str().unwrap()).unwrap(),
        std::env::current_exe().unwrap().canonicalize().unwrap()
    );
    assert!(child.try_wait().unwrap().is_none(), "plan must not signal");

    assert_eq!(
        db.query_row(
            "SELECT lapsed_at FROM resources WHERE resource_id = ?1",
            [&id],
            |row| row.get::<_, Option<i64>>(0),
        )
        .unwrap(),
        None
    );
    let done = json(home, &["reap", &id, "--confirm"]);
    assert_eq!(done["executed"], true);
    let status = child.wait().unwrap();
    assert!(!status.success(), "confirmed stop must terminate the child");
    #[cfg(windows)]
    assert!(done["outcome"]
        .as_str()
        .unwrap()
        .contains("Windows hard stop"));
    let all = json(home, &["resources", "--all"]);
    assert_eq!(all[0]["status"], "released");
    let feed = json(home, &["activity", "--kinds", "resource"]);
    assert!(feed["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["kind"] == "resource.reaped"));
}

/// #336 review P1-2: a pid recorded before the v20 upgrade may name a different process
/// now, so the plan names that and a confirmed reap does not signal it, even past grace.
#[test]
fn reap_refuses_a_pid_recorded_before_the_v20_upgrade() {
    #[cfg(windows)]
    hosted_ci::require_hosted_runner();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    setup(home);
    let mut child = sleeper();
    let pid = child.id().to_string();
    let reg = json(
        home,
        &[
            "resource", "register", "long_job", "old-run", "--agent", "alice", "--pid", &pid,
        ],
    );
    let id = reg["resource"]["resource_id"].as_str().unwrap().to_string();
    json(home, &["release", &id, "--agent", "alice"]);
    rusqlite::Connection::open(home.join(another_core::DB_FILE))
        .unwrap()
        .execute(
            "UPDATE resources SET pid_unverified = 1 WHERE resource_id = ?1",
            [&id],
        )
        .unwrap();

    let plan = json(home, &["reap", &id, "--grace", "0"]);
    assert_eq!(plan["eligible"], false, "{plan}");
    assert!(
        plan["blockers"].as_array().unwrap().iter().any(|b| b
            .as_str()
            .unwrap()
            .contains("recorded before the v20 upgrade")),
        "{plan}"
    );
    let refused = another(home, &["reap", &id, "--grace", "0", "--confirm"]);
    assert!(!refused.status.success());
    assert!(child.try_wait().unwrap().is_none(), "still running");
    drop(child.stdin.take());
    child.wait().unwrap();

    // #336 rv3 P1-2: the recovery command the blocker prints runs as written, once a
    // registered agent fills its placeholder, with no flag added by this test's helper.
    let blocker = plan["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find(|b| b.contains("recorded before the v20 upgrade"))
        .unwrap();
    let command = blocker
        .split('`')
        .nth(1)
        .unwrap_or_else(|| panic!("no command in {blocker:?}"));
    let gone = json(home, &["reap", &id, "--grace", "0"]);
    let missing_pid_hint = gone["blockers"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .find(|line| line.starts_with(&format!("pid {pid} is not running;")))
        .unwrap_or_else(|| panic!("no missing-process hint in {gone}"));
    assert_eq!(missing_pid_hint.split('`').nth(1), Some(command), "{gone}");

    let words: Vec<&str> = command.split_whitespace().collect();
    assert_eq!(words[0], "another", "{command}");
    assert!(words.contains(&"--unguarded-repair"), "{command}");
    assert!(words.contains(&"<agent>"), "{command}");
    let args: Vec<&str> = words[1..]
        .iter()
        .map(|w| if *w == "<agent>" { "bob" } else { *w })
        .collect();
    let without_repair: Vec<&str> = args
        .iter()
        .copied()
        .filter(|w| *w != "--unguarded-repair")
        .collect();
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_another"))
            .args(args)
            .env("ANOTHER_HOME", home)
            .env_remove("ANOTHER_AGENT")
            .stdin(Stdio::null())
            .output()
            .unwrap()
    };
    assert!(
        !run(&without_repair).status.success(),
        "the repair flag is required"
    );
    let out = run(&args);
    assert!(
        out.status.success(),
        "{command}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let after = json(home, &["reap", &id, "--grace", "0"]);
    assert_eq!(after["eligible"], false, "{after}");
    let orphans = json(home, &["orphans", "--no-scan"]);
    assert!(
        !orphans.to_string().contains(&id),
        "a resource marked stopped is no longer an orphan: {orphans}"
    );
}

#[tokio::test]
async fn mcp_reap_never_terminates() {
    hosted_ci::require_hosted_runner();
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().to_path_buf();
    setup(&home);
    let mut child = sleeper();
    let pid = child.id();
    let reg = json(
        &home,
        &[
            "resource",
            "register",
            "long_job",
            "train",
            "--agent",
            "alice",
            "--pid",
            &pid.to_string(),
        ],
    );
    let id = reg["resource"]["resource_id"].as_str().unwrap().to_string();
    json(&home, &["release", &id, "--agent", "alice"]);

    let store = Store::open(&home).unwrap().unguarded_repair();
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let server = AnotherMcp::legacy_repair(store)
            .serve(server_io)
            .await
            .unwrap();
        let _ = server.waiting().await;
    });
    let client = ClientConfig::default().serve(client_io).await.unwrap();
    let args =
        json!({ "agent": "bob", "target": id, "grace_seconds": 0, "reason": "lease lapsed" });
    let res = client
        .call_tool(
            CallToolRequestParams::new("resource_reap")
                .with_arguments(args.as_object().cloned().unwrap()),
        )
        .await
        .unwrap();
    let out = res.structured_content.unwrap();
    assert_eq!(out["executed"], false);
    assert_eq!(out["plan"]["eligible"], true);
    assert!(out["human_command"].as_str().unwrap().contains("--confirm"));
    assert!(child.try_wait().unwrap().is_none(), "MCP must never signal");

    let orphans = client
        .call_tool(
            CallToolRequestParams::new("orphans_list")
                .with_arguments(json!({ "scan": false }).as_object().cloned().unwrap()),
        )
        .await
        .unwrap()
        .structured_content
        .unwrap();
    assert_eq!(orphans["orphans"][0]["target"], id.as_str());
    client.cancel().await.unwrap();

    let feed = json(&home, &["activity", "--kinds", "resource"]);
    assert!(feed["items"]
        .as_array()
        .unwrap()
        .iter()
        .any(|i| i["summary"]
            .as_str()
            .unwrap()
            .contains("bob asked a human to reap")));
    child.kill().unwrap();
    child.wait().unwrap();
}

/// Q20: the CLI refuses an endpoint, purpose or `--meta` over its size limit with one line
/// on standard error that names the field, its size and the limit, and a failing exit code.
/// Nothing is registered.
#[test]
fn oversized_resource_text_and_metadata_are_refused_by_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    setup(home);
    let endpoint = "x".repeat(another_core::MAX_RESOURCE_ENDPOINT_BYTES + 1);
    let purpose = "x".repeat(another_core::MAX_RESOURCE_PURPOSE_BYTES + 1);
    let meta = format!(
        "blob={}",
        "x".repeat(another_core::MAX_RESOURCE_METADATA_BYTES)
    );
    let mut cases = vec![
        (
            "--endpoint",
            &endpoint,
            "another: resource endpoint is 2049 bytes; the limit is 2048\n",
        ),
        (
            "--purpose",
            &purpose,
            "another: resource purpose is 1025 bytes; the limit is 1024\n",
        ),
    ];
    // A Windows command line holds at most 32,767 characters, so no `--meta` given there
    // can reach the 64 KiB limit and the process cannot even be started with one.
    if !cfg!(windows) {
        cases.push((
            "--meta",
            &meta,
            "another: metadata is 65547 bytes as JSON; the limit is 65536\n",
        ));
    }
    for (flag, value, message) in cases {
        let out = another(
            home,
            &[
                "resource",
                "register",
                "dev_server",
                "vite@5173",
                "--agent",
                "alice",
                flag,
                value,
            ],
        );
        assert!(!out.status.success(), "{flag} was accepted");
        assert_eq!(String::from_utf8_lossy(&out.stderr), message, "{flag}");
        assert!(out.stdout.is_empty(), "{flag}");
    }
    assert_eq!(
        json(home, &["resources", "--all"]),
        json!([]),
        "a refusal registered a resource"
    );
}

#[test]
fn scan_finds_unregistered_listeners() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    setup(home);
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let me = std::process::id();

    let report = json(home, &["orphans"]);
    if report["scan"]["scanner"] == "none" {
        eprintln!("no lsof/ss on this machine; skipping scan assertions");
        return;
    }
    let ours =
        |r: &Value| {
            r["orphans"].as_array().unwrap().iter().any(|o| {
                o["source"] == "unregistered_listener" && o["port"] == port && o["pid"] == me
            })
        };
    assert!(ours(&report), "{report}");
    // A pid target plan for it is computed (this process is young; grace blocks it).
    let plan = json(home, &["reap", &format!("pid:{me}"), "--grace", "3600"]);
    assert_eq!(plan["eligible"], false);

    // Once registered, it is no longer an orphan.
    json(
        home,
        &[
            "resource",
            "register",
            "port",
            &format!("tcp:127.0.0.1:{port}"),
            "--agent",
            "alice",
        ],
    );
    assert!(!ours(&json(home, &["orphans"])));
    drop(listener);
}

#[test]
fn orphan_age_is_zero_when_the_clock_moves_back() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    setup(home);
    let reg = json(
        home,
        &[
            "resource",
            "register",
            "long_job",
            "clock-test",
            "--agent",
            "alice",
        ],
    );
    let id = reg["resource"]["resource_id"].as_str().unwrap();
    json(home, &["release", id, "--agent", "alice"]);
    rusqlite::Connection::open(home.join(another_core::DB_FILE))
        .unwrap()
        .execute(
            "UPDATE resources SET lapsed_at = ?1 WHERE resource_id = ?2",
            rusqlite::params![another_core::now_ms() + 60_000, id],
        )
        .unwrap();
    let orphans = json(home, &["orphans", "--no-scan"]);
    assert_eq!(orphans["orphans"][0]["age_seconds"], 0);
}

/// Orphans and the reap plan account for the lease deadline before the next sweep.
#[test]
fn resource_and_orphan_listings_report_dead_pid_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    setup(home);
    let mut child = sleeper();
    let pid = child.id().to_string();
    drop(child.stdin.take());
    assert!(child.wait().unwrap().success());
    let reg = json(
        home,
        &[
            "resource",
            "register",
            "dev_server",
            "eval-run",
            "--agent",
            "alice",
            "--pid",
            &pid,
        ],
    );
    let id = reg["resource"]["resource_id"].as_str().unwrap().to_string();
    let db = rusqlite::Connection::open(home.join(another_core::DB_FILE)).unwrap();
    db.execute(
        "UPDATE resource_leases SET expires_at = 1000 WHERE resource_id = ?1",
        [&id],
    )
    .unwrap();
    let expired = |db: &rusqlite::Connection| -> i64 {
        db.query_row(
            "SELECT count(*) FROM events WHERE kind = 'resource.lease_expired'",
            [],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(expired(&db), 0);

    let orphans = json(home, &["orphans", "--no-scan"]);
    assert_eq!(expired(&db), 0, "orphans must not sweep");
    let list = orphans["orphans"].as_array().unwrap();
    assert_eq!(list.len(), 1, "{orphans}");
    assert_eq!(list[0]["source"], "lapsed_lease");
    assert_eq!(list[0]["target"], id.as_str());
    assert_eq!(list[0]["resource"]["status"], "lapsed");
    assert_eq!(list[0]["resource"]["liveness"], "dead");
    assert!(list[0]["resource"]["lapsed_since"].is_string(), "{orphans}");
    assert!(list[0]["age_seconds"].as_i64().unwrap() > 600, "{orphans}");
    let resources = json(home, &["resources"]);
    assert_eq!(resources[0]["liveness"], "dead");
    assert_eq!(expired(&db), 0, "resources must not sweep");
    for args in [&["resources"][..], &["orphans", "--no-scan"][..]] {
        let output = another(home, args);
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).contains("dead"));
    }

    let plan = json(home, &["reap", &id]);
    assert_eq!(plan["eligible"], false, "{plan}");
    assert_eq!(plan["executed"], false);
    assert!(plan["age_seconds"].as_i64().unwrap() > 600, "{plan}");
    let blockers = plan["blockers"].as_array().unwrap();
    assert!(!blockers.is_empty(), "{plan}");
    assert!(
        blockers[0].as_str().unwrap().contains("is not running"),
        "{plan}"
    );
}
