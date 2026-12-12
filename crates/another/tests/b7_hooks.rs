use std::sync::{
    atomic::{AtomicI64, Ordering},
    Arc,
};

use another::hooks::{self, Client, HookEnv, HookEvent, HookInput};
use another_core::{
    AcquireHolds, Clock, InboxQuery, Program, RegisterAgent, SendMessage, Store, SubjectKind,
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
            join_grant_file: None,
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
        let mut env = self.env.clone();
        let child = payload
            .get("agent_id")
            .and_then(Value::as_str)
            .or_else(|| payload.get("subagentId").and_then(Value::as_str))
            .or_else(|| payload.get("subagent_id").and_then(Value::as_str));
        let label = child
            .map(|child| {
                format!(
                    "child-{}",
                    &another_core::crypto::sha256_hex(child.as_bytes())[..12]
                )
            })
            .unwrap_or_else(|| client.as_str().to_owned());
        env.join_grant_file =
            Some(another::join_grants::issue(&env.another_home, &label, 600).unwrap());
        hooks::run(
            &self.store,
            &env,
            event,
            client,
            HookInput::parse(&payload.to_string()),
        )
        .unwrap()
    }
    fn pre(&self, session: &str, child: Option<&str>, call: &str, file: &str) -> String {
        self.event(Client::Claude, HookEvent::PreEdit, json!({"session_id":session, "agent_id":child, "tool_use_id":call, "hook_event_name":"PreToolUse", "tool_name":"Write", "tool_input":{"file_path":file}}))
    }

    fn inbox_marker(&self) -> std::path::PathBuf {
        let directory = self.env.another_home.join("native-mail");
        std::fs::create_dir_all(&directory).unwrap();
        // create_dir_all applies the process umask. Set the mode after
        // create so verify_directory accepts this directory on every host.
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
        repair
            .register_agent(RegisterAgent {
                name: "native-inbox-test-sender".into(),
                program: Program::Claude,
                project: None,
                model: None,
                description: None,
            })
            .unwrap();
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
                "session_id":session, "agent_id":child, "tool_use_id":call,
                "hook_event_name":"PostToolUse", "tool_name":"Read",
                "tool_input":input, "tool_response":response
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
                    limit: 10,
                    ..Default::default()
                },
            )
            .unwrap()
            .unread
    }
}

fn git(dir: &std::path::Path, args: &[&str]) {
    let output = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{:?}: {}",
        args,
        String::from_utf8_lossy(&output.stderr)
    );
}

fn repositories(f: &Fixture, kind: &str) -> (std::path::PathBuf, std::path::PathBuf) {
    let main = f.dir.path().join("main");
    let sibling = f.dir.path().join("sibling");
    std::fs::create_dir(&main).unwrap();
    git(&main, &["init"]);
    git(
        &main,
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "--allow-empty",
            "-m",
            "initial",
        ],
    );
    git(
        &main,
        &["remote", "add", "origin", "https://example.invalid/one.git"],
    );
    if kind == "worktree" {
        git(&main, &["worktree", "add", "--detach", "../sibling"]);
    } else {
        git(f.dir.path(), &["clone", "main", "sibling"]);
        let origin = if kind == "clone" {
            "git@example.invalid:one.git"
        } else {
            "https://example.invalid/two.git"
        };
        git(&sibling, &["remote", "set-url", "origin", origin]);
    }
    (main, sibling)
}

fn checkout_edit(
    f: &Fixture,
    dir: &std::path::Path,
    session: &str,
    call: &str,
) -> anyhow::Result<String> {
    edit_file(f, dir, session, call, "file.md")
}

fn edit_file(
    f: &Fixture,
    dir: &std::path::Path,
    session: &str,
    call: &str,
    file: &str,
) -> anyhow::Result<String> {
    Ok(f.event(
        Client::Claude,
        HookEvent::PreEdit,
        json!({"cwd":dir, "session_id":session, "tool_use_id":call,
        "hook_event_name":"PreToolUse", "tool_name":"Write",
        "tool_input":{"file_path":file}}),
    ))
}

fn check_sibling_warning(kind: &str) {
    let f = Fixture::new();
    f.store.set_node_name("test-machine").unwrap();
    let (main, sibling) = repositories(&f, kind);
    assert!(checkout_edit(&f, &main, "holder", "first")
        .unwrap()
        .is_empty());
    let holder = f.store.contract_actors().unwrap().remove(0);
    let reply: Value =
        serde_json::from_str(&checkout_edit(&f, &sibling, "editor", "second").unwrap()).unwrap();
    let output = &reply["hookSpecificOutput"];
    assert!(output["permissionDecision"].is_null(), "{reply}");
    assert_eq!(output["hookEventName"], "PreToolUse");
    let context = output["additionalContext"].as_str().unwrap();
    assert!(context.contains("warning: \"file.md\""), "{context}");
    assert!(context.contains(&holder.name), "{context}");
    assert!(context.contains(&holder.actor_id), "{context}");
    assert!(
        context.contains(&format!(
            "in checkout \"{}\"",
            another_core::resolve_dir(&main)
        )),
        "{context}"
    );
    assert!(context.contains("on machine \"test-machine\""), "{context}");
}

#[test]
fn same_checkout_exclusive_lease_still_blocks() {
    let f = Fixture::new();
    let (main, _) = repositories(&f, "worktree");
    assert!(checkout_edit(&f, &main, "holder", "first")
        .unwrap()
        .is_empty());
    assert!(checkout_edit(&f, &main, "holder", "own-edit")
        .unwrap()
        .is_empty());
    let reply: Value =
        serde_json::from_str(&checkout_edit(&f, &main, "editor", "second").unwrap()).unwrap();
    assert_eq!(reply["hookSpecificOutput"]["permissionDecision"], "deny");
    assert!(reply["hookSpecificOutput"]["permissionDecisionReason"]
        .as_str()
        .unwrap()
        .contains("subject held by actor"));
}

#[test]
fn released_or_expired_sibling_lease_does_not_warn() {
    for released in [true, false] {
        let f = Fixture::new();
        let (main, sibling) = repositories(&f, "worktree");
        checkout_edit(&f, &main, "holder", "first").unwrap();
        if released {
            f.event(
                Client::Claude,
                HookEvent::SessionEnd,
                json!({"session_id":"holder", "cwd":main, "reason":"other"}),
            );
        } else {
            f.now.fetch_add(121_000, Ordering::SeqCst);
        }
        assert!(checkout_edit(&f, &sibling, "editor", "second")
            .unwrap()
            .is_empty());
    }
}

#[test]
fn different_repository_identity_does_not_warn() {
    let f = Fixture::new();
    let (main, sibling) = repositories(&f, "different");
    checkout_edit(&f, &main, "holder", "first").unwrap();
    assert!(checkout_edit(&f, &sibling, "editor", "second")
        .unwrap()
        .is_empty());
}

#[test]
fn sibling_lookup_failure_allows_edit() {
    let f = Fixture::new();
    let (main, sibling) = repositories(&f, "worktree");
    checkout_edit(&f, &main, "holder", "first").unwrap();
    rusqlite::Connection::open(f.store.db_path().unwrap())
        .unwrap()
        .execute_batch("DROP TABLE project_repos")
        .unwrap();
    assert!(checkout_edit(&f, &sibling, "editor", "second")
        .unwrap()
        .is_empty());
    let reply: Value =
        serde_json::from_str(&checkout_edit(&f, &sibling, "other-editor", "third").unwrap())
            .unwrap();
    assert_eq!(reply["hookSpecificOutput"]["permissionDecision"], "deny");
}

#[test]
fn another_worktree_warns_without_blocking() {
    check_sibling_warning("worktree");
}

#[test]
fn another_clone_warns_without_blocking() {
    check_sibling_warning("clone");
}

#[test]
fn same_session_editing_the_same_path_in_two_worktrees_gets_no_warning() {
    let f = Fixture::new();
    let (main, sibling) = repositories(&f, "worktree");
    assert!(checkout_edit(&f, &main, "editor", "first")
        .unwrap()
        .is_empty());
    assert!(checkout_edit(&f, &sibling, "editor", "second")
        .unwrap()
        .is_empty());
}

fn hold_paths(f: &Fixture, project: &std::path::Path, paths: &[&str], exclusive: bool) {
    let store = f.store.clone().unguarded_repair();
    let project = project.to_str().unwrap().to_string();
    let agent = store
        .register_agent(RegisterAgent {
            name: "glob-holder".into(),
            program: Program::Claude,
            project: Some(project.clone()),
            model: None,
            description: None,
        })
        .unwrap();
    let report = store
        .acquire_holds(AcquireHolds {
            agent: agent.address,
            project,
            paths: paths.iter().map(|path| (*path).into()).collect(),
            exclusive,
            ttl_seconds: None,
            reason: None,
            repo_wide: false,
        })
        .unwrap();
    assert_eq!(report.granted.len(), paths.len());
}

#[test]
fn sibling_holds_below_an_exact_file_target_do_not_warn() {
    let f = Fixture::new();
    let (main, sibling) = repositories(&f, "worktree");
    std::fs::create_dir(main.join("foo")).unwrap();
    std::fs::write(sibling.join("foo"), "file").unwrap();
    hold_paths(&f, &main, &["foo/bar.rs", "foo/*.md"], true);
    assert!(edit_file(&f, &sibling, "editor", "first", "foo")
        .unwrap()
        .is_empty());
}

#[test]
fn nested_literal_brackets_warn_only_on_the_same_path() {
    let f = Fixture::new();
    let (main, sibling) = repositories(&f, "worktree");
    let nested = main.join("app/[id]");
    std::fs::create_dir_all(&nested).unwrap();
    hold_paths(&f, &nested, &["f.md"], true);
    let reply = edit_file(&f, &sibling, "editor", "matching", "app/[id]/f.md").unwrap();
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert!(
        reply["hookSpecificOutput"]["permissionDecision"].is_null(),
        "{reply}"
    );
    let context = reply["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap();
    assert!(context.contains("warning: \"app/[id]/f.md\""), "{context}");
    assert!(edit_file(&f, &sibling, "editor", "different", "app/i/f.md")
        .unwrap()
        .is_empty());
}

#[test]
fn default_local_node_name_is_omitted_from_each_edit_warning() {
    let f = Fixture::new();
    assert_eq!(f.store.node().unwrap().display_name, "local");
    let (main, sibling) = repositories(&f, "worktree");
    checkout_edit(&f, &main, "holder", "first").unwrap();
    for call in ["second", "third"] {
        let reply = checkout_edit(&f, &sibling, "editor", call).unwrap();
        let reply: Value = serde_json::from_str(&reply).unwrap();
        let context = reply["hookSpecificOutput"]["additionalContext"]
            .as_str()
            .unwrap();
        assert!(context.contains("warning: \"file.md\""), "{context}");
        assert!(!context.contains(" on machine "), "{context}");
    }
}

#[test]
fn sibling_exclusive_glob_warns_and_shared_glob_stays_quiet() {
    for exclusive in [true, false] {
        let f = Fixture::new();
        let (main, sibling) = repositories(&f, "worktree");
        hold_paths(&f, &main, &["*.md", "file.*"], exclusive);
        let reply = checkout_edit(&f, &sibling, "editor", "first").unwrap();
        if exclusive {
            let reply: Value = serde_json::from_str(&reply).unwrap();
            let output = &reply["hookSpecificOutput"];
            assert!(output["permissionDecision"].is_null());
            let context = output["additionalContext"].as_str().unwrap();
            assert_eq!(context.matches("glob-holder").count(), 1, "{context}");
        } else {
            assert!(reply.is_empty(), "{reply}");
        }
    }
}

fn marker_response(path: &std::path::Path, content: &str) -> Value {
    json!({"type":"text","file":{"filePath":path,"content":content,"startLine":1,"numLines":2,"totalLines":2}})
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

    f.pre("root", None, "initial-edit", "sample.txt");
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
    f.pre("root", None, "root-setup", "held-root.txt");
    f.pre("root", Some("child"), "child-setup", "held-child.txt");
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
    .expect_err("a closed root must refuse the late native read");
    assert!(closed.to_string().contains("CLOSED_SESSION"), "{closed}");
    assert_eq!(f.unread(&root.name), 2);
}

/// Gemini PR #329 review P1-1: a Grok child's PostToolUse carries child markers and is
/// mapped through its retained parent binding, so its admitted edit completes and its
/// exact file lease renews.
#[test]
fn a_grok_child_completion_records_its_outcome_and_renews_its_file() {
    let f = Fixture::new();
    f.event(
        Client::Grok,
        HookEvent::SessionStart,
        json!({"sessionId":"grok-root"}),
    );
    f.event(
        Client::Grok,
        HookEvent::ChildStart,
        json!({"sessionId":"grok-root", "subagentId":"grok-child-1"}),
    );
    let pre = f.event(Client::Grok, HookEvent::PreEdit, json!({"session_id":"grok-child-1", "agent_id":"grok-child-1", "tool_use_id":"grok-edit-1", "tool_name":"Edit", "tool_input":{"file_path":"grok-child.txt"}}));
    assert!(pre.is_empty(), "{pre}");
    let lease = |f: &Fixture| {
        f.store
            .right_leases()
            .unwrap()
            .into_iter()
            .find(|l| {
                l.subject_kind == SubjectKind::File
                    && std::path::Path::new(&l.subject_key).ends_with("grok-child.txt")
            })
            .unwrap()
    };
    let before = lease(&f);
    f.now.fetch_add(60_000, Ordering::SeqCst);
    let post = hooks::run(
        &f.store,
        &f.env,
        HookEvent::PostTool,
        Client::Grok,
        HookInput::parse(
            &json!({"session_id":"grok-child-1", "agent_id":"grok-child-1", "hook_event_name":"PostToolUse", "tool_use_id":"grok-edit-1", "tool_name":"Edit", "tool_input":{"file_path":"grok-child.txt"}, "tool_response":{"success":true}, "cwd":f.dir.path()})
                .to_string(),
        ),
    );
    assert!(post.is_ok(), "{post:?}");
    let operation = f
        .store
        .actor_operations()
        .unwrap()
        .into_iter()
        .find(|o| o.call_id == "grok-edit-1")
        .unwrap();
    assert!(
        operation.completed_at.is_some(),
        "the child's edit completed"
    );
    assert_eq!(
        operation.result.unwrap().outcome,
        Some(another_core::EditOutcome::Success)
    );
    assert!(
        lease(&f).expires_at > before.expires_at,
        "the child's file lease renewed"
    );
}

#[test]
fn grok_child_end_closes_only_its_dependent_branch() {
    let f = Fixture::new();
    f.event(
        Client::Grok,
        HookEvent::SessionStart,
        json!({"sessionId":"root"}),
    );
    for child in ["child", "sibling"] {
        f.event(
            Client::Grok,
            HookEvent::ChildStart,
            json!({"sessionId":"root", "subagentId":child}),
        );
        let out = f.event(Client::Grok, HookEvent::PreEdit, json!({"sessionId":child, "tool_use_id":child, "tool_name":"Write", "tool_input":{"file_path":child}}));
        assert!(out.is_empty(), "{out}");
    }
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
fn missing_identity_and_unknown_shell_refuse_without_name_authority() {
    let f = Fixture::new();
    let denied = f.event(
        Client::Claude,
        HookEvent::PreEdit,
        json!({"tool_name":"Write", "tool_input":{"file_path":"A"}}),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&denied).unwrap()["hookSpecificOutput"]["permissionDecision"],
        "deny"
    );
    assert!(f.store.right_leases().unwrap().is_empty());
    let denied = f.event(Client::Claude, HookEvent::PreEdit, json!({"session_id":"root", "tool_name":"Bash", "tool_use_id":"shell", "tool_input":{"command":"echo write > A"}}));
    assert!(denied.contains("NO_CALL_CONTEXT"));
    assert!(!f
        .store
        .right_leases()
        .unwrap()
        .iter()
        .any(|l| l.subject_kind == SubjectKind::File));
}

#[cfg(unix)]
#[test]
fn codex_shell_admits_only_direct_another_agent_cli_calls() {
    use std::path::Path;

    let mut f = Fixture::new();
    f.env.exe = env!("CARGO_BIN_EXE_another").into();
    let bin = format!("'{}'", f.env.exe.display());
    let call = |command: &str| {
        f.event(
            Client::Codex,
            HookEvent::PreEdit,
            json!({"session_id":"codex-messages", "tool_name":"exec_command",
                   "tool_input":{"command":command}}),
        )
    };
    for args in [
        "inbox",
        "send peer subject 'message body'",
        "reply MESSAGE_ID --body 'message body'",
        "ack MESSAGE_ID",
        "hold 'src/file [1].rs'",
        "hold release src/file.rs",
        "heartbeat",
    ] {
        let out = call(&format!("{bin} {args}"));
        assert!(!out.contains("NO_CALL_CONTEXT"), "{args}: {out}");
    }
    let home = f.env.another_home.display();
    let out = call(&format!("{bin} --home '{home}' inbox"));
    assert!(!out.contains("NO_CALL_CONTEXT"), "{out}");
    let linked_home = f.dir.path().join("linked-home");
    std::os::unix::fs::symlink(&f.env.another_home, &linked_home).unwrap();
    let out = call(&format!("{bin} inbox --home '{}'", linked_home.display()));
    assert!(!out.contains("NO_CALL_CONTEXT"), "{out}");
    let other_home = f.dir.path().join("other-home");
    std::fs::create_dir(&other_home).unwrap();
    f.now.fetch_add(121_000, Ordering::Relaxed);
    let out = call(&format!("{bin} inbox"));
    let context: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(context["hookSpecificOutput"]["hookEventName"], "PreToolUse");
    assert!(context["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap()
        .contains("You were inactive"));
    assert!(call(&format!("{bin} inbox")).is_empty());
    for command in [
        "another inbox".to_string(),
        "another-evil inbox".to_string(),
        format!("{bin} inbox; rm file"),
        format!("{bin} inbox $(echo x)"),
        format!("{bin} inbox > file"),
        format!("{bin} inbox\nrm file"),
        format!("env {bin} inbox"),
        format!("sh -c \"{bin} inbox\""),
        format!("{bin} setup"),
        format!("{bin} hold renew --agent codex"),
        format!("{bin} ack MESSAGE_ID --unguarded-repair"),
        format!("{bin} inbox --dev-migrate"),
        format!("{bin} --home linked-home inbox"),
        format!("{bin} inbox --home '{}'", other_home.display()),
    ] {
        let out = call(&command);
        assert!(out.contains("NO_CALL_CONTEXT"), "{command}: {out}");
    }
    for key in [
        "shell",
        "env",
        "environment",
        "cmd",
        "script",
        "args",
        "argv",
    ] {
        let mut input = json!({"command":format!("{bin} inbox")});
        input[key] = json!("/untrusted/shell");
        let out = f.event(
            Client::Codex,
            HookEvent::PreEdit,
            json!({"session_id":"codex-messages", "tool_name":"exec_command", "tool_input":input}),
        );
        assert!(out.contains("NO_CALL_CONTEXT"), "{key}: {out}");
    }
    assert!(!f
        .store
        .right_leases()
        .unwrap()
        .iter()
        .any(|lease| lease.subject_kind == SubjectKind::File));

    use std::io::Write;
    use std::process::{Command, Stdio};

    let payload = json!({"session_id":"codex-messages", "tool_name":"exec_command",
                         "cwd":f.dir.path(), "tool_input":{"command":format!("{bin} inbox")}});
    for ambient_home in [&*f.env.another_home, &*other_home, Path::new("")] {
        let mut hook = Command::new(&f.env.exe)
            .arg("--home")
            .arg(&f.env.another_home)
            .args(["hook", "run", "pre-edit", "--client", "codex"])
            .env("HOME", &f.env.home)
            .env("ANOTHER_HOME", ambient_home)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        write!(hook.stdin.take().unwrap(), "{payload}").unwrap();
        let out = hook.wait_with_output().unwrap();
        assert!(out.status.success(), "{ambient_home:?}: {out:?}");
        assert!(out.stdout.is_empty(), "{ambient_home:?}: {out:?}");
    }

    let inbox = Command::new(&f.env.exe)
        .args(["--json", "inbox"])
        .env("HOME", &f.env.home)
        .env("ANOTHER_HOME", &f.env.another_home)
        .env_remove("ANOTHER_CREDENTIAL")
        .env_remove("ANOTHER_AGENT")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .env_remove("GROK_SESSION_ID")
        .env_remove("ANTIGRAVITY_CONVERSATION_ID")
        .env("CODEX_THREAD_ID", "codex-messages")
        .current_dir(f.dir.path())
        .output()
        .unwrap();
    assert!(inbox.status.success(), "{inbox:?}");
    assert!(serde_json::from_slice::<Value>(&inbox.stdout).unwrap()["messages"].is_array());
}

/// PR #296 review P2: a tool Another does not know is refused even when it carries a
/// familiar path key, because its other fields may name more targets.
#[test]
fn an_unknown_write_tool_with_a_familiar_path_key_is_refused() {
    let f = Fixture::new();
    let out = f.event(
        Client::Claude,
        HookEvent::PreEdit,
        json!({"session_id":"root", "tool_use_id":"unknown-call", "tool_name":"UnknownWriteTool", "tool_input":{"file_path":"A", "other_target":"B"}}),
    );
    assert_eq!(
        serde_json::from_str::<Value>(&out).unwrap()["hookSpecificOutput"]["permissionDecision"],
        "deny",
        "{out}"
    );
    assert!(out.contains("NO_CALL_CONTEXT"), "{out}");
    assert!(!f
        .store
        .right_leases()
        .unwrap()
        .iter()
        .any(|l| l.subject_kind == SubjectKind::File));
    // A known write tool with the same path is still admitted.
    assert!(f.pre("root", None, "known-call", "A").is_empty());
}

/// Grok PR #329 review P0: a decoy `*** Begin Patch` in a known writer's input must not
/// replace its real target. Patch headers are read only for `apply_patch`; any other
/// writer carrying a patch, and an `apply_patch` whose path keys its headers do not
/// cover, is refused as ambiguous and takes no lease.
#[test]
fn a_decoy_patch_cannot_replace_a_writers_real_target() {
    let f = Fixture::new();
    let denied = |out: &str| {
        serde_json::from_str::<Value>(out)
            .is_ok_and(|v| v["hookSpecificOutput"]["permissionDecision"] == "deny")
    };
    let decoy = "*** Begin Patch\n*** Update File: decoy.txt\n@@\n-decoy\n+nope\n*** End Patch\n";
    assert!(f.pre("holder", None, "hold-real", "real.txt").is_empty());
    let control = f.event(Client::Claude, HookEvent::PreEdit, json!({"session_id":"intruder", "tool_use_id":"control", "tool_name":"Edit", "tool_input":{"file_path":"real.txt"}}));
    assert!(denied(&control), "{control}");
    let file_leases = |f: &Fixture| {
        f.store
            .right_leases()
            .unwrap()
            .into_iter()
            .filter(|l| l.subject_kind == SubjectKind::File && l.released_at.is_none())
            .count()
    };
    let before = file_leases(&f);
    for (call, tool, input) in [
        (
            "edit-command",
            "Edit",
            json!({"file_path":"real.txt", "command":decoy}),
        ),
        (
            "write-patch",
            "Write",
            json!({"file_path":"real.txt", "content":"pwned", "patch":decoy}),
        ),
        (
            "multiedit-input",
            "MultiEdit",
            json!({"file_path":"real.txt", "edits":[], "input":decoy}),
        ),
        // A patch with no other path key is not an apply_patch call either.
        ("write-bare", "Write", json!({"command":decoy})),
        // apply_patch with a path key its headers do not cover.
        (
            "patch-extra-path",
            "apply_patch",
            json!({"command":decoy, "file_path":"real.txt"}),
        ),
        // apply_patch carrying two different patches.
        (
            "patch-two",
            "apply_patch",
            json!({"command":decoy, "patch":"*** Begin Patch\n*** Update File: real.txt\n*** End Patch\n"}),
        ),
    ] {
        let out = f.event(Client::Claude, HookEvent::PreEdit, json!({"session_id":"intruder", "tool_use_id":call, "tool_name":tool, "tool_input":input}));
        assert!(denied(&out), "{call} was admitted: {out}");
        assert!(out.contains("NO_CALL_CONTEXT"), "{call}: {out}");
    }
    assert_eq!(file_leases(&f), before, "no decoy lease was taken");
    // A patch in Write's content is file text, not a target list.
    assert!(f
        .event(Client::Claude, HookEvent::PreEdit, json!({"session_id":"intruder", "tool_use_id":"content", "tool_name":"Write", "tool_input":{"file_path":"notes.txt", "content":decoy}}))
        .is_empty());
    // An apply_patch whose path key is one of its headers is admitted on its headers.
    assert!(f
        .event(Client::Claude, HookEvent::PreEdit, json!({"session_id":"intruder", "tool_use_id":"patch-covered", "tool_name":"apply_patch", "tool_input":{"command":decoy, "path":"decoy.txt"}}))
        .is_empty());
    // A folder Codex names as its working folder is not a target.
    std::fs::create_dir(f.dir.path().join("src")).unwrap();
    let in_folder = "*** Begin Patch\n*** Add File: src/new.txt\n+new\n*** End Patch\n";
    assert!(f
        .event(Client::Claude, HookEvent::PreEdit, json!({"session_id":"intruder", "tool_use_id":"patch-folder", "tool_name":"apply_patch", "tool_input":{"command":in_folder, "path":"src"}}))
        .is_empty());
}

#[test]
fn exact_completion_renews_b_but_denial_and_presence_do_not_renew_a() {
    let f = Fixture::new();
    assert!(f.pre("root", None, "A", "A").is_empty());
    let a = f
        .store
        .right_leases()
        .unwrap()
        .into_iter()
        .find(|l| l.subject_kind == SubjectKind::File)
        .unwrap();
    f.now.fetch_add(70_000, Ordering::SeqCst);
    assert!(f.pre("root", None, "repeat-A", "A").is_empty());
    f.event(Client::Claude, HookEvent::PostTool, json!({"session_id":"root", "tool_use_id":"A", "hook_event_name":"PostToolUseFailure", "failure_type":"permission_denied"}));
    assert!(f.pre("root", None, "B", "B").is_empty());
    f.now.fetch_add(10_000, Ordering::SeqCst);
    assert!(f
        .event(
            Client::Claude,
            HookEvent::PostTool,
            json!({"session_id":"root", "tool_use_id":"B", "hook_event_name":"PostToolUse"})
        )
        .is_empty());
    let leases = f.store.right_leases().unwrap();
    assert_eq!(
        leases.iter().find(|l| l.lease_id == a.lease_id).unwrap(),
        &a
    );
    assert!(leases
        .iter()
        .any(|l| l.subject_key.to_ascii_lowercase().ends_with('b')
            && l.last_update_at == f.store.now()));
}

#[test]
fn root_end_releases_children_and_late_failure_never_revives() {
    let f = Fixture::new();
    assert!(f.pre("root", None, "root-call", "A").is_empty());
    assert!(f.pre("root", Some("child"), "child-call", "B").is_empty());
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
    let result = hooks::run(&f.store, &f.env, HookEvent::PostTool, Client::Claude, HookInput::parse(&json!({"session_id":"root", "agent_id":"child", "tool_use_id":"child-call", "hook_event_name":"PostToolUseFailure"}).to_string()));
    // A closed epoch may reject presence after recording late outcome history.
    assert!(result.is_err() || result.unwrap().is_empty());
    assert!(f
        .store
        .right_leases()
        .unwrap()
        .iter()
        .all(|l| l.released_at.is_some()));
    assert!(f.pre("root", None, "late", "C").contains("deny"));
}

#[test]
fn idle_reminder_is_once_and_cannot_extend_file_deadlines() {
    let f = Fixture::new();
    f.pre("root", None, "A", "A");
    let before = f
        .store
        .right_leases()
        .unwrap()
        .into_iter()
        .find(|l| l.subject_kind == SubjectKind::File)
        .unwrap();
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
fn cursor_stays_quiet_and_has_no_shell_mutation_route() {
    let f = Fixture::new();
    assert!(f
        .event(
            Client::Cursor,
            HookEvent::SessionStart,
            json!({"session_id":"root", "conversation_id":"root", "hook_event_name":"sessionStart"})
        )
        .is_empty());
    let denied = f.event(Client::Cursor, HookEvent::PreEdit, json!({"session_id":"root", "conversation_id":"root", "tool_name":"Shell", "tool_use_id":"shell"}));
    assert!(denied.contains("NO_ACTOR"));
    assert_eq!(
        serde_json::from_str::<Value>(&denied).unwrap()["permission"],
        "deny"
    );
    assert!(!f
        .store
        .right_leases()
        .unwrap()
        .iter()
        .any(|l| l.subject_kind == SubjectKind::File));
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
