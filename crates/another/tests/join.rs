#![cfg(unix)]

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use another_core::{Store, DB_FILE};
use serde_json::{json, Value};

fn another(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_another"));
    command
        .arg("--home")
        .arg(home)
        .env_remove("ANOTHER_AGENT")
        .env_remove("ANOTHER_CREDENTIAL")
        .env_remove("ANOTHER_JOIN_GRANT_FILE")
        .env_remove("ANOTHER_JOIN_STALE_SECONDS")
        .env_remove("ANOTHER_JOIN_HUNG_SECONDS");
    command
}

#[test]
fn cli_join_refuses_without_an_owner_issued_grant() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = Store::open(home).unwrap();
    let output = another(home)
        .args(["join", "--name", "worker"])
        .output()
        .unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8_lossy(&output.stderr);
    assert!(error.contains("grant"), "{error}");
    assert!(store.joined_actors().unwrap().is_empty());
}

#[test]
fn cli_join_uses_one_actor_for_mail_holds_queue_status_and_leave() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = Store::open(home).unwrap();
    store
        .ensure_project("owner", home.to_str().unwrap())
        .unwrap();
    assert!(store.joined_actors().unwrap().is_empty());
    let grant = another::join_grants::issue(home, "worker", 600).unwrap();
    let output = another(home)
        .args([
            "join",
            "--name",
            "worker",
            "--away-after",
            "5",
            "--grant-file",
        ])
        .arg(grant)
        .output()
        .unwrap();
    assert!(output.status.success());
    let instruction = String::from_utf8(output.stdout).unwrap();
    assert_eq!(instruction.lines().count(), 1);
    assert!(instruction.contains("Use ANOTHER_HOME="));
    let actor = store.joined_actors().unwrap().remove(0);
    let path = home.join(format!("joined-{}.json", actor.actor_id));
    assert!(instruction.contains(path.to_str().unwrap()));
    assert_eq!(
        std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );

    let db = rusqlite::Connection::open(home.join(DB_FILE)).unwrap();
    let age = || {
        db.execute(
            "UPDATE contract_actors SET last_actor_activity_at = ?2 WHERE actor_id = ?1",
            rusqlite::params![actor.actor_id, another_core::now_ms() - 86_500_000],
        )
        .unwrap();
        assert_eq!(store.joined_actors().unwrap()[0].presence, "away");
    };
    let board = || {
        let output = another(home).args(["--json", "board"]).output().unwrap();
        assert!(output.status.success());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    age();
    assert_eq!(board()["agents"][0]["presence"], "away");
    let call = |id: &str, operation: Value| {
        age();
        let mut child = another(home)
            .env("ANOTHER_CREDENTIAL", &path)
            .args(["adapter", "call"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut input = child.stdin.take().unwrap();
        writeln!(
            input,
            "{}",
            json!({"major":1,"minor":0,"request_id":id,"operation":operation})
        )
        .unwrap();
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert!(output.status.success());
        assert_eq!(store.joined_actors().unwrap()[0].presence, "live");
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    call(
        "send",
        json!({"op":"send","to":actor.name,"subject":"test","body":"mail"}),
    );
    let inbox = call("inbox", json!({"op":"inbox"}));
    let id = &inbox["messages"][0]["message_id"];
    assert!(id.is_string());
    call("ack", json!({"op":"acknowledge","message_id":id}));
    call(
        "hold",
        json!({"op":"hold","project":home,"paths":[home.join("test.txt")]}),
    );
    call("holds", json!({"op":"holds"}));
    call("queue", json!({"op":"ready"}));
    call("status", json!({"op":"status","status":"reviewing"}));
    call("status-view", json!({"op":"status_view"}));
    assert_eq!(board()["agents"][0]["status"], "reviewing");

    age();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(!another(home)
        .env("ANOTHER_CREDENTIAL", &path)
        .arg("heartbeat")
        .output()
        .unwrap()
        .status
        .success());
    assert!(store.joined_actors().unwrap()[0].away);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let before = store.events(100).unwrap().len();
    assert!(another(home)
        .env("ANOTHER_CREDENTIAL", &path)
        .arg("heartbeat")
        .output()
        .unwrap()
        .status
        .success());
    let after = store.events(100).unwrap();
    assert!(after.len() == before || after.len() == before + 1);
    if after.len() == before + 1 {
        assert_eq!(after.last().unwrap().kind, "agent.presence");
    }
    assert_eq!(board()["agents"][0]["presence"], "live");
    assert!(!another(home)
        .args(["remove-joined", &actor.name])
        .output()
        .unwrap()
        .status
        .success());
    assert!(another(home)
        .env("ANOTHER_CREDENTIAL", &path)
        .arg("leave")
        .output()
        .unwrap()
        .status
        .success());
    assert!(board()["agents"].as_array().unwrap().is_empty());
    assert!(!path.exists());
}
