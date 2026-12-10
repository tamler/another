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
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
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
    let alice = json(plain(), &["join", "--name", "alice"]);
    let bob = json(plain(), &["join", "--name", "bob"]);
    let carol = json(plain(), &["join", "--name", "carol"]);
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

    let hold = json(as_actor(&alice), &["hold", "example[1].txt"]);
    assert_eq!(hold["granted"].as_array().unwrap().len(), 1);
    let blocked = execute(as_actor(&bob), &["hold", "example[1].txt", "--json"]);
    assert_eq!(blocked.status.code(), Some(3));
    assert_eq!(
        json(as_actor(&bob), &["hold", "release", "example[1].txt"])["released"],
        serde_json::json!([])
    );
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
fn native_hook_record_authenticates_only_its_session() {
    let root = tempfile::tempdir().unwrap();
    let temp = root.path();
    let home = temp.join("home");
    std::fs::create_dir(&home).unwrap();
    let mut start = command(&home, temp)
        .args(["hook", "run", "session-start", "--client", "codex"])
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    serde_json::to_writer(
        start.stdin.as_mut().unwrap(),
        &serde_json::json!({
            "session_id": "native-cli-fixture",
            "cwd": temp,
            "hook_event_name": "SessionStart",
            "source": "startup",
        }),
    )
    .unwrap();
    start.stdin.take().unwrap().flush().unwrap();
    assert!(start.wait().unwrap().success());

    let native = |session: &str| {
        let mut command = command(&home, temp);
        command.env("CODEX_THREAD_ID", session);
        command
    };
    assert!(execute(native("native-cli-fixture"), &["heartbeat"])
        .status
        .success());
    assert_eq!(
        json(native("native-cli-fixture"), &["inbox", "--new"]),
        serde_json::json!({"messages":[]})
    );
    let rejected = execute(native("another-thread"), &["inbox"]);
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("NO_ACTOR"));
}
