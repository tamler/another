#![cfg(unix)]

use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};

use another_core::{crypto::sha256_hex, InboxQuery, Store};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_another");

struct Fixture {
    _dir: tempfile::TempDir,
    home: PathBuf,
    project: PathBuf,
}

impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let home = root.join("another-home");
        std::fs::create_dir(&home).unwrap();
        std::fs::set_permissions(&home, std::fs::Permissions::from_mode(0o700)).unwrap();
        Store::open(&home).unwrap();
        let project = root.join("project");
        std::fs::create_dir(&project).unwrap();
        Self {
            _dir: dir,
            home,
            project,
        }
    }

    fn cli<I, S>(&self, args: I, input: Option<Value>) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = Command::new(BIN);
        command
            .arg("--home")
            .arg(&self.home)
            .arg("--json")
            .args(args)
            .current_dir(&self.project)
            .stdin(if input.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = command.spawn().unwrap();
        if let Some(input) = input {
            child
                .stdin
                .take()
                .unwrap()
                .write_all(serde_json::to_string(&input).unwrap().as_bytes())
                .unwrap();
        }
        child.wait_with_output().unwrap()
    }

    fn hook(&self, event: &str, payload: Value) -> Output {
        self.spawn_hook(event, payload).wait_with_output().unwrap()
    }

    fn spawn_hook(&self, event: &str, mut payload: Value) -> Child {
        payload["cwd"] = json!(self.project);
        let child_id = payload
            .get("agent_id")
            .and_then(Value::as_str)
            .or_else(|| payload.get("subagentId").and_then(Value::as_str));
        let label = child_id.map_or_else(
            || "codex".to_owned(),
            |child| {
                format!(
                    "child-{}",
                    &another_core::crypto::sha256_hex(child.as_bytes())[..12]
                )
            },
        );
        let grant = another::join_grants::issue(&self.home, &label, 600)
            .expect("issue hook actor join grant");
        let mut child = Command::new(BIN)
            .arg("--home")
            .arg(&self.home)
            .args(["hook", "run", event, "--client", "codex"])
            .env("ANOTHER_JOIN_GRANT_FILE", grant)
            .current_dir(&self.project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(serde_json::to_string(&payload).unwrap().as_bytes())
            .unwrap();
        child
    }

    fn start_root(&self, session: &str) -> Output {
        self.hook(
            "session-start",
            json!({"session_id":session,"hook_event_name":"SessionStart","source":"startup"}),
        )
    }

    fn concurrent_root_starts(&self, session: &str) -> (Output, Output) {
        let payload = json!({
            "session_id":session,
            "hook_event_name":"SessionStart",
            "source":"startup"
        });
        let first = self.spawn_hook("session-start", payload.clone());
        let second = self.spawn_hook("session-start", payload);
        (
            first.wait_with_output().unwrap(),
            second.wait_with_output().unwrap(),
        )
    }

    fn start_child(&self, session: &str, child: &str) -> Output {
        self.hook(
            "child-start",
            json!({"session_id":session,"agent_id":child,"hook_event_name":"SubagentStart"}),
        )
    }

    fn actor(&self, session: &str, child: Option<&str>) -> String {
        let store = Store::open(&self.home).unwrap();
        let actors = store.contract_actors().unwrap();
        actors
            .into_iter()
            .find(|actor| {
                actor.native_key.contains(session)
                    && child.is_some_and(|child| actor.native_key.contains(child))
                    || child.is_none()
                        && actor.native_key.contains(session)
                        && actor.parent_actor_id.is_none()
            })
            .unwrap()
            .name
    }

    fn unread(&self, agent: &str) -> u32 {
        Store::open(&self.home)
            .unwrap()
            .inbox(
                agent,
                InboxQuery {
                    unread_only: true,
                    limit: 20,
                    ..Default::default()
                },
            )
            .unwrap()
            .unread
    }

    fn operation_state(
        &self,
        session: &str,
        native_call: &str,
        path: &Path,
        patch: &str,
    ) -> Option<(Option<i64>, Option<String>)> {
        self.operation_state_with_prefix(session, native_call, path, patch, "inbox-patch/")
    }

    fn operation_state_with_prefix(
        &self,
        session: &str,
        native_call: &str,
        path: &Path,
        patch: &str,
        prefix: &str,
    ) -> Option<(Option<i64>, Option<String>)> {
        let store = Store::open(&self.home).unwrap();
        let actor = store
            .contract_actors()
            .unwrap()
            .into_iter()
            .find(|actor| actor.native_key.contains(session) && actor.parent_actor_id.is_none())
            .unwrap();
        let path = path.to_str().unwrap();
        let hash = sha256_hex(&serde_json::to_vec(&(native_call, path, patch)).unwrap());
        let admission = format!("{prefix}{hash}");
        let db = Connection::open_with_flags(
            self.home.join("another.db"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        db.query_row(
            "SELECT completed_at,result FROM actor_operations
             WHERE actor_id=?1 AND session_epoch=?2 AND call_id=?3",
            params![actor.actor_id, actor.session_epoch, admission],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .unwrap()
    }

    fn make_actor_stale(&self, session: &str, child: &str) {
        let actor = Store::open(&self.home)
            .unwrap()
            .contract_actors()
            .unwrap()
            .into_iter()
            .find(|actor| actor.native_key.contains(session) && actor.native_key.contains(child))
            .unwrap();
        let db = Connection::open(self.home.join("another.db")).unwrap();
        db.execute(
            "UPDATE contract_actors SET last_actor_activity_at=0, reminded_activity_at=NULL
             WHERE actor_id=?1",
            [actor.actor_id],
        )
        .unwrap();
    }

    fn send(&self, recipient: &str, subject: &str, body: &str) -> Value {
        let grant = another::join_grants::issue(&self.home, "codex-inbox-seeder", 600)
            .expect("issue seed actor join grant");
        let mut child = Command::new(BIN)
            .arg("--home")
            .arg(&self.home)
            .args(["adapter", "stdio", "--label", "codex-inbox-seeder"])
            .env("ANOTHER_JOIN_GRANT_FILE", grant)
            .current_dir(&self.project)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let request = json!({
            "major":1,
            "minor":0,
            "request_id":"seed-message",
            "operation":{"op":"send","to":recipient,"subject":subject,"body":body}
        });
        let mut input = child.stdin.take().unwrap();
        writeln!(input, "{request}").unwrap();
        drop(input);
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        let mut lines = stdout.lines();
        serde_json::from_str::<Value>(lines.next().unwrap()).unwrap();
        let response: Value = serde_json::from_str(lines.next().unwrap()).unwrap();
        assert_eq!(response["ok"], true, "{response}");
        response
    }
}

fn json_output(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "invalid JSON: {error}; stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn context(output: &Output) -> String {
    if output.stdout.is_empty() {
        return String::new();
    }
    let value = json_output(output);
    value["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn request(output: &Output) -> Value {
    let context = context(output);
    for line in context.lines() {
        let Some(start) = line.find('{') else {
            continue;
        };
        let Some(end) = line.rfind('}') else {
            continue;
        };
        if let Ok(value) = serde_json::from_str::<Value>(&line[start..=end]) {
            if value["request_path"].as_str().is_some() {
                return value;
            }
        }
    }
    panic!("no Codex inbox request in context: {context}");
}

fn page(output: &Output) -> Value {
    let context = context(output);
    for line in context.lines().rev() {
        if let Ok(value) = serde_json::from_str::<Value>(line.trim()) {
            if value["messages"].is_array() {
                return value;
            }
        }
    }
    panic!("no inbox page in context: {context}");
}

fn request_bytes(op: &str, token: &str) -> String {
    format!("{{\"op\":\"{op}\",\"attempt\":\"{token}\"}}\n")
}

fn ready_request_bytes(token: &str, generation: &str) -> String {
    format!("{{\"op\":\"ready\",\"attempt\":\"{token}\",\"generation\":\"{generation}\"}}\n")
}

fn patch_update(path: &Path, previous: &str, next: &str) -> String {
    format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-{}+{}*** End Patch\n",
        path.display(),
        previous,
        next
    )
}

fn patch_response(path: &Path) -> String {
    format!(
        "Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess. Updated the following files:\nM {}\n",
        path.display()
    )
}

fn assert_operation_is_pending(state: Option<(Option<i64>, Option<String>)>) {
    let (completed_at, result) = state.expect("the admitted operation row must exist");
    assert!(
        completed_at.is_none(),
        "operation completed too early: {result:?}"
    );
    assert!(
        result.is_none(),
        "operation result was set before Post: {result:?}"
    );
}

fn assert_operation_is_unknown(state: Option<(Option<i64>, Option<String>)>) {
    let (completed_at, result) = state.expect("the admitted operation row must exist");
    assert!(completed_at.is_some(), "operation was left pending");
    let result: Value =
        serde_json::from_str(&result.expect("completed result must be stored")).unwrap();
    assert_eq!(result["outcome"], "unknown", "{result}");
}

fn update_request(
    f: &Fixture,
    session: &str,
    child: &str,
    call: &str,
    path: &Path,
    previous: &str,
    next: &str,
) -> (Output, Output, String) {
    let patch = patch_update(path, previous, next);
    let pre = f.hook(
        "pre-edit",
        json!({
            "session_id":session,
            "agent_id":child,
            "tool_use_id":call,
            "hook_event_name":"PreToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":patch}
        }),
    );
    assert!(
        pre.status.success(),
        "{}",
        String::from_utf8_lossy(&pre.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&pre.stdout).contains("permissionDecision\":\"deny\""),
        "{}",
        String::from_utf8_lossy(&pre.stdout)
    );
    std::fs::write(path, next).unwrap();
    let post = f.hook(
        "post-tool",
        json!({
            "session_id":session,
            "agent_id":child,
            "tool_use_id":call,
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":patch},
            "tool_response":patch_response(path)
        }),
    );
    (pre, post, patch)
}

#[test]
fn codex_native_inbox_is_opt_in_private_bounded_and_generation_scoped() {
    let f = Fixture::new();
    let root_session = "codex-inbox-root-session";
    let child_one = "codex-inbox-child-one";
    let child_two = "codex-inbox-child-two";

    let default_status = f.cli(["adapter", "codex-inbox", "status"], None);
    assert!(
        default_status.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&default_status.stdout),
        String::from_utf8_lossy(&default_status.stderr)
    );
    let default_status = json_output(&default_status);
    assert_eq!(default_status["enabled"], false);
    let generation_off = default_status["generation"].clone();
    assert!(generation_off.is_null());

    let disabled_start = f.start_root(root_session);
    let disabled_context = context(&disabled_start);
    assert!(!disabled_context.contains("request_path"));

    let enable = f.cli(["adapter", "codex-inbox", "enable"], None);
    assert!(
        enable.status.success(),
        "{}",
        String::from_utf8_lossy(&enable.stderr)
    );
    let enabled = json_output(&enable);
    assert_eq!(enabled["enabled"], true);
    let generation_one = enabled["generation"].clone();
    assert!(!generation_one.is_null());
    assert_ne!(generation_one, generation_off);

    let (root_started, concurrent_root_started) = f.concurrent_root_starts(root_session);
    let root_request = request(&root_started);
    let concurrent_request = request(&concurrent_root_started);
    assert_eq!(
        root_request["request_path"],
        concurrent_request["request_path"]
    );
    assert_eq!(root_request["current"], "{\"op\":\"idle\"}");
    assert_eq!(concurrent_request["current"], "{\"op\":\"idle\"}");
    let root_path = PathBuf::from(root_request["request_path"].as_str().unwrap());
    assert!(root_path.is_absolute());
    let root_address = f.actor(root_session, None);
    assert_eq!(root_request["agent"], root_address);
    assert_eq!(concurrent_request["agent"], root_address);
    assert_eq!(
        std::fs::read_to_string(&root_path).unwrap(),
        "{\"op\":\"idle\"}\n"
    );
    let child_one_started = f.start_child(root_session, child_one);
    let child_one_request = request(&child_one_started);
    let child_one_path = PathBuf::from(child_one_request["request_path"].as_str().unwrap());
    let child_one_address = f.actor(root_session, Some(child_one));
    assert_eq!(child_one_request["agent"], child_one_address);
    let child_two_started = f.start_child(root_session, child_two);
    let child_two_request = request(&child_two_started);
    let child_two_path = PathBuf::from(child_two_request["request_path"].as_str().unwrap());
    let child_two_address = f.actor(root_session, Some(child_two));
    assert_eq!(child_two_request["agent"], child_two_address);
    assert_ne!(root_path, child_one_path);
    assert_ne!(child_one_path, child_two_path);
    assert_eq!(
        std::fs::read_to_string(&child_one_path).unwrap(),
        "{\"op\":\"idle\"}\n"
    );
    assert_eq!(
        std::fs::read_to_string(&child_two_path).unwrap(),
        "{\"op\":\"idle\"}\n"
    );

    f.make_actor_stale(root_session, child_two);
    std::fs::write(&child_two_path, "").unwrap();
    let empty_setup = f.start_child(root_session, child_two);
    assert!(empty_setup.status.success());
    let empty_output = json_output(&empty_setup);
    assert_eq!(
        empty_output["hookSpecificOutput"]["hookEventName"],
        "SubagentStart"
    );
    let empty_context = context(&empty_setup);
    assert!(empty_context.contains(
        "Another inbox unavailable. Ask the operator to check the private request directory."
    ));
    assert!(empty_context.contains("You were inactive. Release what you no longer need; re-check expired leases before writing."));
    assert!(!empty_context.contains("request_path"));
    assert!(!empty_context.contains("\"op\":\"idle\""));
    assert_eq!(std::fs::read_to_string(&child_two_path).unwrap(), "");

    let root_secret = "ROOT_ONLY_INBOX_SECRET";
    let child_secret = "CHILD_ONE_INBOX_SECRET";
    let sibling_secret = "CHILD_TWO_INBOX_SECRET";
    f.send(&root_address, "root synthetic", root_secret);
    let child_bodies = (0..7)
        .map(|index| format!("{child_secret}_{index}_{}", "x".repeat(850)))
        .collect::<Vec<_>>();
    for (index, body) in child_bodies.iter().enumerate() {
        f.send(
            &child_one_address,
            &format!("child one synthetic {index}"),
            body,
        );
    }
    f.send(&child_two_address, "child two synthetic", sibling_secret);

    let startup_again = f.start_root(root_session);
    let startup_context = context(&startup_again);
    assert!(startup_context.contains("request_path"));
    assert!(!startup_context.contains(root_secret));
    assert!(!startup_context.contains(child_secret));
    assert_eq!(
        std::fs::read_to_string(&root_path).unwrap(),
        "{\"op\":\"idle\"}\n"
    );

    let root_idle = "{\"op\":\"idle\"}\n".to_owned();
    let root_read = request_bytes("inbox", &sha256_hex(b"root-read-one"));
    let (_, root_post, _) = update_request(
        &f,
        root_session,
        "",
        "root-read-one",
        &root_path,
        &root_idle,
        &root_read,
    );
    let root_page = page(&root_post);
    assert_eq!(root_page["agent"], root_address);
    assert!(root_post
        .stdout
        .windows(root_secret.len())
        .any(|w| w == root_secret.as_bytes()));
    assert!(!String::from_utf8_lossy(&root_post.stdout).contains(child_secret));
    assert_eq!(
        f.unread(&root_address),
        1,
        "inbox reads never acknowledge mail"
    );

    let current_root = std::fs::read_to_string(&root_path).unwrap();
    let startup_preserves = f.start_root(root_session);
    assert_eq!(std::fs::read_to_string(&root_path).unwrap(), current_root);
    assert!(!String::from_utf8_lossy(&startup_preserves.stdout).contains(root_secret));

    let one_idle = std::fs::read_to_string(&child_one_path).unwrap();
    let one_request = request_bytes("inbox", &sha256_hex(b"child-one-read-one"));
    let (_, one_post, one_patch) = update_request(
        &f,
        root_session,
        child_one,
        "child-one-read-one",
        &child_one_path,
        &one_idle,
        &one_request,
    );
    let one_page = page(&one_post);
    assert_eq!(one_page["agent"], child_one_address);
    assert_eq!(one_page["unread"], 7);
    assert_eq!(one_page["has_more"], true);
    let entries = one_page["messages"].as_array().unwrap();
    assert_eq!(entries.len(), 5);
    let expected_ids = Store::open(&f.home)
        .unwrap()
        .inbox(
            &child_one_address,
            InboxQuery {
                unread_only: true,
                limit: 5,
                ..Default::default()
            },
        )
        .unwrap()
        .messages
        .into_iter()
        .map(|entry| entry.message.message_id)
        .collect::<Vec<_>>();
    let page_ids = entries
        .iter()
        .map(|entry| entry["id"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert_eq!(
        page_ids, expected_ids,
        "first page must be first five unread"
    );
    let returned_body_bytes = entries
        .iter()
        .filter_map(|entry| entry["body"].as_str())
        .map(str::len)
        .sum::<usize>();
    assert!(
        returned_body_bytes <= 2400,
        "{returned_body_bytes} bytes returned"
    );
    assert!(entries
        .iter()
        .any(|entry| entry["omitted"] == "hook size limit"));
    assert!(String::from_utf8_lossy(&one_post.stdout).contains(child_secret));
    assert!(!String::from_utf8_lossy(&one_post.stdout).contains(root_secret));
    assert!(!String::from_utf8_lossy(&one_post.stdout).contains(sibling_secret));
    assert_eq!(
        f.unread(&child_one_address),
        7,
        "inbox reads never acknowledge mail"
    );

    let repeated = f.hook(
        "post-tool",
        json!({
            "session_id":root_session,
            "agent_id":child_one,
            "tool_use_id":"child-one-read-one",
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":one_patch},
            "tool_response":patch_response(&child_one_path)
        }),
    );
    assert!(!String::from_utf8_lossy(&repeated.stdout).contains(child_secret));

    let child_two_wrong_pre = f.hook(
        "pre-edit",
        json!({
            "session_id":root_session,
            "agent_id":child_two,
            "tool_use_id":"sibling-wrong-path",
            "hook_event_name":"PreToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":patch_update(&child_one_path,&one_request,&root_read)}
        }),
    );
    assert!(String::from_utf8_lossy(&child_two_wrong_pre.stdout)
        .contains("Inbox reads require one canonical whole-line Update to your own request file."));
    assert!(std::fs::read_to_string(&child_one_path).unwrap() == one_request);

    let missing_call = f.hook(
        "post-tool",
        json!({
            "session_id":root_session,
            "agent_id":child_one,
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":one_patch},
            "tool_response":patch_response(&child_one_path)
        }),
    );
    assert!(!String::from_utf8_lossy(&missing_call.stdout).contains(child_secret));
    let missing_child = f.hook(
        "post-tool",
        json!({
            "session_id":root_session,
            "tool_use_id":"missing-child-id",
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":one_patch},
            "tool_response":patch_response(&child_one_path)
        }),
    );
    assert!(!String::from_utf8_lossy(&missing_child.stdout).contains(child_secret));

    let altered_read = request_bytes("inbox", &sha256_hex(b"child-one-altered"));
    let altered_patch = patch_update(&child_one_path, &one_request, &altered_read);
    let altered_pre = f.hook(
        "pre-edit",
        json!({
            "session_id":root_session,
            "agent_id":child_one,
            "tool_use_id":"child-one-altered",
            "hook_event_name":"PreToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":altered_patch}
        }),
    );
    assert!(!String::from_utf8_lossy(&altered_pre.stdout).contains("permissionDecision\":\"deny\""));
    std::fs::write(&child_one_path, &altered_read).unwrap();
    let altered_post = f.hook(
        "post-tool",
        json!({
            "session_id":root_session,
            "agent_id":child_one,
            "tool_use_id":"child-one-altered",
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":one_patch},
            "tool_response":patch_response(&child_one_path)
        }),
    );
    assert!(!String::from_utf8_lossy(&altered_post.stdout).contains(child_secret));
    assert_eq!(f.unread(&child_one_address), 7);

    let unknown_read = request_bytes("inbox", &sha256_hex(b"child-one-unknown"));
    let unknown_patch = patch_update(&child_one_path, &altered_read, &unknown_read);
    let unknown_pre = f.hook(
        "pre-edit",
        json!({
            "session_id":root_session,
            "agent_id":child_one,
            "tool_use_id":"child-one-unknown",
            "hook_event_name":"PreToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":unknown_patch}
        }),
    );
    assert!(!String::from_utf8_lossy(&unknown_pre.stdout).contains("permissionDecision\":\"deny\""));
    std::fs::write(&child_one_path, &unknown_read).unwrap();
    let unknown_post = f.hook(
        "post-tool",
        json!({
            "session_id":root_session,
            "agent_id":child_one,
            "tool_use_id":"child-one-unknown",
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":unknown_patch},
            "tool_response":"Exit code: 0\nWall time: 0 seconds\nOutput:\nNo changes.\n"
        }),
    );
    assert!(!String::from_utf8_lossy(&unknown_post.stdout).contains(child_secret));

    let next_request = request_bytes("inbox", &sha256_hex(b"child-one-read-two"));
    let (_, next_post, _) = update_request(
        &f,
        root_session,
        child_one,
        "child-one-read-two",
        &child_one_path,
        &unknown_read,
        &next_request,
    );
    assert!(String::from_utf8_lossy(&next_post.stdout).contains(child_secret));
    let superseded = f.hook(
        "post-tool",
        json!({
            "session_id":root_session,
            "agent_id":child_one,
            "tool_use_id":"child-one-unknown",
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":unknown_patch},
            "tool_response":patch_response(&child_one_path)
        }),
    );
    assert!(!String::from_utf8_lossy(&superseded.stdout).contains(child_secret));
    assert_eq!(f.unread(&child_one_address), 7);

    let mismatch_request = request_bytes("inbox", &sha256_hex(b"child-one-bytes-mismatch"));
    let mismatch_patch = patch_update(&child_one_path, &next_request, &mismatch_request);
    let mismatch_pre = f.hook(
        "pre-edit",
        json!({
            "session_id":root_session,
            "agent_id":child_one,
            "tool_use_id":"child-one-bytes-mismatch",
            "hook_event_name":"PreToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":mismatch_patch}
        }),
    );
    assert!(
        !String::from_utf8_lossy(&mismatch_pre.stdout).contains("permissionDecision\":\"deny\"")
    );
    std::fs::write(&child_one_path, "{\"op\":\"idle\"}\n").unwrap();
    let mismatched_post = f.hook(
        "post-tool",
        json!({
            "session_id":root_session,
            "agent_id":child_one,
            "tool_use_id":"child-one-bytes-mismatch",
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":mismatch_patch},
            "tool_response":patch_response(&child_one_path)
        }),
    );
    assert!(!String::from_utf8_lossy(&mismatched_post.stdout).contains(child_secret));
    std::fs::write(&child_one_path, &mismatch_request).unwrap();
    let replay_after_restore = f.hook(
        "post-tool",
        json!({
            "session_id":root_session,
            "agent_id":child_one,
            "tool_use_id":"child-one-bytes-mismatch",
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":mismatch_patch},
            "tool_response":patch_response(&child_one_path)
        }),
    );
    assert!(!String::from_utf8_lossy(&replay_after_restore.stdout).contains(child_secret));
    assert_eq!(f.unread(&child_one_address), 7);

    let pending_request = request_bytes("inbox", &sha256_hex(b"root-pending-at-disable"));
    let pending_patch = patch_update(&root_path, &root_read, &pending_request);
    let pending_pre = f.hook(
        "pre-edit",
        json!({
            "session_id":root_session,
            "tool_use_id":"root-pending-at-disable",
            "hook_event_name":"PreToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":pending_patch}
        }),
    );
    assert!(!String::from_utf8_lossy(&pending_pre.stdout).contains("permissionDecision\":\"deny\""));
    std::fs::write(&root_path, &pending_request).unwrap();
    assert_operation_is_pending(f.operation_state(
        root_session,
        "root-pending-at-disable",
        &root_path,
        &pending_patch,
    ));

    let default_disabled = f.cli(["adapter", "codex-inbox", "disable"], None);
    assert!(default_disabled.status.success());
    let disabled = json_output(&default_disabled);
    assert_eq!(disabled["enabled"], false);
    let disabled_status = json_output(&f.cli(["adapter", "codex-inbox", "status"], None));
    assert_eq!(disabled_status["enabled"], false);
    let disabled_post = f.hook(
        "post-tool",
        json!({
            "session_id":root_session,
            "tool_use_id":"root-pending-at-disable",
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":pending_patch},
            "tool_response":patch_response(&root_path)
        }),
    );
    assert!(!String::from_utf8_lossy(&disabled_post.stdout).contains(root_secret));
    assert_eq!(f.unread(&root_address), 1);
    assert_operation_is_unknown(f.operation_state(
        root_session,
        "root-pending-at-disable",
        &root_path,
        &pending_patch,
    ));

    let reenabled = f.cli(["adapter", "codex-inbox", "enable"], None);
    assert!(reenabled.status.success());
    let generation_two = json_output(&reenabled)["generation"].clone();
    assert_ne!(generation_two, generation_one);

    let root_two_request = request(&f.start_root(root_session));
    let root_two_path = PathBuf::from(root_two_request["request_path"].as_str().unwrap());
    assert_ne!(root_two_path, root_path);
    let root_two_idle = std::fs::read_to_string(&root_two_path).unwrap();
    let pending_two = request_bytes("inbox", &sha256_hex(b"root-pending-after-enable"));
    let pending_two_patch = patch_update(&root_two_path, &root_two_idle, &pending_two);
    let pending_two_pre = f.hook(
        "pre-edit",
        json!({
            "session_id":root_session,
            "tool_use_id":"root-pending-after-enable",
            "hook_event_name":"PreToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":pending_two_patch}
        }),
    );
    assert!(
        !String::from_utf8_lossy(&pending_two_pre.stdout).contains("permissionDecision\":\"deny\"")
    );
    std::fs::write(&root_two_path, &pending_two).unwrap();
    assert_operation_is_pending(f.operation_state(
        root_session,
        "root-pending-after-enable",
        &root_two_path,
        &pending_two_patch,
    ));

    let disabled_again = f.cli(["adapter", "codex-inbox", "disable"], None);
    assert!(disabled_again.status.success());
    let reenabled_again = f.cli(["adapter", "codex-inbox", "enable"], None);
    assert!(reenabled_again.status.success());
    let generation_three = json_output(&reenabled_again)["generation"].clone();
    assert_ne!(generation_three, generation_two);

    let first_post_after_enable = f.hook(
        "post-tool",
        json!({
            "session_id":root_session,
            "tool_use_id":"root-pending-after-enable",
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":pending_two_patch},
            "tool_response":patch_response(&root_two_path)
        }),
    );
    assert!(!String::from_utf8_lossy(&first_post_after_enable.stdout).contains(root_secret));
    assert_operation_is_unknown(f.operation_state(
        root_session,
        "root-pending-after-enable",
        &root_two_path,
        &pending_two_patch,
    ));

    let stale = f.hook(
        "pre-edit",
        json!({
            "session_id":root_session,
            "tool_use_id":"old-generation",
            "hook_event_name":"PreToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":patch_update(&root_path,&root_read,&request_bytes("inbox",&sha256_hex(b"stale")))}
        }),
    );
    assert!(String::from_utf8_lossy(&stale.stdout)
        .contains("Inbox reads require one canonical whole-line Update to your own request file."));
    let new_root = request(&f.start_root(root_session));
    assert_ne!(new_root["request_path"], root_two_request["request_path"]);
    assert!(!String::from_utf8_lossy(&startup_preserves.stdout).contains(root_secret));
    assert_eq!(f.unread(&root_address), 1);
}

#[test]
fn codex_inbox_and_ready_work_roundtrip_on_one_request_file() {
    use another_core::{AdmitItem, ProposeItem, QueueCaller, QueueKind};

    let f = Fixture::new();
    let session = "codex-ready-roundtrip";
    let inbox_secret = "PRIVATE_INBOX_ROUNDTRIP_BODY";

    let store = Store::open(&f.home).unwrap();
    for (scope, title, body, done_when) in [
        (
            "alpha",
            "alpha admitted synthetic task",
            "PRIVATE_QUEUE_WORK_NOTES_ALPHA",
            "roundtrip verified",
        ),
        (
            "beta",
            "beta excluded synthetic task",
            "PRIVATE_QUEUE_WORK_NOTES_BETA",
            "must remain excluded",
        ),
    ] {
        let item = store
            .queue_propose(
                &QueueCaller::Owner,
                ProposeItem {
                    title: title.into(),
                    body: body.into(),
                    scope: Some(scope.into()),
                    done_when: Some(done_when.into()),
                    kind: QueueKind::Work,
                },
            )
            .unwrap();
        store
            .queue_admit(&QueueCaller::Owner, &item.label, AdmitItem::default())
            .unwrap();
    }

    let claude_only_enable = f.cli(
        ["adapter", "native-ready", "enable", "--scope", "alpha"],
        None,
    );
    assert!(
        claude_only_enable.status.success(),
        "{}",
        String::from_utf8_lossy(&claude_only_enable.stderr)
    );
    let claude_only_marker =
        PathBuf::from(json_output(&claude_only_enable)["marker"].as_str().unwrap());
    let claude_only_generation = claude_only_marker.file_stem().unwrap().to_str().unwrap();

    let inbox_enable = f.cli(["adapter", "codex-inbox", "enable"], None);
    assert!(
        inbox_enable.status.success(),
        "{}",
        String::from_utf8_lossy(&inbox_enable.stderr)
    );
    let claude_only_started = f.start_root(session);
    assert!(claude_only_started.status.success());
    let claude_only_context = context(&claude_only_started);
    assert!(!claude_only_context.contains(claude_only_generation));
    assert!(!claude_only_context.contains("alpha admitted synthetic task"));
    let claude_only_setup = request(&claude_only_started);
    let request_path = PathBuf::from(claude_only_setup["request_path"].as_str().unwrap());
    let actor = f.actor(session, None);
    assert_eq!(claude_only_setup["agent"], actor);
    f.send(&actor, "private synthetic inbox", inbox_secret);

    let ready_enable = f.cli(
        [
            "adapter",
            "native-ready",
            "enable",
            "--scope",
            "alpha",
            "--include-codex",
        ],
        None,
    );
    assert!(
        ready_enable.status.success(),
        "{}",
        String::from_utf8_lossy(&ready_enable.stderr)
    );
    let ready_enable_json = json_output(&ready_enable);
    let marker_path = PathBuf::from(ready_enable_json["marker"].as_str().unwrap());
    let generation = marker_path.file_stem().unwrap().to_str().unwrap();
    assert_eq!(generation.len(), 32);
    assert!(generation
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));
    assert_eq!(
        std::fs::read_to_string(&marker_path).unwrap(),
        "another.native-ready/1\n"
    );

    let started = f.start_root(session);
    assert!(started.status.success());
    let startup_context = context(&started);
    assert!(startup_context.contains(generation), "startup should provide only the active generation needed for a ready request: {startup_context}");
    assert!(!startup_context.contains("alpha admitted synthetic task"));
    assert!(!startup_context.contains("PRIVATE_QUEUE_WORK_NOTES_ALPHA"));
    let setup = request(&started);
    assert_eq!(setup["agent"], actor);
    assert_eq!(setup["request_path"], request_path.to_str().unwrap());

    let idle = std::fs::read_to_string(&request_path).unwrap();
    let inbox_one = request_bytes("inbox", &sha256_hex(b"ready-roundtrip-inbox-one"));
    let (_, inbox_one_post, _) = update_request(
        &f,
        session,
        "",
        "ready-roundtrip-inbox-one",
        &request_path,
        &idle,
        &inbox_one,
    );
    assert!(String::from_utf8_lossy(&inbox_one_post.stdout).contains(inbox_secret));
    assert!(
        !String::from_utf8_lossy(&inbox_one_post.stdout).contains("alpha admitted synthetic task")
    );

    let ready_one = ready_request_bytes(&sha256_hex(b"ready-roundtrip-ready-one"), generation);
    let (_, ready_one_post, ready_one_patch) = update_request(
        &f,
        session,
        "",
        "ready-roundtrip-ready-one",
        &request_path,
        &inbox_one,
        &ready_one,
    );
    let ready_output = String::from_utf8_lossy(&ready_one_post.stdout);
    assert!(
        ready_output.contains("alpha admitted synthetic task"),
        "{ready_output}"
    );
    assert!(
        !ready_output.contains("beta excluded synthetic task"),
        "{ready_output}"
    );
    assert!(
        !ready_output.contains("PRIVATE_QUEUE_WORK_NOTES_ALPHA"),
        "{ready_output}"
    );
    assert!(!ready_output.contains(inbox_secret), "{ready_output}");
    let repeated_ready_post = f.hook(
        "post-tool",
        json!({
            "session_id":session,
            "tool_use_id":"ready-roundtrip-ready-one",
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":ready_one_patch},
            "tool_response":patch_response(&request_path)
        }),
    );
    assert!(!String::from_utf8_lossy(&repeated_ready_post.stdout)
        .contains("alpha admitted synthetic task"));

    let inbox_two = request_bytes("inbox", &sha256_hex(b"ready-roundtrip-inbox-two"));
    let (_, inbox_two_post, _) = update_request(
        &f,
        session,
        "",
        "ready-roundtrip-inbox-two",
        &request_path,
        &ready_one,
        &inbox_two,
    );
    assert!(String::from_utf8_lossy(&inbox_two_post.stdout).contains(inbox_secret));
    assert!(
        !String::from_utf8_lossy(&inbox_two_post.stdout).contains("alpha admitted synthetic task")
    );

    let ready_before_revoke =
        ready_request_bytes(&sha256_hex(b"ready-roundtrip-before-revoke"), generation);
    let (_, ready_before_revoke_post, _) = update_request(
        &f,
        session,
        "",
        "ready-roundtrip-before-revoke",
        &request_path,
        &inbox_two,
        &ready_before_revoke,
    );
    assert!(String::from_utf8_lossy(&ready_before_revoke_post.stdout)
        .contains("alpha admitted synthetic task"));

    let pending_ready =
        ready_request_bytes(&sha256_hex(b"ready-roundtrip-pending-revoke"), generation);
    let pending_ready_patch = patch_update(&request_path, &ready_before_revoke, &pending_ready);
    let pending_ready_pre = f.hook(
        "pre-edit",
        json!({
            "session_id":session,
            "tool_use_id":"ready-roundtrip-pending-revoke",
            "hook_event_name":"PreToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":pending_ready_patch}
        }),
    );
    assert!(!String::from_utf8_lossy(&pending_ready_pre.stdout)
        .contains("permissionDecision\":\"deny\""));
    std::fs::write(&request_path, &pending_ready).unwrap();
    assert_operation_is_pending(f.operation_state_with_prefix(
        session,
        "ready-roundtrip-pending-revoke",
        &request_path,
        &pending_ready_patch,
        "ready-patch/",
    ));

    // Revoke after Pre; the successful Post callback must close the admitted ready edit as unknown.
    let revoked = f.cli(["adapter", "native-ready", "disable"], None);
    assert!(
        revoked.status.success(),
        "{}",
        String::from_utf8_lossy(&revoked.stderr)
    );
    let revoked_post = f.hook(
        "post-tool",
        json!({
            "session_id":session,
            "tool_use_id":"ready-roundtrip-pending-revoke",
            "hook_event_name":"PostToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":pending_ready_patch},
            "tool_response":patch_response(&request_path)
        }),
    );
    let revoked_output = String::from_utf8_lossy(&revoked_post.stdout);
    assert!(
        !revoked_output.contains("alpha admitted synthetic task"),
        "{revoked_output}"
    );
    assert!(
        !revoked_output.contains("beta excluded synthetic task"),
        "{revoked_output}"
    );
    assert_operation_is_unknown(f.operation_state_with_prefix(
        session,
        "ready-roundtrip-pending-revoke",
        &request_path,
        &pending_ready_patch,
        "ready-patch/",
    ));

    let mail_only = request_bytes("inbox", "mail-after-revocation");
    let (_, mail_post, _) = update_request(
        &f,
        session,
        "",
        "mail-after-revocation",
        &request_path,
        &pending_ready,
        &mail_only,
    );
    let mail_output = String::from_utf8_lossy(&mail_post.stdout);
    assert!(mail_output.contains(inbox_secret));
    assert!(!mail_output.contains("alpha admitted synthetic task"));
    assert!(!mail_output.contains("beta excluded synthetic task"));

    let rotated = f.cli(
        [
            "adapter",
            "native-ready",
            "enable",
            "--scope",
            "beta",
            "--include-codex",
        ],
        None,
    );
    assert!(
        rotated.status.success(),
        "{}",
        String::from_utf8_lossy(&rotated.stderr)
    );
    let rotated_marker = PathBuf::from(json_output(&rotated)["marker"].as_str().unwrap());
    let rotated_generation = rotated_marker.file_stem().unwrap().to_str().unwrap();
    assert_ne!(generation, rotated_generation);
    let restarted = f.start_root(session);
    assert_eq!(
        request(&restarted)["request_path"],
        request_path.to_str().unwrap()
    );
    assert!(context(&restarted).contains(rotated_generation));
    assert!(!context(&restarted).contains("alpha admitted synthetic task"));

    let stale_request =
        ready_request_bytes(&sha256_hex(b"ready-roundtrip-stale-generation"), generation);
    let stale_patch = patch_update(&request_path, &mail_only, &stale_request);
    let stale_pre = f.hook(
        "pre-edit",
        json!({
            "session_id":session,
            "tool_use_id":"ready-roundtrip-stale-generation",
            "hook_event_name":"PreToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":stale_patch}
        }),
    );
    assert!(String::from_utf8_lossy(&stale_pre.stdout).contains("permissionDecision\":\"deny\""));
    assert_eq!(std::fs::read_to_string(&request_path).unwrap(), mail_only);

    let beta_request = ready_request_bytes(
        &sha256_hex(b"ready-roundtrip-beta-generation"),
        rotated_generation,
    );
    let (_, beta_post, _) = update_request(
        &f,
        session,
        "",
        "ready-roundtrip-beta-generation",
        &request_path,
        &mail_only,
        &beta_request,
    );
    let beta_output = String::from_utf8_lossy(&beta_post.stdout);
    assert!(
        beta_output.contains("beta excluded synthetic task"),
        "{beta_output}"
    );
    assert!(
        !beta_output.contains("alpha admitted synthetic task"),
        "{beta_output}"
    );
    assert!(
        !beta_output.contains("PRIVATE_QUEUE_WORK_NOTES_BETA"),
        "{beta_output}"
    );
    assert!(!beta_output.contains(inbox_secret), "{beta_output}");

    let inbox_after_revoke =
        request_bytes("inbox", &sha256_hex(b"ready-roundtrip-inbox-after-revoke"));
    let (_, inbox_after_revoke_post, _) = update_request(
        &f,
        session,
        "",
        "inbox-after-revoke",
        &request_path,
        &beta_request,
        &inbox_after_revoke,
    );
    assert!(String::from_utf8_lossy(&inbox_after_revoke_post.stdout).contains(inbox_secret));
    assert!(!String::from_utf8_lossy(&inbox_after_revoke_post.stdout)
        .contains("alpha admitted synthetic task"));
}
