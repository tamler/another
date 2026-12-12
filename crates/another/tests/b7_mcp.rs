use another::mcp::AnotherMcp;
use another_core::{
    AdmitItem, Clock, Program, ProposeItem, QueueCaller, QueueKind, QueuePriority, RegisterAgent,
    Store,
};
use rmcp::{
    model::{CallToolRequestParams, ClientConfig},
    ServiceExt,
};
use serde_json::json;
use std::{
    io::{BufRead, BufReader, Write},
    path::Path,
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
};

fn admitted(
    store: &Store,
    title: &str,
    scope: &str,
    kind: QueueKind,
    for_agent: Option<&str>,
) -> String {
    let item = store
        .queue_propose(
            &QueueCaller::Owner,
            ProposeItem {
                title: title.into(),
                body: "private fixture body must not be returned".into(),
                scope: Some(scope.into()),
                done_when: Some("the test completes".into()),
                kind,
            },
        )
        .unwrap();
    store
        .queue_admit(
            &QueueCaller::Owner,
            &item.label,
            AdmitItem {
                priority: Some(QueuePriority::High),
                for_agent: for_agent.map(str::to_owned),
                ..Default::default()
            },
        )
        .unwrap()
        .item_id
}

struct McpProcess {
    child: Child,
    input: Option<ChildStdin>,
    output: BufReader<ChildStdout>,
}

impl McpProcess {
    fn start(home: &Path, extra_args: &[&str]) -> Self {
        let grant = extra_args
            .windows(2)
            .find(|args| args[0] == "--join")
            .map(|args| another::join_grants::issue(home, args[1], 600).unwrap());
        Self::start_with_grant(home, extra_args, grant.as_deref())
    }

    fn start_with_grant(home: &Path, extra_args: &[&str], grant: Option<&Path>) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_another"));
        command
            .arg("--home")
            .arg(home)
            .args(["serve", "--stdio"])
            .args(extra_args)
            .env_remove("ANOTHER_JOIN_GRANT_FILE")
            .stdin(Stdio::piped());
        if let Some(grant) = grant {
            command.env("ANOTHER_JOIN_GRANT_FILE", grant);
        }
        let mut child = command
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        Self {
            input: child.stdin.take(),
            output: BufReader::new(child.stdout.take().unwrap()),
            child,
        }
    }

    fn request(&mut self, id: u32, method: &str, params: serde_json::Value) -> serde_json::Value {
        let input = self.input.as_mut().unwrap();
        serde_json::to_writer(
            &mut *input,
            &json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}),
        )
        .unwrap();
        input.write_all(b"\n").unwrap();
        input.flush().unwrap();
        let mut line = String::new();
        self.output.read_line(&mut line).unwrap();
        assert!(!line.is_empty(), "MCP server closed stdout");
        serde_json::from_str(&line).unwrap()
    }

    fn initialized(&mut self) {
        let input = self.input.as_mut().unwrap();
        serde_json::to_writer(
            &mut *input,
            &json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
        )
        .unwrap();
        input.write_all(b"\n").unwrap();
        input.flush().unwrap();
    }

    fn close(&mut self) {
        drop(self.input.take());
        let _ = self.child.wait();
    }
}

impl Drop for McpProcess {
    fn drop(&mut self) {
        self.close();
    }
}

fn initialize(process: &mut McpProcess) {
    let result = process.request(1, "initialize", json!({"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"another-test","version":"1"}}));
    assert!(result.get("result").is_some(), "{result}");
    process.initialized();
}

#[test]
fn joined_mcp_subscribes_and_consumes_only_its_own_scoped_alerts() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path()).unwrap();
    let mut agent = McpProcess::start(dir.path(), &["--join", "alerts"]);
    initialize(&mut agent);
    let command = |args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_another"))
            .arg("--home")
            .arg(dir.path())
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    command(&["subscribe", "flush"]);
    for (id, scope) in [(2, "all"), (3, "agent:other"), (4, "project:other")] {
        let result = agent.request(id, "tools/call", json!({
            "name":"another_subscribe","arguments":{"label":"denied","events":["queue.proposed"],"scopes":[scope]}
        }));
        assert_eq!(result["result"]["isError"], true, "{result}");
        assert!(result.to_string().contains("may not subscribe"), "{result}");
    }
    let result = agent.request(5, "tools/call", json!({
        "name":"another_subscribe","arguments":{"label":"queue","events":["queue.proposed"],"scopes":["queue:M12"]}
    }));
    assert_ne!(result["result"]["isError"], true, "{result}");
    for scope in ["M10", "M12"] {
        store
            .queue_propose(
                &QueueCaller::Owner,
                ProposeItem {
                    title: "Test alert".into(),
                    scope: Some(scope.into()),
                    ..Default::default()
                },
            )
            .unwrap();
    }
    command(&["subscribe", "flush"]);
    let read = |agent: &mut McpProcess, id| {
        agent.request(id, "tools/call", json!({"name":"another_alerts"}))
    };
    let mut other = McpProcess::start(dir.path(), &["--join", "other"]);
    initialize(&mut other);
    let unrelated = read(&mut other, 2);
    assert!(
        !unrelated.to_string().contains("queue.proposed"),
        "{unrelated}"
    );
    let delivered = read(&mut agent, 6);
    assert_ne!(delivered["result"]["isError"], true, "{delivered}");
    assert!(delivered.to_string().contains("M12"), "{delivered}");
    assert!(!delivered.to_string().contains("M10"), "{delivered}");
    let again = read(&mut agent, 7);
    assert_ne!(again["result"]["isError"], true, "{again}");
    assert!(!again.to_string().contains("queue.proposed"), "{again}");
}

#[tokio::test]
async fn default_mcp_has_two_tools_and_no_name_only_mutation() {
    let store = Store::open_in_memory(Clock::System).unwrap();
    let before = store.events(500).unwrap().len();
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    let server = tokio::spawn(AnotherMcp::new(store.clone()).serve(server_io));
    let client = ClientConfig::default().serve(client_io).await.unwrap();
    let server = server.await.unwrap().unwrap();
    let tools = client.list_all_tools().await.unwrap();
    let mut names: Vec<_> = tools.iter().map(|t| t.name.to_string()).collect();
    names.sort();
    assert_eq!(names, vec!["another_identity", "another_lease"]);
    for name in [
        "hold_paths",
        "send_message",
        "queue_next",
        "another_lease",
        "another_actor_event",
    ] {
        let result = client
            .call_tool(CallToolRequestParams::new(name))
            .await
            .unwrap();
        assert_eq!(result.is_error, Some(true));
        assert!(serde_json::to_string(&result).unwrap().contains("NO_ACTOR"));
    }
    assert_eq!(store.events(500).unwrap().len(), before);
    client.cancel().await.unwrap();
    server.cancel().await.unwrap();
}

#[test]
fn joined_mcp_uses_the_connection_actor_for_heartbeat_and_mail() {
    let dir = tempfile::tempdir().unwrap();
    let mut sender = McpProcess::start(dir.path(), &["--join", "sender"]);
    initialize(&mut sender);
    let mut receiver = McpProcess::start(dir.path(), &["--join", "receiver"]);
    initialize(&mut receiver);

    let tools = sender.request(2, "tools/list", json!({}));
    let mut names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    names.sort();
    assert_eq!(
        names,
        vec![
            "another_actor_event",
            "another_alerts",
            "another_identity",
            "another_subscribe"
        ]
    );

    let identity = |process: &mut McpProcess| {
        let response = process.request(3, "tools/call", json!({"name":"another_identity"}));
        let actor = &response["result"]["structuredContent"]["actor"];
        assert_eq!(actor.as_object().unwrap().len(), 2, "{response}");
        (
            actor["id"].as_str().unwrap().to_owned(),
            actor["name"].as_str().unwrap().to_owned(),
        )
    };
    let (sender_id, sender_name) = identity(&mut sender);
    let (_, receiver_name) = identity(&mut receiver);
    assert_ne!(sender_name, receiver_name);

    let call = |process: &mut McpProcess, id, event| {
        process.request(
            id,
            "tools/call",
            json!({"name":"another_actor_event","arguments":{"event":event}}),
        )
    };
    for (id, event) in [
        (4, json!({"op":"heartbeat"})),
        (5, json!({"op":"status","status":"ready"})),
        (6, json!({"op":"work","work":"joined test"})),
        (7, json!({"op":"progress"})),
    ] {
        let response = call(&mut sender, id, event);
        assert!(response.get("error").is_none(), "{response}");
        assert_ne!(response["result"]["isError"], true, "{response}");
    }
    let send_arguments = json!({
        "request_id":"mail:1",
        "event":{"op":"send","to":receiver_name,"subject":"joined test mail","body":"actor-bound"}
    });
    for id in [8, 10] {
        let response = sender.request(
            id,
            "tools/call",
            json!({"name":"another_actor_event","arguments":send_arguments}),
        );
        assert!(response.get("error").is_none(), "{response}");
        assert_ne!(response["result"]["isError"], true, "{response}");
    }
    let invalid_id = sender.request(
        11,
        "tools/call",
        json!({"name":"another_actor_event","arguments":{"event":{"op":"heartbeat"},"request_id":"contains a space"}}),
    );
    assert_eq!(invalid_id["result"]["isError"], true, "{invalid_id}");
    let spoof = call(
        &mut sender,
        9,
        json!({"op":"heartbeat","actor":receiver_name}),
    );
    assert!(
        spoof.get("error").is_some() || spoof["result"]["isError"] == true,
        "{spoof}"
    );
    let inbox = call(&mut receiver, 4, json!({"op":"inbox"}));
    let structured = &inbox["result"]["structuredContent"];
    assert_eq!(
        structured["messages"].as_array().unwrap().len(),
        1,
        "{inbox}"
    );
    let serialized = structured.to_string();
    assert!(serialized.contains("joined test mail"), "{inbox}");
    assert!(serialized.contains(&sender_name), "{inbox}");

    sender.close();
    receiver.close();
    let store = Store::open(dir.path()).unwrap();
    assert_eq!(store.contract_actor_closed(&sender_id).unwrap(), Some(true));
}

#[cfg(unix)]
#[test]
fn local_mcp_join_creates_a_private_credential_and_eof_leaves() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let grant = another::join_grants::issue(dir.path(), "reviewer", 600).unwrap();
    let mut client = McpProcess::start_with_grant(dir.path(), &[], Some(&grant));
    initialize(&mut client);
    let store = Store::open(dir.path()).unwrap();
    assert!(store.joined_actors().unwrap().is_empty());
    let ping = |client: &mut McpProcess, id| {
        client.request(id, "tools/call", json!({"name":"another_ping"}))
    };
    assert_eq!(ping(&mut client, 2)["result"]["isError"], true);
    let join = client.request(
        3,
        "tools/call",
        json!({
            "name":"another_join", "arguments":{"name":"reviewer","away_after":7}
        }),
    );
    let result = &join["result"]["structuredContent"];
    let path = Path::new(result["credential_path"].as_str().unwrap());
    let instruction = result["instruction"].as_str().unwrap();
    assert_eq!(instruction.lines().count(), 1);
    assert!(instruction.contains("ANOTHER_CREDENTIAL="));
    assert_eq!(
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    assert_eq!(
        store.joined_actors().unwrap()[0].name,
        result["actor"]["name"]
    );
    assert_ne!(ping(&mut client, 4)["result"]["isError"], true);
    let db = rusqlite::Connection::open(dir.path().join(another_core::DB_FILE)).unwrap();
    db.execute("UPDATE contract_actors SET last_actor_activity_at = 0", [])
        .unwrap();
    assert!(store.joined_actors().unwrap()[0].away);
    let reply = client.request(5, "ping", json!({}));
    assert!(reply.get("error").is_none());
    assert!(!store.joined_actors().unwrap()[0].away);
    client.close();
    assert!(store.joined_actors().unwrap().is_empty());
    assert!(!path.exists());
}

#[cfg(unix)]
#[test]
fn local_mcp_join_requires_a_fresh_grant_for_the_requested_name() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = Store::open(home).unwrap();
    let join = |grant: Option<&Path>| {
        let mut client = McpProcess::start_with_grant(home, &[], grant);
        initialize(&mut client);
        let response = client.request(
            2,
            "tools/call",
            json!({"name":"another_join", "arguments":{"name":"reviewer"}}),
        );
        client.close();
        response
    };
    let valid = another::join_grants::issue(home, "reviewer", 600).unwrap();
    let copy = home.join("saved-ticket");
    std::fs::copy(&valid, &copy).unwrap();
    assert!(join(Some(&valid))["result"]["structuredContent"]["actor"].is_object());
    let wrong = another::join_grants::issue(home, "other", 600).unwrap();
    let expired = another::join_grants::issue(home, "reviewer", 0).unwrap();
    for grant in [None, Some(wrong.as_path()), Some(&expired), Some(&copy)] {
        let reply = join(grant);
        assert_eq!(reply["result"]["isError"], true);
        assert!(reply["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("join grant"));
        assert!(store.joined_actors().unwrap().is_empty());
    }
}

#[test]
fn ready_work_stdio_lists_only_bounded_unassigned_work() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("another-home");
    let store = Store::open(&home).unwrap();
    store
        .register_agent(RegisterAgent {
            name: "codex".into(),
            program: Program::Codex,
            project: None,
            model: None,
            description: None,
        })
        .unwrap();
    let visible = admitted(
        &store,
        "visible synthetic task",
        "M6",
        QueueKind::Work,
        None,
    );
    let other_scope = admitted(&store, "other scope", "M5", QueueKind::Work, None);
    admitted(
        &store,
        "reserved task",
        "M6",
        QueueKind::Work,
        Some("codex"),
    );
    admitted(&store, "security task", "M6", QueueKind::Security, None);
    store
        .queue_propose(
            &QueueCaller::Owner,
            ProposeItem {
                title: "unadmitted task".into(),
                body: "proposal".into(),
                scope: Some("M6".into()),
                done_when: Some("test".into()),
                kind: QueueKind::Work,
            },
        )
        .unwrap();
    let expected_events = store.events(500).unwrap().len();
    drop(store);

    let mut process = McpProcess::start(&home, &["--ready-work"]);
    initialize(&mut process);
    let tools = process.request(2, "tools/list", json!({}));
    let names: Vec<_> = tools["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        names,
        vec!["another_identity", "another_lease", "another_ready"]
    );

    let result = process.request(
        3,
        "tools/call",
        json!({"name":"another_ready","arguments":{"scope":"M6","limit":1}}),
    );
    assert!(result.get("error").is_none(), "{result}");
    let output = &result["result"]["structuredContent"];
    let items = output["items"].as_array().unwrap();
    assert_eq!(items.len(), 1);
    assert_eq!(items[0]["item_id"], visible);
    assert_eq!(items[0]["title"], "visible synthetic task");
    assert_eq!(items[0]["scope"], "M6");
    assert_eq!(items[0]["priority"], "high");
    assert!(items[0]["label"].as_str().unwrap().starts_with("Q"));
    assert_eq!(items[0].as_object().unwrap().len(), 5);
    assert!(!output.to_string().contains("private fixture body"));

    let all = process.request(
        4,
        "tools/call",
        json!({"name":"another_ready","arguments":{"scope":"M6","limit":50}}),
    );
    let serialized = all["result"]["structuredContent"].to_string();
    assert!(!serialized.contains("reserved task"));
    assert!(!serialized.contains("security task"));
    assert!(!serialized.contains("unadmitted task"));
    let unfiltered = process.request(
        9,
        "tools/call",
        json!({"name":"another_ready","arguments":{"limit":50}}),
    );
    let mut all_ids: Vec<_> = unfiltered["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item["item_id"].as_str().unwrap())
        .collect();
    all_ids.sort();
    let mut expected_ids = vec![visible.as_str(), other_scope.as_str()];
    expected_ids.sort();
    assert_eq!(all_ids, expected_ids);
    for (id, arguments) in [
        (5, json!({"limit":0})),
        (6, json!({"limit":51})),
        (7, json!({"scope":"bad scope"})),
        (8, json!({"unexpected":true})),
    ] {
        let invalid = process.request(
            id,
            "tools/call",
            json!({"name":"another_ready","arguments":arguments}),
        );
        assert!(
            invalid.get("error").is_some() || invalid["result"]["isError"] == true,
            "invalid arguments were accepted: {invalid}"
        );
    }
    process.close();
    let after = Store::open(&home).unwrap().events(500).unwrap().len();
    assert_eq!(after, expected_events);
}

#[test]
fn ready_work_scope_is_fixed_for_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("another-home");
    let store = Store::open(&home).unwrap();
    let operator_item = admitted(&store, "operator scoped task", "M6", QueueKind::Work, None);
    admitted(&store, "other scoped task", "M5", QueueKind::Work, None);
    drop(store);

    let mut process = McpProcess::start(&home, &["--ready-work", "--ready-scope", "M6"]);
    initialize(&mut process);

    for (id, arguments) in [
        (2, json!({})),
        (3, json!({"scope":null})),
        (4, json!({"scope":"M6"})),
    ] {
        let result = process.request(
            id,
            "tools/call",
            json!({"name":"another_ready","arguments":arguments}),
        );
        assert!(result.get("error").is_none(), "{result}");
        let items = result["result"]["structuredContent"]["items"]
            .as_array()
            .unwrap();
        assert_eq!(items.len(), 1, "{result}");
        assert_eq!(items[0]["item_id"], operator_item);
        assert!(!result.to_string().contains("other scoped task"));
    }

    let mut uniform_error = None;
    for (id, arguments) in [
        (5, json!({"scope":"M5"})),
        (6, json!({"scope":"unseen"})),
        (7, json!({"scope":"m6"})),
        (8, json!({"scope":""})),
        (9, json!({"scope":"bad scope"})),
        (10, json!({"scope":"M5","limit":0})),
        (11, json!({"scope":"M5","limit":51})),
    ] {
        let result = process.request(
            id,
            "tools/call",
            json!({"name":"another_ready","arguments":arguments}),
        );
        assert!(
            result.get("error").is_some() || result["result"]["isError"] == true,
            "wrong-scope request was accepted: {result}"
        );
        let error = result
            .get("error")
            .cloned()
            .unwrap_or_else(|| result["result"].clone());
        if let Some(expected) = &uniform_error {
            assert_eq!(&error, expected, "wrong-scope error was not uniform");
        } else {
            assert!(
                error
                    .to_string()
                    .contains("ready-work scope is fixed for this connection"),
                "{result}"
            );
            uniform_error = Some(error);
        }
        assert!(!result.to_string().contains("other scoped task"));
        assert!(!result.to_string().contains("operator scoped task"));
    }

    let mut empty_scope = McpProcess::start(&home, &["--ready-work", "--ready-scope", "empty"]);
    initialize(&mut empty_scope);
    let empty = empty_scope.request(
        2,
        "tools/call",
        json!({"name":"another_ready","arguments":{}}),
    );
    assert!(empty.get("error").is_none(), "{empty}");
    assert!(empty["result"]["structuredContent"]["items"]
        .as_array()
        .unwrap()
        .is_empty());
    empty_scope.close();
    process.close();
}

#[test]
fn ordinary_and_repair_mcp_do_not_expose_ready_work() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("another-home");
    Store::open(&home).unwrap();
    for extra in [&[][..], &["--unguarded-repair"][..]] {
        let mut process = McpProcess::start(&home, extra);
        initialize(&mut process);
        let tools = process.request(2, "tools/list", json!({}));
        let names: Vec<_> = tools["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect();
        assert!(!names.contains(&"another_ready"));
        let result = process.request(
            3,
            "tools/call",
            json!({"name":"another_ready","arguments":{}}),
        );
        assert!(result.to_string().contains("local stdio --ready-work"));
        process.close();
    }
}

#[test]
fn ready_work_requires_stdio_and_an_existing_home() {
    use std::process::{Command, Stdio};
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("missing-home");
    for args in [
        vec!["serve", "--ready-work"],
        vec!["serve", "--ready-work", "--ready-scope", "M6"],
        vec!["serve", "--stdio", "--ready-scope", "M6"],
        vec![
            "serve",
            "--stdio",
            "--ready-work",
            "--ready-scope",
            "M6",
            "--unguarded-repair",
        ],
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_another"))
            .arg("--home")
            .arg(&missing)
            .args(&args)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "args: {args:?}");
        assert!(output.stdout.is_empty(), "args: {args:?}");
        assert!(!missing.exists(), "args: {args:?}");
    }
    let no_home = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&missing)
        .args(["serve", "--stdio", "--ready-work"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!no_home.success());
    assert!(!missing.exists());
    for invalid_scope in ["", "bad scope"] {
        let output = Command::new(env!("CARGO_BIN_EXE_another"))
            .arg("--home")
            .arg(&missing)
            .args([
                "serve",
                "--stdio",
                "--ready-work",
                "--ready-scope",
                invalid_scope,
            ])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(2), "scope: {invalid_scope:?}");
        assert!(output.stdout.is_empty(), "scope: {invalid_scope:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("scope id"),
            "scope: {invalid_scope:?}; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert!(!missing.exists(), "scope: {invalid_scope:?}");
    }
    let repair_conflict = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&missing)
        .args(["serve", "--stdio", "--ready-work", "--unguarded-repair"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert_eq!(repair_conflict.code(), Some(2));
    assert!(!missing.exists());
}
