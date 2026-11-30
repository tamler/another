#![cfg(unix)]

use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

use another_core::{InboxQuery, Store};
use serde_json::{json, Value};

const BIN: &str = env!("CARGO_BIN_EXE_another");
const DRAFT: &str =
    r#"{"id":"job-1","subject":"Synthetic handoff","body":"The outbox test message."}"#;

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

    fn hook(&self, event: &str, mut payload: Value) -> Output {
        payload["cwd"] = json!(self.project);
        self.cli(["hook", "run", event, "--client", "claude"], Some(payload))
    }

    fn write_pair(&self, session: &str, call: &str, path: &Path, content: &str) -> Output {
        self.write_pair_with_mode(session, call, path, content, None)
    }

    fn write_pair_with_mode(
        &self,
        session: &str,
        call: &str,
        path: &Path,
        content: &str,
        mode: Option<u32>,
    ) -> Output {
        let input = json!({"file_path":path,"content":content});
        let pre = self.hook(
            "pre-edit",
            json!({
                "session_id":session,
                "tool_use_id":call,
                "hook_event_name":"PreToolUse",
                "tool_name":"Write",
                "tool_input":input
            }),
        );
        assert!(
            pre.status.success(),
            "{}",
            String::from_utf8_lossy(&pre.stderr)
        );
        assert!(
            !String::from_utf8_lossy(&pre.stdout).contains("\"permissionDecision\":\"deny\""),
            "{} (path: {}, hook log: {})",
            String::from_utf8_lossy(&pre.stdout),
            path.display(),
            std::fs::read_to_string(self.home.join("logs/hooks.log")).unwrap_or_default()
        );
        let response_type = if path.exists() { "update" } else { "create" };
        std::fs::write(path, content).unwrap();
        if let Some(mode) = mode {
            let mut permissions = std::fs::metadata(path).unwrap().permissions();
            permissions.set_mode(mode);
            std::fs::set_permissions(path, permissions).unwrap();
        }
        self.hook(
            "post-tool",
            json!({
                "session_id":session,
                "tool_use_id":call,
                "hook_event_name":"PostToolUse",
                "tool_name":"Write",
                "tool_input":input,
                "tool_response":{"type":response_type,"filePath":path,"content":content}
            }),
        )
    }

    fn actor(&self, session: &str) -> String {
        let store = Store::open(&self.home).unwrap();
        store
            .contract_actors()
            .unwrap()
            .into_iter()
            .find(|actor| actor.native_key.contains(session))
            .unwrap()
            .name
    }

    fn unread(&self, recipient: &str) -> u32 {
        let store = Store::open(&self.home).unwrap();
        store
            .inbox(
                recipient,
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

fn hook_context(output: &Output) -> String {
    let value: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!(
            "hook did not return JSON: {e}: stdout={} stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    });
    value["hookSpecificOutput"]["additionalContext"]
        .as_str()
        .unwrap_or_default()
        .to_owned()
}

fn submit(id: &str, sha256: &str, attempt: &str) -> String {
    serde_json::to_string(&json!({"op":"send","id":id,"sha256":sha256,"attempt":attempt})).unwrap()
}

#[test]
fn native_outbox_sends_only_explicit_successful_authorized_submissions() {
    let f = Fixture::new();
    let sender_session = "outbox-sender-session";
    let recipient_session = "outbox-recipient-session";
    let wrong_session = "outbox-wrong-session";
    let draft_file = f.project.join("draft-trigger.txt");
    let receiver_file = f.project.join("receiver-trigger.txt");
    for (session, call, path) in [
        (sender_session, "sender-register", &draft_file),
        (recipient_session, "recipient-register", &receiver_file),
    ] {
        let output = f.write_pair(session, call, path, "registration");
        assert!(output.status.success());
    }
    let sender = f.actor(sender_session);
    let recipient = f.actor(recipient_session);

    let allow = f.cli(
        [
            "adapter".into(),
            "outbox".into(),
            "allow".into(),
            "--from".into(),
            sender.clone(),
            "--to".into(),
            recipient.clone(),
        ],
        None,
    );
    assert!(
        allow.status.success(),
        "{}",
        String::from_utf8_lossy(&allow.stderr)
    );
    let grant: Value = serde_json::from_slice(&allow.stdout).unwrap();
    assert_eq!(grant["from"], sender);
    assert_eq!(grant["to"], recipient);
    let grant_id = grant["grant_id"].as_str().unwrap();
    let draft_path = PathBuf::from(grant["draft"].as_str().unwrap());
    let submit_path = PathBuf::from(grant["submit"].as_str().unwrap());

    let draft_receipt = f.write_pair_with_mode(
        sender_session,
        "draft-create",
        &draft_path,
        DRAFT,
        Some(0o664),
    );
    assert!(draft_receipt.status.success());
    let draft_context = hook_context(&draft_receipt);
    let draft_hash = another_core::crypto::sha256_hex(DRAFT.as_bytes());
    assert!(draft_context.contains(&draft_hash), "{draft_context}");
    assert_eq!(f.unread(&recipient), 0, "a draft must never send mail");

    let repeated_allow = f.cli(
        [
            "adapter".into(),
            "outbox".into(),
            "allow".into(),
            "--from".into(),
            sender.clone(),
            "--to".into(),
            recipient.clone(),
        ],
        None,
    );
    assert!(
        repeated_allow.status.success(),
        "stdout={} stderr={}",
        String::from_utf8_lossy(&repeated_allow.stdout),
        String::from_utf8_lossy(&repeated_allow.stderr)
    );
    let repeated_grant: Value = serde_json::from_slice(&repeated_allow.stdout).unwrap();
    assert_eq!(repeated_grant["grant_id"], grant_id);

    let read = f.hook(
        "post-tool",
        json!({
            "session_id":sender_session,
            "tool_use_id":"ordinary-read",
            "hook_event_name":"PostToolUse",
            "tool_name":"Read",
            "tool_input":{"file_path":submit_path},
            "tool_response":{"type":"text","file":{"filePath":submit_path,"content":submit("job-1",&draft_hash,"read-only"),"startLine":1,"numLines":1,"totalLines":1}}
        }),
    );
    assert!(read.status.success());
    assert_eq!(f.unread(&recipient), 0, "an ordinary Read must not send");

    let first_submit = submit("job-1", &draft_hash, "attempt-1");
    let wrong_input = json!({"file_path":submit_path,"content":first_submit});
    let wrong_pre = f.hook(
        "pre-edit",
        json!({
            "session_id":wrong_session,"tool_use_id":"wrong-actor-write",
            "hook_event_name":"PreToolUse","tool_name":"Write","tool_input":wrong_input
        }),
    );
    assert!(String::from_utf8_lossy(&wrong_pre.stdout).contains("deny"));
    let wrong_session_end = f.hook(
        "session-end",
        json!({"session_id":wrong_session,"hook_event_name":"SessionEnd"}),
    );
    assert!(wrong_session_end.status.success());
    assert_eq!(
        f.unread(&recipient),
        0,
        "another actor cannot use this grant"
    );

    let first = f.write_pair(sender_session, "send-1", &submit_path, &first_submit);
    let first_context = hook_context(&first);
    let receipt: Value = serde_json::from_str(&first_context)
        .unwrap_or_else(|e| panic!("send did not return a JSON receipt: {e}: {first_context}"));
    let message_id = receipt["message_id"].as_str().unwrap();
    assert_eq!(f.unread(&recipient), 1);

    let retry = f.write_pair(
        sender_session,
        "send-retry",
        &submit_path,
        &submit("job-1", &draft_hash, "attempt-2"),
    );
    let retry_context = hook_context(&retry);
    let retry_receipt: Value = serde_json::from_str(&retry_context).unwrap();
    assert_eq!(retry_receipt["message_id"], message_id, "{retry_context}");
    assert_eq!(
        f.unread(&recipient),
        1,
        "retry must not create a second delivery"
    );

    let changed_draft = r#"{"id":"job-2","subject":"Changed draft","body":"Updated body."}"#;
    let changed = f.write_pair(sender_session, "draft-update", &draft_path, changed_draft);
    let changed_hash = another_core::crypto::sha256_hex(changed_draft.as_bytes());
    assert!(hook_context(&changed).contains(&changed_hash));
    let changed_hash_submit = f.write_pair(
        sender_session,
        "changed-hash-submit",
        &submit_path,
        &submit("job-2", &draft_hash, "attempt-changed"),
    );
    assert!(!hook_context(&changed_hash_submit).contains("message_id"));
    assert_eq!(f.unread(&recipient), 1, "a stale draft hash cannot send");

    let no_pre_content = submit("job-2", &changed_hash, "attempt-no-pre");
    std::fs::write(&submit_path, &no_pre_content).unwrap();
    let no_pre = f.hook(
        "post-tool",
        json!({
            "session_id":sender_session,
            "tool_use_id":"submit-without-pre",
            "hook_event_name":"PostToolUse",
            "tool_name":"Write",
            "tool_input":{"file_path":submit_path,"content":no_pre_content},
            "tool_response":{"type":"create","filePath":submit_path,"content":no_pre_content}
        }),
    );
    assert!(!String::from_utf8_lossy(&no_pre.stdout).contains("message_id"));
    assert_eq!(
        f.unread(&recipient),
        1,
        "a Post without its Pre cannot send"
    );

    let failed_call = "failed-submit";
    let failed_input =
        json!({"file_path":submit_path,"content":submit("job-2",&changed_hash,"attempt-failed")});
    let pre = f.hook(
        "pre-edit",
        json!({
            "session_id":sender_session,"tool_use_id":failed_call,
            "hook_event_name":"PreToolUse","tool_name":"Write","tool_input":failed_input
        }),
    );
    assert!(pre.status.success());
    let failed = f.hook(
        "post-tool",
        json!({
            "session_id":sender_session,"tool_use_id":failed_call,
            "hook_event_name":"PostToolUseFailure","failure_type":"error",
            "tool_name":"Write","tool_input":failed_input
        }),
    );
    assert!(!String::from_utf8_lossy(&failed.stdout).contains("message_id"));
    assert_eq!(f.unread(&recipient), 1, "a failed Write cannot send");

    let revoke = f.cli(
        [
            "adapter".into(),
            "outbox".into(),
            "revoke".into(),
            grant_id.to_owned(),
        ],
        None,
    );
    assert!(
        revoke.status.success(),
        "{}",
        String::from_utf8_lossy(&revoke.stderr)
    );
    let revoked_content = submit("job-2", &changed_hash, "attempt-revoked");
    let revoked_input = json!({"file_path":submit_path,"content":revoked_content});
    let revoked_pre = f.hook(
        "pre-edit",
        json!({
            "session_id":sender_session,"tool_use_id":"revoked-submit",
            "hook_event_name":"PreToolUse","tool_name":"Write","tool_input":revoked_input
        }),
    );
    assert!(String::from_utf8_lossy(&revoked_pre.stdout).contains("deny"));
    let revoked_post = f.hook(
        "post-tool",
        json!({
            "session_id":sender_session,"tool_use_id":"revoked-submit",
            "hook_event_name":"PostToolUse","tool_name":"Write","tool_input":revoked_input,
            "tool_response":{"type":"update","filePath":submit_path,"content":revoked_content}
        }),
    );
    assert!(!String::from_utf8_lossy(&revoked_post.stdout).contains("message_id"));
    assert_eq!(
        f.unread(&recipient),
        1,
        "revocation prevents later delivery"
    );
}
