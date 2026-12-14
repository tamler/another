use std::io::{BufRead, BufReader, Write};
use std::path::Path;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use another_core::{
    AdmitItem, Program, ProposeItem, QueueCaller, QueueFilter, QueueKind, QueueState,
    RegisterAgent, SendMessage, Store,
};
use serde_json::{json, Value};

struct AdapterProcess {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl AdapterProcess {
    fn start(home: &Path, label: &str) -> Self {
        let grant = another::join_grants::issue(home, label, 600).expect("issue test join grant");
        let mut child = Command::new(env!("CARGO_BIN_EXE_another"))
            .arg("--home")
            .arg(home)
            .args(["adapter", "stdio", "--label", label])
            .env("ANOTHER_JOIN_GRANT_FILE", grant)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("start stdio adapter");
        let input = child.stdin.take().expect("adapter stdin");
        let output = BufReader::new(child.stdout.take().expect("adapter stdout"));
        Self {
            child,
            input: Some(input),
            output,
        }
    }

    fn read_value(&mut self) -> Value {
        let mut line = String::new();
        self.output
            .read_line(&mut line)
            .expect("read adapter response");
        assert!(!line.is_empty(), "adapter closed stdout");
        serde_json::from_str(&line).expect("adapter emitted NDJSON")
    }

    fn request(&mut self, request: Value) -> Value {
        let input = self.input.as_mut().expect("adapter is running");
        serde_json::to_writer(&mut *input, &request).expect("write request JSON");
        input.write_all(b"\n").expect("terminate request line");
        input.flush().expect("flush request");
        self.read_value()
    }

    fn close_stdin(&mut self) {
        drop(self.input.take());
    }

    fn wait(&mut self) -> std::process::ExitStatus {
        self.child.wait().expect("wait for adapter")
    }
}

impl Drop for AdapterProcess {
    fn drop(&mut self) {
        self.close_stdin();
        let _ = self.child.wait();
    }
}

fn request(id: &str, op: Value) -> Value {
    json!({
        "major": 1,
        "minor": 0,
        "request_id": id,
        "operation": op,
    })
}

fn ready_item(store: &Store, title: &str) -> String {
    let proposed = store
        .queue_propose(
            &QueueCaller::Owner,
            ProposeItem {
                title: title.into(),
                body: "synthetic adapter test".into(),
                scope: Some("M1".into()),
                done_when: Some("the test completes".into()),
                kind: QueueKind::Work,
            },
        )
        .unwrap();
    store
        .queue_admit(&QueueCaller::Owner, &proposed.label, AdmitItem::default())
        .unwrap()
        .label
}

fn project(value: &Value) -> &Value {
    &value["result"]["result"]["projection"]
}

#[test]
fn a_portable_adapter_reports_heartbeat_status_and_progress() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("another");
    let _store = Store::open(&home).unwrap();
    let mut adapter = AdapterProcess::start(&home, "plain-shell");
    let hello = adapter.read_value();
    let capabilities = hello["capabilities"].as_array().unwrap();
    let store = Store::open(&home).unwrap();
    let agent_id = hello["actor"]["id"].as_str().unwrap();
    let present = || {
        store
            .agents()
            .unwrap()
            .into_iter()
            .find(|agent| agent.agent_id == agent_id)
            .unwrap()
    };
    assert!(present().presence_pid.is_some());
    let presence_events = || {
        store
            .events(100)
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "agent.presence")
            .count()
    };
    assert_eq!(presence_events(), 1);
    for (id, operation) in [
        ("beat-1", json!({"op":"heartbeat"})),
        (
            "status-1",
            json!({"op":"status","status":"Reviewing the checkout"}),
        ),
        ("work-1", json!({"op":"work","work":"Review the change"})),
        ("progress-1", json!({"op":"progress"})),
        ("work-clear", json!({"op":"work","work":null})),
    ] {
        assert!(capabilities.contains(&operation["op"]), "{id}");
        let reply = adapter.request(request(id, operation));
        assert_eq!(reply["ok"], true, "{reply}");
    }
    assert_eq!(presence_events(), 1);
    adapter.close_stdin();
    assert!(adapter.wait().success());
}

#[test]
fn two_processes_exchange_private_actor_messages_and_replay_writes() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("another");
    let store = Store::open(&home).unwrap();
    let mut claude = AdapterProcess::start(&home, "claude");
    let claude_hello = claude.read_value();
    let mut codex = AdapterProcess::start(&home, "codex");
    let codex_hello = codex.read_value();

    assert_eq!(claude_hello["protocol"], "another.adapter-stdio/1");
    assert!(claude_hello["actor"]["name"]
        .as_str()
        .unwrap()
        .starts_with("claude@"));
    assert!(codex_hello["actor"]["name"]
        .as_str()
        .unwrap()
        .starts_with("codex@"));
    assert_ne!(claude_hello["actor"]["id"], codex_hello["actor"]["id"]);
    for response in [&claude_hello, &codex_hello] {
        let text = response.to_string();
        assert!(!text.contains("secret"));
        assert!(!text.contains("proof"));
    }

    let before_reads = store.events(100_000).unwrap().len();
    for index in 0..70 {
        let inbox = claude.request(request(
            &format!("read-claude-{index}"),
            json!({"op":"inbox"}),
        ));
        assert_eq!(inbox["ok"], true);
    }
    let inbox = claude.request(request("read-claude-final", json!({"op":"inbox"})));
    assert_eq!(inbox["ok"], true);
    let ready = claude.request(request("read-ready-1", json!({"op":"ready"})));
    assert_eq!(ready["ok"], true);
    assert_eq!(store.events(100_000).unwrap().len(), before_reads);

    let send_to_codex = request(
        "send-claude-1",
        json!({
            "op":"send",
            "to":codex_hello["actor"]["name"],
            "subject":"synthetic handoff",
            "body":"hello codex",
        }),
    );
    let sent = claude.request(send_to_codex.clone());
    assert_eq!(sent["ok"], true, "{sent}");
    let message_id = project(&sent)["message_id"].clone();
    let replayed = claude.request(send_to_codex);
    assert_eq!(project(&replayed)["message_id"], message_id);
    let codex_inbox = codex.request(request("inbox-codex-1", json!({"op":"inbox"})));
    let received = codex_inbox["result"]["messages"].as_array().unwrap();
    assert_eq!(received.len(), 1);
    assert_eq!(received[0]["message_id"], message_id);
    assert_eq!(received[0]["from"], claude_hello["actor"]["name"]);
    assert_eq!(received[0]["body"], "hello codex");

    let reverse_send = codex.request(request(
        "send-codex-1",
        json!({
            "op":"send",
            "to":claude_hello["actor"]["name"],
            "subject":"synthetic reply",
            "body":"hello claude",
        }),
    ));
    assert_eq!(reverse_send["ok"], true, "{reverse_send}");
    let claude_inbox = claude.request(request("inbox-claude-2", json!({"op":"inbox"})));
    let replies = claude_inbox["result"]["messages"].as_array().unwrap();
    assert_eq!(replies.len(), 1);
    assert_eq!(
        replies[0]["message_id"],
        project(&reverse_send)["message_id"]
    );
    assert_eq!(replies[0]["from"], codex_hello["actor"]["name"]);
    assert_eq!(replies[0]["body"], "hello claude");
    let codex_after_reply = codex.request(request("inbox-codex-2", json!({"op":"inbox"})));
    assert_eq!(
        codex_after_reply["result"]["messages"],
        codex_inbox["result"]["messages"]
    );

    let wrong_recipient = claude.request(request(
        "send-guess-1",
        json!({"op":"send","to":"codex","subject":"guess","body":"must refuse"}),
    ));
    assert_eq!(wrong_recipient["ok"], false);
    assert!(wrong_recipient["error"]["message"]
        .as_str()
        .unwrap()
        .contains("exact canonical actor name"));

    for response in [&sent, &replayed, &codex_inbox, &reverse_send, &claude_inbox] {
        let text = response.to_string();
        assert!(!text.contains("secret"));
        assert!(!text.contains("proof"));
    }

    claude.close_stdin();
    codex.close_stdin();
    assert!(claude.wait().success());
    assert!(codex.wait().success());

    let mut reviewer = AdapterProcess::start(&home, "reviewer");
    let reviewer_hello = reviewer.read_value();
    let stale_recipient = reviewer.request(request(
        "send-to-closed-1",
        json!({
            "op":"send",
            "to":codex_hello["actor"]["name"],
            "subject":"closed target",
            "body":"must be refused",
        }),
    ));
    assert_eq!(stale_recipient["ok"], false);
    assert!(stale_recipient["error"]["message"]
        .as_str()
        .unwrap()
        .contains("destination actor is closed"));
    reviewer.close_stdin();
    assert!(reviewer.wait().success());
    assert!(!reviewer_hello["actor"]["id"].as_str().unwrap().is_empty());
}

#[test]
fn explicit_inbox_acknowledgement_is_proof_bound_and_replayable() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("another");
    let store = Store::open(&home).unwrap();
    let mut recipient = AdapterProcess::start(&home, "ack-recipient");
    let hello = recipient.read_value();
    assert_eq!(hello["major"], 1);
    assert_eq!(hello["minor"], 0);
    assert!(hello["capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .any(|capability| capability == "acknowledge"));

    let repair = Store::open(&home).unwrap().unguarded_repair();
    repair
        .register_agent(RegisterAgent {
            name: "synthetic-ack-sender".into(),
            program: Program::Claude,
            project: None,
            model: None,
            description: None,
        })
        .unwrap();
    let message = repair
        .send_message(SendMessage {
            from: "synthetic-ack-sender".into(),
            to: vec![hello["actor"]["name"].as_str().unwrap().into()],
            subject: "synthetic acknowledgement".into(),
            body: "private synthetic acknowledgement body".into(),
            ack_required: true,
            ..Default::default()
        })
        .unwrap();

    let first_read = recipient.request(request(
        "ack-inbox-before",
        json!({"op":"inbox","limit":10,"unread_only":true}),
    ));
    let repeated_read = recipient.request(request(
        "ack-inbox-repeat",
        json!({"op":"inbox","limit":10,"unread_only":true}),
    ));
    assert_eq!(first_read["ok"], true, "{first_read}");
    assert_eq!(repeated_read["ok"], true, "{repeated_read}");
    for inbox in [&first_read, &repeated_read] {
        let item = &inbox["result"]["messages"][0];
        assert_eq!(item["message_id"], message.message_id);
        assert_eq!(item["body"], "private synthetic acknowledgement body");
        assert!(item["read_at"].is_null());
        assert!(item["acked_at"].is_null());
    }

    let acknowledgement = request(
        "ack-message-once",
        json!({"op":"acknowledge","message_id":message.message_id}),
    );
    let acknowledged = recipient.request(acknowledgement.clone());
    let replayed = recipient.request(acknowledgement);
    assert_eq!(acknowledged["ok"], true, "{acknowledged}");
    assert_eq!(replayed["ok"], true, "{replayed}");
    assert_eq!(
        acknowledged["result"]["result"]["projection"], replayed["result"]["result"]["projection"],
        "an identical request id returns its stored acknowledgement receipt"
    );

    let ack_events = || {
        store
            .events(500)
            .unwrap()
            .into_iter()
            .filter(|event| event.kind == "delivery.acked")
            .count()
    };
    assert_eq!(ack_events(), 1);
    let after_ack = recipient.request(request(
        "ack-inbox-after",
        json!({"op":"inbox","limit":10,"unread_only":false}),
    ));
    assert_eq!(after_ack["ok"], true, "{after_ack}");
    let item = &after_ack["result"]["messages"][0];
    assert_eq!(item["message_id"], message.message_id);
    assert!(item["read_at"].is_string());
    assert!(item["acked_at"].is_string());
    assert_eq!(ack_events(), 1);

    recipient.close_stdin();
    assert!(recipient.wait().success());
}

#[test]
fn oversized_inbox_returns_recoverable_error_and_keeps_actor_open() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("another");
    let store = Store::open(&home).unwrap();
    let mut recipient = AdapterProcess::start(&home, "largeinbox");
    let hello = recipient.read_value();
    let repair = Store::open(&home).unwrap().unguarded_repair();
    repair
        .register_agent(RegisterAgent {
            name: "synthetic-sender".into(),
            program: Program::Claude,
            project: None,
            model: None,
            description: None,
        })
        .unwrap();
    let body = "x".repeat(256 * 1024);
    for index in 0..10 {
        repair
            .send_message(SendMessage {
                from: "synthetic-sender".into(),
                to: vec![hello["actor"]["name"].as_str().unwrap().into()],
                subject: format!("synthetic large message {index}"),
                body: body.clone(),
                ..Default::default()
            })
            .unwrap();
    }

    let large = recipient.request(request("inbox-large-1", json!({"op":"inbox","limit":10})));
    assert_eq!(
        large["ok"], false,
        "oversized read should return a bounded refusal"
    );
    assert_eq!(large["error"]["code"], "response_too_large");
    assert!(large["error"]["message"]
        .as_str()
        .unwrap()
        .contains("Retry the same read with a smaller limit"));

    let small = recipient.request(request("inbox-small-1", json!({"op":"inbox","limit":1})));
    assert_eq!(small["ok"], true, "same actor should accept the next poll");
    assert_eq!(small["result"]["messages"].as_array().unwrap().len(), 1);
    assert_eq!(
        small["result"]["messages"][0]["body"]
            .as_str()
            .unwrap()
            .len(),
        256 * 1024
    );
    assert!(store
        .contract_actors()
        .unwrap()
        .iter()
        .any(|actor| actor.actor_id == hello["actor"]["id"] && actor.closed_at.is_none()));
    recipient.close_stdin();
    assert!(recipient.wait().success());
}

#[test]
fn queue_claim_renew_done_release_and_eof_close_are_generation_bound() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("another");
    let store = Store::open(&home).unwrap();
    let first = ready_item(&store, "synthetic first item");
    let mut codex = AdapterProcess::start(&home, "codex");
    let hello = codex.read_value();

    let listed = codex.request(request("ready-1", json!({"op":"ready"})));
    assert!(listed["result"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["label"] == first && item["state"] == "ready"));
    let next = codex.request(request("next-1", json!({"op":"next","ttl_seconds":120})));
    assert_eq!(next["ok"], true, "{next}");
    assert_eq!(project(&next)["claimed"]["label"], first);
    let lease = next["result"]["result"]["leases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|lease| lease["subject_kind"] == "queue")
        .unwrap();
    let exact = json!({
        "lease_id":lease["lease_id"],
        "generation":lease["generation"],
    });
    let renewed = codex.request(request("renew-1", json!({"op":"renew","lease":exact})));
    assert_eq!(renewed["ok"], true, "{renewed}");
    let released = codex.request(request("release-1", json!({"op":"release","lease":exact})));
    assert_eq!(released["ok"], true, "{released}");
    let ready_again = codex.request(request("ready-2", json!({"op":"ready"})));
    assert!(ready_again["result"]
        .as_array()
        .unwrap()
        .iter()
        .any(|item| item["label"] == first && item["state"] == "ready"));

    let next_again = codex.request(request("next-2", json!({"op":"next"})));
    assert_eq!(next_again["ok"], true, "{next_again}");
    let lease = next_again["result"]["result"]["leases"]
        .as_array()
        .unwrap()
        .iter()
        .find(|lease| lease["subject_kind"] == "queue")
        .unwrap();
    let done = codex.request(request(
        "done-1",
        json!({
            "op":"done",
            "item":first,
            "summary":"synthetic task complete",
            "commit":"0123456789abcdef0123456789abcdef01234567",
            "lease":{"lease_id":lease["lease_id"],"generation":lease["generation"]},
        }),
    ));
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(project(&done)["state"], "done");
    assert!(!hello["actor"]["id"].as_str().unwrap().is_empty());

    let second = ready_item(&store, "synthetic eof item");
    let final_claim = codex.request(request("next-3", json!({"op":"next"})));
    assert_eq!(project(&final_claim)["claimed"]["label"], second);
    codex.close_stdin();
    assert!(codex.wait().success());
    let closed = store
        .contract_actors()
        .unwrap()
        .into_iter()
        .find(|actor| actor.actor_id == hello["actor"]["id"])
        .unwrap();
    assert!(closed.closed_at.is_some());
    let ready = store
        .queue_list(QueueFilter {
            state: Some(QueueState::Ready),
            limit: 0,
            ..Default::default()
        })
        .unwrap();
    assert!(ready.iter().any(|item| item.label == second));
}

#[test]
fn oversized_protocol_input_closes_the_actor() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("another");
    let store = Store::open(&home).unwrap();
    let mut adapter = AdapterProcess::start(&home, "bounded");
    let hello = adapter.read_value();
    let input = adapter.input.as_mut().unwrap();
    input
        .write_all(&vec![b'x'; 64 * 1024 + 1])
        .expect("write oversized request");
    input.flush().unwrap();
    adapter.close_stdin();
    assert!(!adapter.wait().success());
    let actor = store
        .contract_actors()
        .unwrap()
        .into_iter()
        .find(|actor| actor.actor_id == hello["actor"]["id"])
        .unwrap();
    assert!(actor.closed_at.is_some());
}
