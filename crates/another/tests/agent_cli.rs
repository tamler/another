#![cfg(unix)]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

use serde_json::Value;

fn command(home: &Path, cwd: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_another"));
    command
        .env_clear()
        .env("HOME", home)
        .env("ANOTHER_HOME", home)
        .current_dir(cwd);
    command
}

fn execute(mut command: Command, args: &[&str]) -> Output {
    command.args(args).output().unwrap()
}

fn json(mut command: Command, args: &[&str]) -> Value {
    command.arg("--json");
    let output = execute(command, args);
    assert!(
        output.status.success(),
        "{args:?}: {}{}",
        String::from_utf8_lossy(&output.stderr),
        String::from_utf8_lossy(&output.stdout)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn join(home: &Path, cwd: &Path, name: &str) -> Value {
    let grant = another::join_grants::issue(home, name, 600).unwrap();
    let mut command = command(home, cwd);
    command.env("ANOTHER_JOIN_GRANT_FILE", grant);
    json(command, &["join", "--name", name])
}

#[test]
fn joined_actors_use_short_commands_and_incremental_mail() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let project = root.path().join("checkout");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir(&project).unwrap();
    std::fs::write(project.join("example[1].txt"), "").unwrap();
    let plain = || command(&home, &project);
    let alice = join(&home, &project, "alice");
    let bob = join(&home, &project, "bob");
    let carol = join(&home, &project, "carol");
    let as_actor = |onboard: &Value| {
        let mut command = plain();
        command.env(
            "ANOTHER_CREDENTIAL",
            onboard["credential_path"].as_str().unwrap(),
        );
        command
    };
    let alice_name = alice["actor"]["name"].as_str().unwrap();
    let bob_name = bob["actor"]["name"].as_str().unwrap();
    let body = format!("first line\n{}", "🦀".repeat(500));
    let sent = json(as_actor(&alice), &["send", bob_name, "Subject", &body]);
    let id = sent["message_id"].as_str().unwrap();

    let text = execute(as_actor(&bob), &["inbox"]);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    assert_eq!(text.lines().count(), 1);
    assert!(text.contains("Subject | first line "));
    let first = json(as_actor(&bob), &["inbox", "--new"]);
    assert_eq!(first["messages"][0]["id"], id);
    assert_eq!(
        first["messages"][0]["preview"]
            .as_str()
            .unwrap()
            .chars()
            .count(),
        120
    );
    assert_eq!(
        json(as_actor(&bob), &["inbox", "--new"])["messages"],
        serde_json::json!([])
    );
    assert_eq!(
        json(as_actor(&bob), &["inbox", "--unread"])["messages"][0]["id"],
        id
    );
    let replied = json(as_actor(&bob), &["reply", id, "Received"]);
    assert_eq!(replied["reply_to"], id);
    assert_eq!(replied["thread_id"], sent["thread_id"]);
    assert_eq!(replied["to"][0], alice_name);
    assert_eq!(
        json(as_actor(&alice), &["inbox", "--new"])["messages"][0]["id"],
        replied["message_id"]
    );
    assert!(!execute(as_actor(&carol), &["reply", id, "Forged reply"])
        .status
        .success());
    assert_eq!(json(as_actor(&bob), &["ack", id])["updated"][0], id);
    assert_eq!(
        json(as_actor(&bob), &["inbox", "--unread"])["messages"],
        serde_json::json!([])
    );
    assert!(execute(as_actor(&bob), &["heartbeat"]).status.success());
    assert_eq!(
        json(as_actor(&bob), &["instructions"]),
        json(plain(), &["instructions"])
    );
    let templates = execute(as_actor(&bob), &["send", "--template", "list"]);
    assert!(templates.status.success());
    assert!(String::from_utf8_lossy(&templates.stdout).contains("review"));

    let hold = json(as_actor(&alice), &["hold", "example[1].txt"]);
    assert_eq!(hold["granted"].as_array().unwrap().len(), 1);
    let blocked = execute(as_actor(&bob), &["hold", "example[1].txt", "--json"]);
    assert_eq!(blocked.status.code(), Some(3));
    assert_eq!(
        json(as_actor(&bob), &["hold", "release", "example[1].txt"])["released"],
        serde_json::json!([])
    );
    let release = execute(as_actor(&bob), &["hold", "release", "example[1].txt"]);
    assert!(release.status.success());
    assert_eq!(String::from_utf8_lossy(&release.stdout), "0 released\n");
    assert!(String::from_utf8_lossy(&release.stderr).contains("nothing of yours is held"));
    assert_eq!(
        json(as_actor(&alice), &["hold", "release", "example[1].txt"])["released"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert!(execute(as_actor(&bob), &["hold", "example[1].txt"])
        .status
        .success());

    for args in [
        vec!["inbox"],
        vec!["inbox", "--agent", bob_name],
        vec!["send", bob_name, "Subject"],
        vec!["reply", id, "Body"],
        vec!["ack", id],
        vec!["hold", "example.txt"],
        vec!["hold", "release", "example.txt"],
    ] {
        let result = execute(plain(), &args);
        assert!(!result.status.success(), "{args:?}");
        assert!(
            String::from_utf8_lossy(&result.stderr).contains("NO_ACTOR"),
            "{args:?}"
        );
    }
    let mut forged = plain();
    forged
        .env("ANOTHER_AGENT", bob_name)
        .env("CODEX_THREAD_ID", "forged");
    assert!(String::from_utf8_lossy(&execute(forged, &["inbox"]).stderr).contains("NO_ACTOR"));

    let oversized = "🦀".repeat(1000);
    let oversized_subject = "🦀".repeat(120);
    for _ in 0..12 {
        json(
            as_actor(&alice),
            &["send", bob_name, &oversized_subject, &oversized],
        );
    }
    let first = execute(as_actor(&bob), &["inbox", "--new", "--json"]);
    assert!(first.status.success());
    assert!(first.stdout.len() < 16 * 1024);
    let view: Value = serde_json::from_slice(&first.stdout).unwrap();
    assert_eq!(view["messages"].as_array().unwrap().len(), 10);
    assert_eq!(
        json(as_actor(&bob), &["inbox", "--new"])["messages"]
            .as_array()
            .unwrap()
            .len(),
        2
    );
    assert_eq!(
        json(as_actor(&bob), &["inbox", "--new"])["messages"],
        serde_json::json!([])
    );
}

#[test]
fn joined_heartbeat_reports_a_database_lock() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let joined = join(home, home, "worker");
    let mut heartbeat = command(home, home);
    heartbeat.env(
        "ANOTHER_CREDENTIAL",
        joined["credential_path"].as_str().unwrap(),
    );

    let mut db = rusqlite::Connection::open(home.join(another_core::DB_FILE)).unwrap();
    let lock = db
        .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
        .unwrap();
    let output = execute(heartbeat, &["heartbeat", "--json"]);
    assert_eq!(output.status.code(), Some(1));
    let error: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(error["error"]["code"], "db", "{error}");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("database is locked"),
        "{error}"
    );
    lock.rollback().unwrap();
}

#[test]
fn hold_uses_nested_checkout_under_a_registered_project() {
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let parent = root.path().join("parent");
    let checkout = parent.join("child");
    let subdir = checkout.join("src");
    std::fs::create_dir(&home).unwrap();
    std::fs::create_dir_all(checkout.join(".git")).unwrap();
    std::fs::create_dir(&subdir).unwrap();
    std::fs::write(parent.join("top.txt"), "").unwrap();
    std::fs::write(subdir.join("inner.txt"), "").unwrap();

    let joined = join(&home, &parent, "worker");
    let credential = joined["credential_path"].as_str().unwrap();
    let actor = |cwd: &Path| {
        let mut command = command(&home, cwd);
        command.env("ANOTHER_CREDENTIAL", credential);
        command
    };
    json(actor(&parent), &["hold", "top.txt"]);
    let held = json(actor(&subdir), &["hold", "inner.txt"]);
    assert_eq!(held["granted"][0]["pattern"], "src/inner.txt");
    let released = json(actor(&subdir), &["hold", "release", "inner.txt"]);
    assert_eq!(released["released"][0], held["granted"][0]["hold_id"]);
}

fn hook(home: &Path, cwd: &Path, client: &str, session: &str, event: &str, native_event: &str) {
    let mut cmd = command(home, cwd);
    if event == "session-start" {
        cmd.env(
            "ANOTHER_JOIN_GRANT_FILE",
            another::join_grants::issue(home, client, 600).unwrap(),
        );
    }
    let mut callback = cmd
        .args(["hook", "run", event, "--client", client])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    serde_json::to_writer(
        callback.stdin.as_mut().unwrap(),
        &serde_json::json!({
            "session_id": session,
            "cwd": cwd,
            "hook_event_name": native_event,
        }),
    )
    .unwrap();
    callback.stdin.take().unwrap().flush().unwrap();
    assert!(callback.wait().unwrap().success());
}

#[test]
fn native_hook_record_authenticates_only_its_session() {
    let root = tempfile::tempdir().unwrap();
    let temp = root.path();
    let home = temp.join("home");
    std::fs::create_dir(&home).unwrap();
    let codex_id = "native-codex-fixture";
    let claude_id = "native-claude-fixture";
    hook(
        &home,
        temp,
        "codex",
        codex_id,
        "session-start",
        "SessionStart",
    );
    hook(
        &home,
        temp,
        "claude",
        claude_id,
        "session-start",
        "SessionStart",
    );

    let native = |variable: &str, session: &str| {
        let mut command = command(&home, temp);
        command.env(variable, session);
        command
    };
    let codex = || native("CODEX_THREAD_ID", codex_id);
    let claude = || native("CLAUDE_CODE_SESSION_ID", claude_id);
    let key = serde_json::json!(["codex", codex_id, null]).to_string();
    let status = json(command(&home, temp), &["status"]);
    let codex_name = status["actors"]
        .as_array()
        .unwrap()
        .iter()
        .find(|actor| actor["native_key"] == key)
        .and_then(|actor| actor["name"].as_str())
        .unwrap();

    assert!(execute(codex(), &["heartbeat"]).status.success());
    assert_eq!(
        json(codex(), &["inbox", "--new"]),
        serde_json::json!({"messages":[]})
    );
    let sent = json(claude(), &["send", codex_name, "Native mail"]);
    let id = sent["message_id"].as_str().unwrap();
    let record = home.join("adapters/v1/codex").join(format!(
        "{}.json",
        another_core::crypto::sha256_hex(key.as_bytes())
    ));
    let mut carried = command(&home, temp);
    carried.env("ANOTHER_CREDENTIAL", record);
    assert_eq!(json(carried, &["inbox", "--new"])["messages"][0]["id"], id);
    assert_eq!(json(codex(), &["reply", id, "Received"])["reply_to"], id);
    assert_eq!(json(codex(), &["ack", id])["updated"][0], id);
    assert_eq!(
        json(codex(), &["hold", "native.txt"])["granted"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        json(codex(), &["hold", "release", "native.txt"])["released"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let rejected = execute(native("CODEX_THREAD_ID", "another-thread"), &["inbox"]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("NO_ACTOR"));
    let mut ambiguous = codex();
    ambiguous.env("CLAUDE_CODE_SESSION_ID", claude_id);
    let rejected = execute(ambiguous, &["inbox"]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("NO_ACTOR"));
    hook(&home, temp, "codex", codex_id, "session-end", "SessionEnd");
    let closed = execute(codex(), &["inbox"]);
    assert!(!closed.status.success());
    assert!(String::from_utf8_lossy(&closed.stderr).contains("CLOSED_SESSION"));
}
