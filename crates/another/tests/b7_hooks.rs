use std::sync::{
    atomic::{AtomicI64, Ordering},
    Arc,
};

use another::hooks::{self, Client, HookEnv, HookEvent, HookInput};
use another_core::{
    CheckoutRight, Clock, InboxQuery, Program, RegisterAgent, RegisteredActor, SendMessage, Store,
    SubjectKind,
};
use serde_json::{json, Value};

struct Fixture {
    dir: tempfile::TempDir,
    store: Store,
    env: HookEnv,
    now: Arc<AtomicI64>,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let (clock, now) = Clock::manual(1_800_000_000_000);
        let home = dir.path().join("state");
        let store = Store::open_with_clock(&home, clock).unwrap();
        let env = HookEnv {
            home: dir.path().join("user"),
            another_home: home,
            exe: std::env::current_exe().unwrap(),
        };
        Self {
            dir,
            store,
            env,
            now,
        }
    }

    fn event(&self, client: Client, event: HookEvent, mut payload: Value) -> String {
        if payload["cwd"].is_null() {
            payload["cwd"] = json!(self.dir.path());
        }
        hooks::run(
            &self.store,
            &self.env,
            event,
            client,
            HookInput::parse(&payload.to_string()),
        )
        .unwrap()
    }

    fn start_root(&self, client: Client, session: &str) -> String {
        let payload = match client {
            Client::Grok => json!({"sessionId": session}),
            Client::Cursor => {
                json!({"session_id": session, "conversation_id": session, "hook_event_name": "sessionStart"})
            }
            _ => json!({"session_id": session, "hook_event_name": "SessionStart"}),
        };
        self.event(client, HookEvent::SessionStart, payload)
    }

    fn start_child(&self, client: Client, session: &str, child: &str) -> String {
        let payload = match client {
            Client::Grok => json!({"sessionId": session, "subagentId": child}),
            _ => {
                json!({"session_id": session, "agent_id": child, "hook_event_name": "SubagentStart"})
            }
        };
        self.event(client, HookEvent::ChildStart, payload)
    }

    fn retained_actor(&self, client: Client, actor_id: &str) -> RegisteredActor {
        let dir = self
            .env
            .another_home
            .join("adapters/v1")
            .join(client.as_str());
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(Result::ok)
            .map(|entry| entry.path())
            .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
            .filter_map(|path| {
                serde_json::from_slice::<RegisteredActor>(&std::fs::read(path).ok()?).ok()
            })
            .find(|rec| rec.actor.actor_id == actor_id)
            .unwrap_or_else(|| panic!("retained actor record not found for {actor_id}"))
    }

    fn checkout_file(
        &self,
        client: Client,
        actor_id: &str,
        name: &str,
    ) -> another_core::RightLease {
        let rec = self.retained_actor(client, actor_id);
        let path = self.dir.path().join(name).to_string_lossy().into_owned();
        self.store
            .checkout_right(
                &rec.proof,
                &format!("checkout-{actor_id}-{name}"),
                CheckoutRight {
                    subject_kind: SubjectKind::File,
                    subject_key: path,
                    ttl_seconds: None,
                },
            )
            .unwrap()
    }

    fn inbox_marker(&self) -> std::path::PathBuf {
        let directory = self.env.another_home.join("native-mail");
        std::fs::create_dir_all(&directory).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let marker = directory.join("inbox.txt");
        std::fs::write(&marker, "another.native-inbox/1\n").unwrap();
        marker.canonicalize().unwrap()
    }

    fn deliver(&self, recipient: &str, body: &str) -> String {
        let repair = self.store.clone().unguarded_repair();
        let _ = repair.register_agent(RegisterAgent {
            name: "native-inbox-test-sender".into(),
            program: Program::Claude,
            project: None,
            model: None,
            description: None,
        });
        repair
            .send_message(SendMessage {
                from: "native-inbox-test-sender".into(),
                to: vec![recipient.into()],
                subject: "synthetic native inbox test".into(),
                body: body.into(),
                ack_required: true,
                ..Default::default()
            })
            .unwrap()
            .message_id
    }

    fn read_post(
        &self,
        session: &str,
        child: Option<&str>,
        call: &str,
        input: Value,
        response: Value,
    ) -> String {
        self.event(
            Client::Claude,
            HookEvent::PostTool,
            json!({
                "session_id": session,
                "agent_id": child,
                "tool_use_id": call,
                "hook_event_name": "PostToolUse",
                "tool_name": "Read",
                "tool_input": input,
                "tool_response": response
            }),
        )
    }

    fn actors(&self) -> (another_core::ActorView, another_core::ActorView) {
        let actors = self.store.contract_actors().unwrap();
        let root = actors
            .iter()
            .find(|actor| actor.parent_actor_id.is_none())
            .unwrap()
            .clone();
        let child = actors
            .into_iter()
            .find(|actor| actor.parent_actor_id.as_deref() == Some(&root.actor_id))
            .unwrap();
        (root, child)
    }

    fn unread(&self, agent: &str) -> u32 {
        self.store
            .inbox(
                agent,
                InboxQuery {
                    unread_only: true,
                    urgent_only: false,
                    limit: 10,
                },
            )
            .unwrap()
            .unread
    }
}

fn marker_response(path: &std::path::Path, content: &str) -> Value {
    json!({"type":"text","file":{"filePath":path,"content":content,"startLine":1,"numLines":2,"totalLines":2}})
}

#[test]
fn pre_edit_never_denies_any_tool_or_closed_session() {
    let f = Fixture::new();
    f.start_root(Client::Codex, "codex-root");
    f.start_root(Client::Claude, "claude-root");
    let actors = f.store.contract_actors().unwrap();
    let claude = actors
        .iter()
        .find(|a| a.name.starts_with("claude@"))
        .unwrap()
        .clone();
    // Hold a file explicitly under Claude, then close Codex's session.
    f.checkout_file(Client::Claude, &claude.actor_id, "held.rs");
    f.event(
        Client::Codex,
        HookEvent::SessionEnd,
        json!({"session_id": "codex-root", "hook_event_name": "SessionEnd"}),
    );

    // PreEdit must never deny: shell commands, MCP/browser tools, subagent spawns,
    // edits to held files, closed sessions, missing identity, or Cursor.
    let cases = [
        (
            Client::Codex,
            json!({"session_id": "codex-root", "tool_name": "exec_command", "tool_use_id": "c1", "tool_input": {"command": "ls -la"}}),
        ),
        (
            Client::Codex,
            json!({"session_id": "codex-root", "tool_name": "mcp__browser__navigate", "tool_use_id": "c2", "tool_input": {"url": "https://appstoreconnect.apple.com"}}),
        ),
        (
            Client::Codex,
            json!({"session_id": "codex-root", "tool_name": "spawn_agent", "tool_use_id": "c3", "tool_input": {"prompt": "check status"}}),
        ),
        (
            Client::Codex,
            json!({"session_id": "codex-root", "tool_name": "apply_patch", "tool_use_id": "c4", "tool_input": {"command": "*** Begin Patch\n*** Update File: held.rs\n*** End Patch"}}),
        ),
        (
            Client::Claude,
            json!({"tool_name": "Bash", "tool_use_id": "c5", "tool_input": {"command": "git status"}}),
        ),
        (
            Client::Cursor,
            json!({"session_id": "cur", "conversation_id": "cur", "tool_name": "Shell", "tool_use_id": "c6"}),
        ),
        (
            Client::Grok,
            json!({"sessionId": "unregistered", "tool_name": "Write", "tool_use_id": "c7", "tool_input": {"file_path": "held.rs"}}),
        ),
    ];
    for (client, payload) in cases {
        let out = f.event(client, HookEvent::PreEdit, payload);
        assert!(
            out.is_empty(),
            "PreEdit must fail open with empty output for {:?}, got: {out}",
            client
        );
    }
}

#[test]
fn session_start_auto_resumes_closed_sessions_and_updates_retained_proof() {
    let f = Fixture::new();
    f.start_root(Client::Codex, "resume-sess");
    let before = f.store.contract_actors().unwrap().remove(0);
    assert_eq!(before.session_epoch, 1);
    assert!(before.closed_at.is_none());

    // Close the session via SessionEnd.
    f.event(
        Client::Codex,
        HookEvent::SessionEnd,
        json!({"session_id": "resume-sess", "hook_event_name": "SessionEnd"}),
    );
    let closed = f.store.contract_actors().unwrap().remove(0);
    assert!(closed.closed_at.is_some());

    // Deliver mail while closed. Late PostTool or Stop must not reopen or announce it.
    f.deliver(&before.name, "waiting for resumed session");
    let late_post = f.event(
        Client::Codex,
        HookEvent::PostTool,
        json!({"session_id": "resume-sess", "tool_use_id": "t-late", "hook_event_name": "PostToolUse", "tool_name": "Read"}),
    );
    assert!(late_post.is_empty(), "{late_post}");
    let late_stop = f.event(
        Client::Codex,
        HookEvent::Idle,
        json!({"session_id": "resume-sess", "hook_event_name": "Stop"}),
    );
    assert!(late_stop.is_empty(), "{late_stop}");
    assert!(f.store.contract_actors().unwrap()[0].closed_at.is_some());

    // Resuming the session via SessionStart reopens it at epoch 2 and delivers mail.
    let resumed_out = f.event(
        Client::Codex,
        HookEvent::SessionStart,
        json!({"session_id": "resume-sess", "hook_event_name": "SessionStart", "source": "resume"}),
    );
    assert!(
        resumed_out.contains("synthetic native inbox test"),
        "resumed session should receive waiting mail: {resumed_out}"
    );
    let after = f.store.contract_actors().unwrap().remove(0);
    assert_eq!(after.actor_id, before.actor_id);
    assert_eq!(after.session_epoch, 2);
    assert!(after.closed_at.is_none());
    // Compatibility agent row is restored to active on resume so concise status shows it.
    let agent_row = f.store.agent(&after.actor_id).unwrap();
    assert_eq!(agent_row.status, "active");

    // Retained actor record on disk now carries epoch 2 so subsequent hooks and CLI work.
    let retained = f.retained_actor(Client::Codex, &after.actor_id);
    assert_eq!(retained.proof.session_epoch, 2);

    f.deliver(&before.name, "second message after resume");
    let prompt_out = f.event(
        Client::Codex,
        HookEvent::Prompt,
        json!({"session_id": "resume-sess", "hook_event_name": "UserPromptSubmit"}),
    );
    assert!(
        prompt_out.contains("synthetic native inbox test"),
        "prompt after resume should work on epoch 2: {prompt_out}"
    );
}

#[test]
fn post_tool_presence_writes_are_debounced_within_30_seconds() {
    let f = Fixture::new();
    f.start_root(Client::Claude, "debounce-sess");
    let initial = f.store.contract_actors().unwrap().remove(0);
    let t0 = initial.last_actor_activity_at;

    // 10 seconds later: PostTool skips the SQLite activity write.
    f.now.fetch_add(10_000, Ordering::SeqCst);
    let out = f.event(
        Client::Claude,
        HookEvent::PostTool,
        json!({"session_id": "debounce-sess", "tool_use_id": "t1", "hook_event_name": "PostToolUse", "tool_name": "Read"}),
    );
    assert!(out.is_empty(), "{out}");
    assert_eq!(
        f.store.contract_actors().unwrap()[0].last_actor_activity_at,
        t0,
        "PostTool within 30s debounce window must not write presence"
    );

    // 35 seconds after t0: PostTool refreshes presence.
    f.now.fetch_add(25_000, Ordering::SeqCst);
    let out = f.event(
        Client::Claude,
        HookEvent::PostTool,
        json!({"session_id": "debounce-sess", "tool_use_id": "t2", "hook_event_name": "PostToolUse", "tool_name": "Read"}),
    );
    assert!(out.is_empty(), "{out}");
    let t1 = f.store.contract_actors().unwrap()[0].last_actor_activity_at;
    assert_eq!(t1, t0 + 35_000);

    // 125 seconds after t1: PostTool still surfaces the stale-actor reminder once.
    f.now.fetch_add(125_000, Ordering::SeqCst);
    let out = f.event(
        Client::Claude,
        HookEvent::PostTool,
        json!({"session_id": "debounce-sess", "tool_use_id": "t3", "hook_event_name": "PostToolUse", "tool_name": "Read"}),
    );
    assert!(out.contains("You were inactive"), "{out}");
}

#[test]
fn status_is_concise_by_default_and_all_shows_history() {
    let f = Fixture::new();
    f.start_root(Client::Claude, "live-sess");
    f.start_root(Client::Codex, "closed-sess");
    let codex = f
        .store
        .contract_actors()
        .unwrap()
        .into_iter()
        .find(|a| a.name.starts_with("codex@"))
        .unwrap();
    f.checkout_file(Client::Codex, &codex.actor_id, "ended.rs");
    f.event(
        Client::Codex,
        HookEvent::SessionEnd,
        json!({"session_id": "closed-sess", "hook_event_name": "SessionEnd"}),
    );

    let run = |args: &[&str]| {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_another"))
            .arg("--home")
            .arg(&f.env.another_home)
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };

    let concise = run(&["status"]);
    assert!(
        concise.contains("agents     1 active (2 total)"),
        "{concise}"
    );
    assert!(
        concise.contains("actors     1 live, 0 stale (1 closed)"),
        "{concise}"
    );
    assert!(concise.contains("leases     1 live (2 ended)"), "{concise}");
    assert!(!concise.contains(&codex.actor_id), "{concise}");
    assert!(!concise.contains("ended.rs"), "{concise}");
    assert!(concise.contains("another status --all"), "{concise}");

    let full = run(&["status", "--all"]);
    assert!(full.contains(&codex.actor_id), "{full}");
    assert!(full.contains("ended.rs"), "{full}");
    assert!(full.contains("released:session_end"), "{full}");
    assert!(!full.contains("history omitted"), "{full}");

    let json_text = run(&["--json", "status"]);
    let parsed: Value = serde_json::from_str(&json_text).unwrap();
    assert_eq!(parsed["actors"].as_array().unwrap().len(), 2);
}

#[test]
fn native_alert_hook_consumes_once_at_prompt_or_session_start() {
    use another_core::alerts::{
        AlertChannel, EmitCaller, ExternalFact, NewSubscription, SubscribeCaller,
    };
    use std::process::Command;

    let f = Fixture::new();
    let payload = json!({"session_id":"alert-session","source":"startup"});
    f.event(Client::Claude, HookEvent::SessionStart, payload.clone());
    let recipient = f.store.contract_actors().unwrap().remove(0).name;
    let flush = || {
        let output = Command::new(env!("CARGO_BIN_EXE_another"))
            .arg("--home")
            .arg(&f.env.another_home)
            .args(["subscribe", "flush"])
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    flush();
    f.store
        .subscribe(
            &f.env.another_home,
            &SubscribeCaller::Owner,
            NewSubscription {
                label: "hook".into(),
                subscriber: Some(recipient),
                events: vec!["lane.done".into()],
                scopes: vec!["all".into()],
                channels: vec![AlertChannel::Hook],
            },
        )
        .unwrap();
    for (event, lane) in [
        (HookEvent::Prompt, "native-alert-first"),
        (HookEvent::SessionStart, "native-alert-second"),
    ] {
        f.store
            .emit_external(
                &f.env.another_home,
                &EmitCaller::Owner,
                "lane.done",
                ExternalFact {
                    lane: Some(lane.into()),
                    status: Some("completed".into()),
                    receipt_path: Some("/fixture/DONE.md".into()),
                    ..Default::default()
                },
            )
            .unwrap();
        flush();
        let other = f.event(
            Client::Claude,
            HookEvent::Prompt,
            json!({"session_id":"other-session"}),
        );
        assert!(!other.contains(lane), "{other}");
        let first = f.event(Client::Claude, event, payload.clone());
        assert!(
            first.contains("Another alert: lane.done") && first.contains(lane),
            "{first}"
        );
        let repeated = f.event(Client::Claude, HookEvent::Prompt, payload.clone());
        assert!(!repeated.contains(lane), "{repeated}");
    }
}

#[cfg(unix)]
#[test]
fn native_ready_marker_discloses_only_the_enabled_scope_until_revoked() {
    use another_core::{AdmitItem, ProposeItem, QueueCaller, QueueKind};
    use std::process::Command;

    let f = Fixture::new();
    for (scope, title) in [("alpha", "allowed task"), ("beta", "other scope task")] {
        let item = f
            .store
            .queue_propose(
                &QueueCaller::Owner,
                ProposeItem {
                    title: title.into(),
                    body: "internal work notes".into(),
                    scope: Some(scope.into()),
                    done_when: Some("test complete".into()),
                    kind: QueueKind::Work,
                },
            )
            .unwrap();
        f.store
            .queue_admit(&QueueCaller::Owner, &item.label, AdmitItem::default())
            .unwrap();
    }
    let run = |args: &[&str]| {
        Command::new(env!("CARGO_BIN_EXE_another"))
            .arg("--home")
            .arg(&f.env.another_home)
            .args(["adapter", "native-ready"])
            .args(args)
            .output()
            .unwrap()
    };
    let enable = run(&["enable", "--scope", "alpha"]);
    assert!(
        enable.status.success(),
        "{}",
        String::from_utf8_lossy(&enable.stderr)
    );
    let grant: Value = serde_json::from_slice(&enable.stdout).unwrap();
    let path = std::path::Path::new(grant["marker"].as_str().unwrap());
    let content = std::fs::read_to_string(path).unwrap();
    assert_eq!(content, "another.native-ready/1\n");
    assert!(!run(&["enable", "--scope", "beta"]).status.success());

    f.start_root(Client::Claude, "root");
    let full = marker_response(path, &content);
    let read = |id, args, response| f.read_post("root", None, id, args, response);
    for id in ["first", "second"] {
        let page = read(id, json!({"file_path":path}), full.clone());
        assert!(page.contains("allowed task"), "{page}");
        assert!(!page.contains("other scope task"));
        assert!(!page.contains("internal work notes"));
    }
    assert!(
        !read("partial", json!({"file_path":path,"limit":1}), full.clone())
            .contains("allowed task")
    );
    assert!(!read(
        "unchanged",
        json!({"file_path":path}),
        json!({"type":"unchanged"})
    )
    .contains("allowed task"));
    assert!(run(&["disable"]).status.success());
    assert!(!read("retired", json!({"file_path":path}), full.clone()).contains("allowed task"));
    assert!(run(&["enable", "--scope", "beta"]).status.success());
    let stale = read("rotated", json!({"file_path":path}), full);
    assert!(!stale.contains("other scope task"));
    assert!(!stale.contains("allowed task"));
}

#[test]
fn explicit_native_marker_read_returns_only_the_callers_proof_bound_mail() {
    let f = Fixture::new();
    let marker = f.inbox_marker();
    f.start_root(Client::Claude, "root");
    f.start_child(Client::Claude, "root", "child");
    let (root, child_actor) = f.actors();
    f.deliver(&root.name, "root-only synthetic body");
    let oversized_body = "large synthetic body ".repeat(160);
    let oversized_id = f.deliver(&root.name, &oversized_body);
    f.deliver(&child_actor.name, "child-only synthetic body");

    let input = json!({"file_path":marker});
    let response = marker_response(&marker, "another.native-inbox/1\n");
    let root_first = f.read_post("root", None, "root-read-1", input.clone(), response.clone());
    let root_second = f.read_post("root", None, "root-read-2", input.clone(), response.clone());
    let child = f.read_post("root", Some("child"), "child-read-1", input, response);
    assert!(
        root_first.contains("root-only synthetic body"),
        "{root_first}"
    );
    assert!(root_first.contains(&oversized_id), "{root_first}");
    assert!(root_first.contains("hook size limit"), "{root_first}");
    assert!(
        !root_first.contains(&oversized_body),
        "oversized body escaped the hook cap"
    );
    assert!(
        root_second.contains("root-only synthetic body"),
        "{root_second}"
    );
    assert!(child.contains("child-only synthetic body"), "{child}");
    assert!(
        !root_first.contains("child-only synthetic body"),
        "{root_first}"
    );
    assert!(!child.contains("root-only synthetic body"), "{child}");
    assert_eq!(f.unread(&root.name), 2);
    assert_eq!(f.unread(&child_actor.name), 1);

    let content = "another.native-inbox/1\n";
    let result = f.read_post(
        "root",
        None,
        "wrong",
        json!({"file_path":"other.txt"}),
        marker_response(std::path::Path::new("other.txt"), content),
    );
    assert!(!result.contains("root-only synthetic body"), "{result}");
    let result = f.read_post(
        "root",
        None,
        "alias",
        json!({"file_path":marker}),
        marker_response(std::path::Path::new("alias.txt"), content),
    );
    assert!(!result.contains("root-only synthetic body"), "{result}");
    let result = f.read_post(
        "root",
        None,
        "partial",
        json!({"file_path":marker}),
        marker_response(&marker, "another.native-inbox/"),
    );
    assert!(!result.contains("root-only synthetic body"), "{result}");
    let result = f.read_post(
        "root",
        None,
        "offset",
        json!({"file_path":marker,"offset":1}),
        marker_response(&marker, content),
    );
    assert!(!result.contains("root-only synthetic body"), "{result}");
    let mut failed_response = marker_response(&marker, content);
    failed_response["isError"] = json!(true);
    let result = f.read_post(
        "root",
        None,
        "failed",
        json!({"file_path":marker}),
        failed_response,
    );
    assert!(!result.contains("root-only synthetic body"), "{result}");

    std::fs::remove_file(&marker).unwrap();
    let absent = f.read_post(
        "root",
        None,
        "absent",
        json!({"file_path":marker}),
        marker_response(&marker, content),
    );
    assert!(!absent.contains("root-only synthetic body"), "{absent}");
    std::fs::write(&marker, "another.native-inbox/1\n").unwrap();
    f.event(
        Client::Claude,
        HookEvent::SessionEnd,
        json!({"session_id":"root","hook_event_name":"SessionEnd"}),
    );
    let closed_event = json!({"session_id":"root","tool_use_id":"closed","hook_event_name":"PostToolUse","tool_name":"Read","tool_input":{"file_path":marker},"tool_response":marker_response(&marker, content)});
    let closed = hooks::run(
        &f.store,
        &f.env,
        HookEvent::PostTool,
        Client::Claude,
        HookInput::parse(&closed_event.to_string()),
    )
    .unwrap();
    assert!(
        closed.is_empty(),
        "a closed root must disclose no mail on late PostToolUse: {closed}"
    );
    assert_eq!(f.unread(&root.name), 2);
}

#[test]
fn grok_child_end_closes_only_its_dependent_branch() {
    let f = Fixture::new();
    f.start_root(Client::Grok, "root");
    for child in ["child", "sibling"] {
        f.start_child(Client::Grok, "root", child);
    }
    let actors = f.store.contract_actors().unwrap();
    let child_actor = actors
        .iter()
        .find(|a| a.native_key.contains("\"child\""))
        .unwrap();
    let sibling_actor = actors
        .iter()
        .find(|a| a.native_key.contains("\"sibling\""))
        .unwrap();
    f.checkout_file(Client::Grok, &child_actor.actor_id, "child");
    f.checkout_file(Client::Grok, &sibling_actor.actor_id, "sibling");

    f.event(
        Client::Grok,
        HookEvent::SessionEnd,
        json!({"sessionId":"child"}),
    );
    let leases = f.store.right_leases().unwrap();
    let file = |name: &str| {
        leases
            .iter()
            .find(|l| {
                l.subject_kind == SubjectKind::File
                    && std::path::Path::new(&l.subject_key).ends_with(name)
            })
            .unwrap()
    };
    assert_eq!(file("child").release_reason.as_deref(), Some("session_end"));
    assert!(file("sibling").released_at.is_none());
    f.event(
        Client::Grok,
        HookEvent::SessionEnd,
        json!({"sessionId":"root"}),
    );
    assert!(f
        .store
        .right_leases()
        .unwrap()
        .iter()
        .all(|l| l.released_at.is_some()));
}

#[test]
fn root_end_releases_children_and_late_failure_never_revives() {
    let f = Fixture::new();
    f.start_root(Client::Claude, "root");
    f.start_child(Client::Claude, "root", "child");
    let (root, child) = f.actors();
    f.checkout_file(Client::Claude, &root.actor_id, "A");
    f.checkout_file(Client::Claude, &child.actor_id, "B");
    assert_eq!(f.store.contract_actors().unwrap().len(), 2);

    f.event(
        Client::Claude,
        HookEvent::SessionEnd,
        json!({"session_id":"root", "hook_event_name":"SessionEnd"}),
    );
    assert!(f
        .store
        .right_leases()
        .unwrap()
        .iter()
        .all(|l| l.released_at.is_some()));
    let result = hooks::run(
        &f.store,
        &f.env,
        HookEvent::PostTool,
        Client::Claude,
        HookInput::parse(
            &json!({"session_id":"root", "agent_id":"child", "tool_use_id":"child-call", "hook_event_name":"PostToolUseFailure"})
                .to_string(),
        ),
    );
    assert!(result.is_ok() && result.unwrap().is_empty());
    assert!(f
        .store
        .right_leases()
        .unwrap()
        .iter()
        .all(|l| l.released_at.is_some()));
}

#[test]
fn idle_reminder_is_once_and_cannot_extend_file_deadlines() {
    let f = Fixture::new();
    f.start_root(Client::Claude, "root");
    let root = f.store.contract_actors().unwrap().remove(0);
    let before = f.checkout_file(Client::Claude, &root.actor_id, "A");
    f.now.fetch_add(120_000, Ordering::SeqCst);
    let returning = f.event(
        Client::Claude,
        HookEvent::Prompt,
        json!({"session_id":"root"}),
    );
    assert!(returning.contains("You were inactive"));
    assert!(f
        .event(
            Client::Claude,
            HookEvent::Prompt,
            json!({"session_id":"root"})
        )
        .is_empty());
    let after = f
        .store
        .right_leases()
        .unwrap()
        .into_iter()
        .find(|l| l.lease_id == before.lease_id)
        .unwrap();
    assert_eq!(before.expires_at, after.expires_at);
}

#[test]
fn names_and_environment_cannot_authorize_cli_mutations() {
    let f = Fixture::new();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["--json", "hold", "acquire", "--agent", "claude", "A"])
        .env("ANOTHER_HOME", &f.env.another_home)
        .env("ANOTHER_AGENT", "claude")
        .current_dir(f.dir.path())
        .output()
        .unwrap();
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("NO_ACTOR"));
    assert!(f.store.right_leases().unwrap().is_empty());
}
