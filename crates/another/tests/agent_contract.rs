use std::io::Write;
use std::process::{Command, Stdio};

use another_core::{
    AgentEnvelope, AgentOperation, CheckoutRight, Clock, RegisteredActor, Store, SubjectKind,
    DB_FILE,
};
use rusqlite::Connection;
use serde_json::{json, Value};

fn event(home: &std::path::Path, request: &AgentEnvelope) -> (bool, Value) {
    let (success, stdout, stderr) = event_json(home, serde_json::to_value(request).unwrap());
    assert!(stderr.is_empty(), "adapter event wrote unexpected stderr");
    (
        success,
        serde_json::from_slice(&stdout).unwrap_or_else(|error| {
            panic!(
                "adapter event returned invalid JSON at line {}, column {}",
                error.line(),
                error.column()
            )
        }),
    )
}

fn event_json(home: &std::path::Path, request: Value) -> (bool, Vec<u8>, Vec<u8>) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_another"));
    if request["operation"]["operation"] == "register" {
        let label = request["operation"]["label"].as_str().unwrap();
        command.env(
            "ANOTHER_JOIN_GRANT_FILE",
            another::join_grants::issue(home, label, 600).unwrap(),
        );
    }
    let mut child = command
        .args(["--json", "adapter", "event"])
        .env("ANOTHER_HOME", home)
        .current_dir(home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let raw = serde_json::to_vec(&request).unwrap();
    child.stdin.take().unwrap().write_all(&raw).unwrap();
    let output = child.wait_with_output().unwrap();
    (output.status.success(), output.stdout, output.stderr)
}

fn inbox_request(request_id: &str, actor: &another_core::ActorProof) -> Value {
    json!({
        "major": 1,
        "minor": 0,
        "request_id": request_id,
        "required_features": ["mail_inbox"],
        "operation": {"operation": "inbox", "actor": actor}
    })
}

#[test]
fn private_host_inbox_is_actor_scoped_readable_until_ack_and_revocable() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_with_clock(dir.path(), Clock::System).unwrap();
    let grant = store.enroll_participant().unwrap();
    let parent = store.register_actor(&grant, "root", "codex", None).unwrap();
    let child_a = store
        .register_actor(&grant, "child-a", "child-a", Some(&parent.proof))
        .unwrap();
    let child_b = store
        .register_actor(&grant, "child-b", "child-b", Some(&parent.proof))
        .unwrap();
    let sender = store
        .register_actor(&grant, "sender", "claude", None)
        .unwrap();
    for actor in [&parent, &child_a, &child_b, &sender] {
        another::join_grants::approve_actor(&store, &actor.actor.actor_id).unwrap();
    }

    let call = |request: Value| {
        let (ok, stdout, stderr) = event_json(dir.path(), request);
        assert!(stderr.is_empty(), "private event wrote to stderr");
        (ok, serde_json::from_slice::<Value>(&stdout).unwrap())
    };
    let poll =
        |request_id: &str, proof: &another_core::ActorProof| call(inbox_request(request_id, proof));
    let send = |to: &str, subject: &str, body: &str, request_id: &str| {
        call(json!({
            "major": 1, "minor": 0, "request_id": request_id,
            "required_features": ["mail_ack"],
            "operation": {
                "operation": "compatibility", "actor": sender.proof,
                "action": {
                    "action": "send", "to": [to], "subject": subject,
                    "body": body, "create_request": false, "due_in_seconds": null
                }
            }
        }))
    };
    let (ok, sent_a) = send(&child_a.actor.name, "A only", "body A secret", "send-a");
    assert!(ok, "private send failed");
    let id_a = sent_a["result"]["projection"]["message_id"]
        .as_str()
        .unwrap();
    let (ok, sent_b) = send(&child_b.actor.name, "B only", "body B secret", "send-b");
    assert!(ok, "private send failed");
    let id_b = sent_b["result"]["projection"]["message_id"]
        .as_str()
        .unwrap();

    let (ok, probe) = call(json!({
        "major": 1, "minor": 0, "request_id": "feature-probe",
        "required_features": ["mail_inbox"], "operation": {"operation": "status"}
    }));
    assert!(ok);
    assert!(probe["result"]["actors"].is_array());

    let request_id = "same-inbox-request";
    let (ok, page) = poll(request_id, &child_a.proof);
    assert!(ok);
    assert_eq!(page["result"]["unread"], 1);
    assert_eq!(page["result"]["message"]["message_id"], id_a);
    assert_eq!(page["result"]["message"]["body"], "body A secret");
    assert!(!page.to_string().contains("body B secret"));
    let (ok, repeated) = poll(request_id, &child_a.proof);
    assert!(ok);
    assert_eq!(repeated["result"]["unread"], 1);

    let (ok, sent_a2) = send(&child_a.actor.name, "A newer", "body A newer", "send-a2");
    assert!(ok, "private send failed");
    let id_a2 = sent_a2["result"]["projection"]["message_id"]
        .as_str()
        .unwrap();
    let (ok, newest) = poll(request_id, &child_a.proof);
    assert!(ok);
    assert_eq!(newest["result"]["unread"], 2);
    assert_eq!(newest["result"]["message"]["message_id"], id_a2);

    let (ok, _) = call(json!({
        "major": 1, "minor": 0, "request_id": "ack-a",
        "required_features": ["mail_ack"],
        "operation": {
            "operation": "compatibility", "actor": child_a.proof,
            "action": {"action": "acknowledge", "message_id": id_a2}
        }
    }));
    assert!(ok, "private acknowledge failed");
    let (ok, after_ack) = poll(request_id, &child_a.proof);
    assert!(ok);
    assert_eq!(after_ack["result"]["unread"], 1);
    assert_eq!(after_ack["result"]["message"]["message_id"], id_a);
    let (ok, _) = call(json!({
        "major": 1, "minor": 0, "request_id": "ack-a-old",
        "required_features": ["mail_ack"],
        "operation": {
            "operation": "compatibility", "actor": child_a.proof,
            "action": {"action": "acknowledge", "message_id": id_a}
        }
    }));
    assert!(ok, "private acknowledge failed");
    let (ok, empty) = poll(request_id, &child_a.proof);
    assert!(ok);
    assert_eq!(empty["result"]["unread"], 0);
    assert!(empty["result"]["message"].is_null());

    let (ok, page_b) = poll("child-b-inbox", &child_b.proof);
    assert!(ok);
    assert_eq!(page_b["result"]["message"]["message_id"], id_b);
    assert_eq!(page_b["result"]["message"]["body"], "body B secret");
    assert!(!page_b.to_string().contains("body A secret"));
    let (ok, page_parent) = poll("parent-inbox", &parent.proof);
    assert!(ok);
    assert_eq!(page_parent["result"]["unread"], 0);

    let mut forged = child_a.proof.clone();
    forged.secret = child_b.proof.secret.clone();
    let (ok, denied) = poll("forged-child", &forged);
    assert!(!ok);
    assert!(!denied.to_string().contains("body B secret"));
    assert!(!denied.to_string().contains(&forged.secret));
    let (ok, malformed, stderr) = event_json(
        dir.path(),
        json!({
            "major": 1, "minor": 0, "request_id": "malformed-proof",
            "required_features": ["mail_inbox"],
            "operation": {"operation": child_a.proof.secret, "actor": child_a.proof}
        }),
    );
    assert!(!ok);
    assert!(!String::from_utf8_lossy(&malformed).contains(&child_a.proof.secret));
    assert!(!String::from_utf8_lossy(&stderr).contains(&child_a.proof.secret));

    store
        .end_actor_session(&parent.proof, "close-parent")
        .unwrap();
    let (ok, closed) = poll("closed-child", &child_b.proof);
    assert!(!ok);
    assert!(!closed.to_string().contains("body B secret"));
}

#[test]
fn private_stdin_registration_checkout_and_public_status() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open_with_clock(dir.path(), Clock::System).unwrap();
    let participant = store.enroll_participant().unwrap();
    let mut request = AgentEnvelope {
        major: 1,
        minor: 0,
        request_id: "register".into(),
        required_features: vec!["leases".into()],
        presence: None,
        operation: AgentOperation::Register {
            participant,
            native_key: "native-root".into(),
            label: "codex".into(),
            parent: None,
        },
    };
    let (success, response) = event(dir.path(), &request);
    assert!(success);
    let registered: RegisteredActor = serde_json::from_value(response["result"].clone()).unwrap();
    request.request_id = "checkout".into();
    request.operation = AgentOperation::Checkout {
        actor: registered.proof.clone(),
        checkout: CheckoutRight {
            subject_kind: SubjectKind::File,
            subject_key: "canonical-checkout/A".into(),
            ttl_seconds: None,
        },
    };
    let (success, first) = event(dir.path(), &request);
    assert!(success);
    assert_eq!(first["result"]["ttl_seconds"], 120);
    let (success, retry) = event(dir.path(), &request);
    assert!(success);
    assert_eq!(first["result"], retry["result"]);
    let before = store.events(500).unwrap().len();
    let status = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["adapter", "status"])
        .env("ANOTHER_HOME", dir.path())
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(status.status.success());
    let status = String::from_utf8(status.stdout).unwrap();
    assert!(!status.contains(&registered.proof.secret));
    assert!(!status.contains("proof_hash"));
    assert_eq!(store.events(500).unwrap().len(), before);
    request.major = 2;
    let (success, response) = event(dir.path(), &request);
    assert!(!success);
    assert!(response["error"]["message"]
        .as_str()
        .unwrap()
        .contains("INCOMPATIBLE_VERSION"));
    assert_eq!(store.events(500).unwrap().len(), before);
}

#[test]
fn legacy_register_without_presence_still_works_after_the_presence_schema_upgrade() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = Store::open_with_clock(home, Clock::System).unwrap();
    let participant = store.enroll_participant().unwrap();
    drop(store);

    let db = Connection::open(home.join(DB_FILE)).unwrap();
    let version: i64 = db
        .pragma_query_value(None, "user_version", |row| row.get(0))
        .unwrap();
    assert!(version > 0, "unexpected schema version {version}");
    db.execute_batch(
        "ALTER TABLE agents DROP COLUMN presence_host;
         ALTER TABLE agents DROP COLUMN presence_pid;
         ALTER TABLE agents DROP COLUMN presence_started;
         ALTER TABLE agents DROP COLUMN last_presence_at;",
    )
    .unwrap();
    db.pragma_update(None, "user_version", version - 1).unwrap();
    drop(db);

    let (success, response, stderr) = event_json(
        home,
        json!({
            "major": 1,
            "minor": 0,
            "request_id": "legacy-register",
            "required_features": ["leases"],
            "operation": {
                "operation": "register",
                "participant": participant,
                "native_key": "native-root",
                "label": "legacy",
                "parent": Value::Null
            }
        }),
    );
    assert!(success, "{}", String::from_utf8_lossy(&stderr));
    let response: Value = serde_json::from_slice(&response).unwrap();
    let registered: RegisteredActor = serde_json::from_value(response["result"].clone()).unwrap();

    let reopened = Store::open(home).unwrap();
    let actor = reopened
        .agents()
        .unwrap()
        .into_iter()
        .find(|agent| agent.agent_id == registered.actor.actor_id)
        .unwrap();
    assert_eq!(actor.presence_host, None);
    assert_eq!(actor.presence_pid, None);
    assert_eq!(actor.presence_started, None);
    assert_eq!(actor.last_presence_at, None);
}

#[test]
fn repository_status_uses_file_evidence_and_is_pure() {
    let dir = tempfile::tempdir().unwrap();
    let inside = dir.path().join("inside");
    let outside = dir.path().join("outside");
    std::fs::create_dir_all(&inside).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    let home = dir.path().join("state");
    let store = Store::open_with_clock(&home, Clock::System).unwrap();
    let grant = store.enroll_participant().unwrap();
    let root = store.register_actor(&grant, "root", "codex", None).unwrap();
    let child = store
        .register_actor(&grant, "child", "child", Some(&root.proof))
        .unwrap();
    let other = store
        .register_actor(&grant, "other", "other", None)
        .unwrap();
    for (actor, path) in [(&child, inside.join("A")), (&other, outside.join("B"))] {
        store
            .begin_actor_edit(
                &actor.proof,
                "edit",
                &[path.to_string_lossy().into_owned()],
                None,
            )
            .unwrap();
    }
    let before = store.events(1000).unwrap().len();
    let out = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["--json", "status", "--repo"])
        .arg(&inside)
        .env("ANOTHER_HOME", &home)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let value: Value = serde_json::from_slice(&out.stdout).unwrap();
    let actors = value["actors"].as_array().unwrap();
    assert_eq!(actors.len(), 2);
    assert!(actors.iter().any(|a| a["actor_id"] == root.actor.actor_id));
    assert!(actors.iter().any(|a| a["actor_id"] == child.actor.actor_id));
    assert_eq!(value["leases"].as_array().unwrap().len(), 1);
    assert_eq!(value["operations"].as_array().unwrap().len(), 1);
    assert!(!String::from_utf8_lossy(&out.stdout).contains(&child.proof.secret));
    assert_eq!(store.events(1000).unwrap().len(), before);
}

#[test]
fn public_status_does_not_create_a_missing_home() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing-home");
    let output = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["--json", "adapter", "status"])
        .env("ANOTHER_HOME", &missing)
        .current_dir(dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(!missing.exists());
}
