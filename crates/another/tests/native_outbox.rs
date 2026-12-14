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
        self.cli_with_grant(args, input, None)
    }

    fn cli_with_grant<I, S>(&self, args: I, input: Option<Value>, grant: Option<PathBuf>) -> Output
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = Command::new(BIN);
        command.env_remove("ANOTHER_JOIN_GRANT_FILE");
        if let Some(path) = grant {
            command.env("ANOTHER_JOIN_GRANT_FILE", path);
        }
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
        self.hook_as("claude", event, payload)
    }

    fn hook_as(&self, client: &str, event: &str, mut payload: Value) -> Output {
        payload["cwd"] = json!(self.project);
        let grant = if !matches!(event, "idle" | "session-end" | "post-tool") {
            native_join_grant(&self.home, client, &payload)
        } else {
            None
        };
        self.cli_with_grant(
            ["hook", "run", event, "--client", client],
            Some(payload),
            grant,
        )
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

fn native_join_grant(home: &Path, client: &str, payload: &Value) -> Option<PathBuf> {
    let session = [
        "session_id",
        "sessionId",
        "conversation_id",
        "conversationId",
    ]
    .iter()
    .find_map(|key| payload.get(key).and_then(Value::as_str))?;
    let child = ["agent_id", "subagentId", "subagent_id"]
        .iter()
        .find_map(|key| payload.get(key).and_then(Value::as_str));
    let store = Store::open(home).ok()?;
    let actors = store.contract_actors().ok()?;
    let native_key = if let Some(child) = child {
        let root_key = json!([client, session, null]).to_string();
        if !actors.iter().any(|actor| actor.native_key == root_key) {
            return None;
        }
        let name = format!(
            "child-{}",
            &another_core::crypto::sha256_hex(child.as_bytes())[..12]
        );
        let child_key = json!([client, session, child]).to_string();
        if actors.iter().any(|actor| actor.native_key == child_key) {
            return None;
        }
        name
    } else {
        let key = json!([client, session, null]).to_string();
        if actors.iter().any(|actor| actor.native_key == key) {
            return None;
        }
        client.to_owned()
    };
    Some(another::join_grants::issue(home, &native_key, 600).unwrap())
}

fn patch_add(path: &Path, content: &str) -> String {
    format!(
        "*** Begin Patch\n*** Add File: {}\n+{}*** End Patch\n",
        path.display(),
        content
    )
}

fn patch_update(path: &Path, previous: &str, content: &str) -> String {
    format!(
        "*** Begin Patch\n*** Update File: {}\n@@\n-{}+{}*** End Patch\n",
        path.display(),
        previous,
        content
    )
}

fn codex_response(path: &Path, operation: char) -> String {
    let kind = if operation == 'A' { "A" } else { "M" };
    format!(
        "Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess. Updated the following files:\n{kind} {}\n",
        path.display()
    )
}

fn codex_event(
    f: &Fixture,
    event: &str,
    session: &str,
    call: &str,
    patch: &str,
    response: Option<&str>,
) -> Output {
    let mut payload = json!({
        "session_id":session,
        "tool_use_id":call,
        "hook_event_name":if event == "pre-edit" {"PreToolUse"} else {"PostToolUse"},
        "tool_name":"apply_patch",
        "tool_input":{"command":patch}
    });
    if let Some(response) = response {
        payload["tool_response"] = json!(response);
    }
    f.hook_as("codex", event, payload)
}

fn assert_codex_admitted(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&output.stdout).contains("permissionDecision\":\"deny\""),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
}

fn assert_codex_denied(output: &Output, reason: &str) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("permissionDecision\":\"deny\""), "{stdout}");
    assert!(stdout.contains(reason), "expected {reason:?} in {stdout}");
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

#[test]
fn codex_apply_patch_outbox_requires_verified_success_and_exact_patch_receipts() {
    let f = Fixture::new();
    let sender_session = "codex-outbox-sender-session";
    let recipient_session = "codex-outbox-recipient-session";
    let codex_registration = f.project.join("codex-registration.txt");
    let codex_registration_content = "registered\n";
    let registration_patch = patch_add(&codex_registration, codex_registration_content);
    let registration_pre = codex_event(
        &f,
        "pre-edit",
        sender_session,
        "codex-register-pre",
        &registration_patch,
        None,
    );
    assert!(
        registration_pre.status.success(),
        "{}",
        String::from_utf8_lossy(&registration_pre.stderr)
    );
    std::fs::write(&codex_registration, codex_registration_content).unwrap();
    let registration_post = codex_event(
        &f,
        "post-tool",
        sender_session,
        "codex-register-pre",
        &registration_patch,
        Some(&codex_response(&codex_registration, 'A')),
    );
    assert!(registration_post.status.success());

    let receiver_registration = f.project.join("receiver-registration.txt");
    let receiver = f.write_pair(
        recipient_session,
        "receiver-register",
        &receiver_registration,
        "registered",
    );
    assert!(receiver.status.success());
    let sender = f.actor(sender_session);
    let recipient = f.actor(recipient_session);
    let allow = f.cli(
        [
            "adapter".into(),
            "outbox".into(),
            "allow".into(),
            "--from".into(),
            sender,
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
    let draft_path = PathBuf::from(grant["draft"].as_str().unwrap());
    let submit_path = PathBuf::from(grant["submit"].as_str().unwrap());

    let draft = format!("{DRAFT}\n");
    let draft_patch = patch_add(&draft_path, &draft);
    let draft_pre = codex_event(
        &f,
        "pre-edit",
        sender_session,
        "codex-draft-add",
        &draft_patch,
        None,
    );
    assert!(draft_pre.status.success());
    assert!(
        !String::from_utf8_lossy(&draft_pre.stdout).contains("permissionDecision\":\"deny\""),
        "{}",
        String::from_utf8_lossy(&draft_pre.stdout)
    );
    std::fs::write(&draft_path, &draft).unwrap();
    let draft_post = codex_event(
        &f,
        "post-tool",
        sender_session,
        "codex-draft-add",
        &draft_patch,
        Some(&codex_response(&draft_path, 'A')),
    );
    assert!(draft_post.status.success());
    let draft_hash = another_core::crypto::sha256_hex(draft.as_bytes());
    let draft_context = hook_context(&draft_post);
    assert!(draft_context.contains(&draft_hash), "{draft_context}");
    assert_eq!(f.unread(&recipient), 0);

    let wrong_preimage = "not-the-existing-draft\n";
    let existing_add = codex_event(
        &f,
        "pre-edit",
        sender_session,
        "codex-add-existing",
        &draft_patch,
        None,
    );
    assert_codex_denied(&existing_add, "outbox Add requires a new file");
    let wrong_patch = patch_update(&draft_path, wrong_preimage, &draft);
    let wrong_pre = codex_event(
        &f,
        "pre-edit",
        sender_session,
        "codex-wrong-preimage",
        &wrong_patch,
        None,
    );
    assert_codex_denied(
        &wrong_pre,
        "outbox Update must replace the exact previous line",
    );
    assert_eq!(f.unread(&recipient), 0);

    let first_submit = format!("{}\n", submit("job-1", &draft_hash, "attempt-1"));
    let add_submit = patch_add(&submit_path, &first_submit);
    let unrelated = f.project.join("mixed-patch-side-effect.txt");
    let mixed_patch = format!(
        "*** Begin Patch\n*** Add File: {}\n+{}*** Add File: {}\n+side effect\n*** End Patch\n",
        submit_path.display(),
        first_submit,
        unrelated.display()
    );
    let mixed_pre = codex_event(
        &f,
        "pre-edit",
        sender_session,
        "codex-submit-add",
        &mixed_patch,
        None,
    );
    assert_codex_denied(
        &mixed_pre,
        "Outbox edits require one canonical Add or whole-line Update",
    );

    let extra_key_pre = f.hook_as(
        "codex",
        "pre-edit",
        json!({
            "session_id":sender_session,
            "tool_use_id":"codex-submit-add",
            "hook_event_name":"PreToolUse",
            "tool_name":"apply_patch",
            "tool_input":{"command":add_submit,"path":submit_path}
        }),
    );
    assert_codex_denied(
        &extra_key_pre,
        "Outbox edits require one canonical Add or whole-line Update",
    );

    let first_pre = codex_event(
        &f,
        "pre-edit",
        sender_session,
        "codex-submit-add",
        &add_submit,
        None,
    );
    assert_codex_admitted(&first_pre);
    std::fs::write(&submit_path, &first_submit).unwrap();
    let unknown_response = "Exit code: 0\nWall time: 0 seconds\nOutput:\nDone.\n";
    let first_post = codex_event(
        &f,
        "post-tool",
        sender_session,
        "codex-submit-add",
        &add_submit,
        Some(unknown_response),
    );
    let first_context = hook_context(&first_post);
    let first_receipt: Value = serde_json::from_str(&first_context).unwrap();
    assert_eq!(first_receipt["outbox"], "no_receipt", "{first_context}");
    assert_eq!(
        f.unread(&recipient),
        0,
        "unverified first response must not send"
    );

    let retry_submit = format!("{}\n", submit("job-1", &draft_hash, "attempt-2"));
    let retry_patch = patch_update(&submit_path, &first_submit, &retry_submit);
    let retry_pre = codex_event(
        &f,
        "pre-edit",
        sender_session,
        "codex-submit-retry",
        &retry_patch,
        None,
    );
    assert_codex_admitted(&retry_pre);
    std::fs::write(&submit_path, &retry_submit).unwrap();
    let retry_post = codex_event(
        &f,
        "post-tool",
        sender_session,
        "codex-submit-retry",
        &retry_patch,
        Some(&codex_response(&submit_path, 'M')),
    );
    let retry_context = hook_context(&retry_post);
    let retry_receipt: Value = serde_json::from_str(&retry_context).unwrap();
    let message_id = retry_receipt["message_id"].as_str().unwrap();
    assert_eq!(f.unread(&recipient), 1, "verified retry should send once");

    let third_submit = format!("{}\n", submit("job-1", &draft_hash, "attempt-3"));
    let third_patch = patch_update(&submit_path, &retry_submit, &third_submit);
    let third_pre = codex_event(
        &f,
        "pre-edit",
        sender_session,
        "codex-submit-retry-again",
        &third_patch,
        None,
    );
    assert_codex_admitted(&third_pre);
    std::fs::write(&submit_path, &third_submit).unwrap();
    let third_post = codex_event(
        &f,
        "post-tool",
        sender_session,
        "codex-submit-retry-again",
        &third_patch,
        Some(&codex_response(&submit_path, 'M')),
    );
    let third_context = hook_context(&third_post);
    let third_receipt: Value = serde_json::from_str(&third_context).unwrap();
    assert_eq!(third_receipt["message_id"], message_id);
    assert_eq!(
        f.unread(&recipient),
        1,
        "same logical ID cannot duplicate mail"
    );

    let altered_submit = format!("{}\n", submit("job-1", &draft_hash, "attempt-altered"));
    let admitted_patch = patch_update(&submit_path, &third_submit, &altered_submit);
    let altered_pre = codex_event(
        &f,
        "pre-edit",
        sender_session,
        "codex-submit-altered",
        &admitted_patch,
        None,
    );
    assert_codex_admitted(&altered_pre);
    std::fs::write(&submit_path, &altered_submit).unwrap();
    let altered_post = codex_event(
        &f,
        "post-tool",
        sender_session,
        "codex-submit-altered",
        &patch_update(&submit_path, &third_submit, &third_submit),
        Some(&codex_response(&submit_path, 'M')),
    );
    let altered_context = hook_context(&altered_post);
    let altered_receipt: Value = serde_json::from_str(&altered_context).unwrap();
    assert_eq!(altered_receipt["outbox"], "no_receipt", "{altered_context}");
    assert_eq!(f.unread(&recipient), 1);
}

/// Gemini PR #329 P0-2: a session without the grant cannot reach another actor's outbox
/// files with any writing tool. Only the canonical whole-file `Write` is recognized as an
/// outbox write; every other edit that targets the outbox is refused, for every client,
/// and takes no file lease there.
#[test]
fn every_writing_tool_is_refused_on_an_outbox_file_unless_it_is_the_canonical_write() {
    let f = Fixture::new();
    let sender_session = "outbox-guard-sender";
    let recipient_session = "outbox-guard-recipient";
    let intruder_session = "outbox-guard-intruder";
    for (session, call) in [
        (sender_session, "sender-register"),
        (recipient_session, "recipient-register"),
        (intruder_session, "intruder-register"),
    ] {
        let path = f.project.join(format!("{session}.txt"));
        assert!(f
            .write_pair(session, call, &path, "registration")
            .status
            .success());
    }
    let grok_session = "outbox-guard-grok";
    let grok_start = f.hook_as("grok", "session-start", json!({"sessionId":grok_session}));
    assert!(
        grok_start.status.success(),
        "{}",
        String::from_utf8_lossy(&grok_start.stderr)
    );
    let grok_register = f.hook_as(
        "grok",
        "pre-edit",
        json!({
            "sessionId":grok_session,"tool_use_id":"grok-register",
            "tool_name":"Write",
            "tool_input":{"file_path":f.project.join("grok.txt"),"content":"registration"}
        }),
    );
    assert!(
        !String::from_utf8_lossy(&grok_register.stdout).contains("deny"),
        "{}",
        String::from_utf8_lossy(&grok_register.stdout)
    );
    let allow = f.cli(
        [
            "adapter".into(),
            "outbox".into(),
            "allow".into(),
            "--from".into(),
            f.actor(sender_session),
            "--to".into(),
            f.actor(recipient_session),
        ],
        None,
    );
    assert!(
        allow.status.success(),
        "{}",
        String::from_utf8_lossy(&allow.stderr)
    );
    let grant: Value = serde_json::from_slice(&allow.stdout).unwrap();
    let draft_path = PathBuf::from(grant["draft"].as_str().unwrap());
    let submit_path = PathBuf::from(grant["submit"].as_str().unwrap());

    let leases_before = Store::open(&f.home).unwrap().right_leases().unwrap().len();
    let mut attempts = Vec::new();
    for (client, session) in [("claude", intruder_session), ("grok", grok_session)] {
        for target in [&draft_path, &submit_path] {
            attempts.push((
                client,
                session,
                "Edit",
                json!({"file_path":target,"old_string":"a","new_string":"b"}),
            ));
            attempts.push((
                client,
                session,
                "MultiEdit",
                json!({"file_path":target,"edits":[{"old_string":"a","new_string":"b"}]}),
            ));
            attempts.push((
                client,
                session,
                "NotebookEdit",
                json!({"notebook_path":target,"new_source":"b"}),
            ));
            // A Write that names the file through a non-canonical path.
            let detour = target
                .parent()
                .unwrap()
                .join("..")
                .join(target.parent().unwrap().file_name().unwrap())
                .join(target.file_name().unwrap());
            attempts.push((
                client,
                session,
                "Write",
                json!({"file_path":detour,"content":"{}"}),
            ));
        }
    }
    // The granted sender is held to the canonical Write too.
    attempts.push((
        "claude",
        sender_session,
        "Edit",
        json!({"file_path":draft_path,"old_string":"a","new_string":"b"}),
    ));
    for (n, (client, session, tool, input)) in attempts.into_iter().enumerate() {
        let output = f.hook_as(
            client,
            "pre-edit",
            json!({
                "session_id":session,"sessionId":session,"tool_use_id":format!("outbox-bypass-{n}"),
                "hook_event_name":"PreToolUse","tool_name":tool,"tool_input":input
            }),
        );
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            stdout.contains("permissionDecision\":\"deny\""),
            "{client} {tool} on the outbox was admitted: {input} -> {stdout} {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let leases_after = Store::open(&f.home).unwrap().right_leases().unwrap();
    assert_eq!(
        leases_after.len(),
        leases_before,
        "no outbox file lease was taken"
    );
}
