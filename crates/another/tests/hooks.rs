//! Hook packs: install/uninstall against a temporary HOME, and `another hook run`.
#[test]
fn participating_pre_edit_fails_open_on_unavailable_home() {
    let dir = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(["hook", "run", "pre-edit", "--client", "claude"])
        .env("ANOTHER_HOME", dir.path().join("absent"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(
        out.stdout.is_empty(),
        "pre-edit must fail open with empty stdout: {}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(!dir.path().join("absent/another.db").exists());
}
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

#[path = "common/cli.rs"]
mod cli;

use serde_json::{json, Value};

struct Env {
    _dir: tempfile::TempDir,
    home: PathBuf,
    another_home: PathBuf,
    repo: PathBuf,
}

impl Env {
    fn new() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let another_home = home.join(".another");
        let repo = dir.path().join("work").join("shop");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join("src")).unwrap();
        Env {
            _dir: dir,
            home,
            another_home,
            repo,
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = self.native_cmd(&["--unguarded-repair"]);
        c.args(args);
        c
    }

    fn native_cmd(&self, args: &[&str]) -> Command {
        let mut c = cli::another_cmd(&self.another_home);
        c.args(args).env("HOME", &self.home);
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).stdin(Stdio::null()).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "another {args:?}: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn hook(&self, event: &str, client: &str, stdin: &Value, extra_env: &[(&str, &str)]) -> String {
        self.run_hook(event, client, stdin, extra_env, client == "agy")
    }

    fn run_hook(
        &self,
        event: &str,
        client: &str,
        stdin: &Value,
        extra_env: &[(&str, &str)],
        native: bool,
    ) -> String {
        let args = ["hook", "run", event, "--client", client];
        let mut cmd = if native {
            self.native_cmd(&args)
        } else {
            self.cmd(&args)
        };
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(stdin.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "hook run must always exit 0");
        String::from_utf8(out.stdout).unwrap()
    }

    fn read(&self, rel: &str) -> Value {
        serde_json::from_str(&std::fs::read_to_string(self.home.join(rel)).unwrap()).unwrap()
    }

    fn backups(&self, rel: &str) -> usize {
        let path = self.home.join(rel);
        let name = path.file_name().unwrap().to_string_lossy().to_string();
        std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .filter(|e| {
                e.as_ref()
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(&format!("{name}.another-backup-"))
            })
            .count()
    }

    fn write(&self, rel: &str, value: &Value) {
        let path = self.home.join(rel);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_string_pretty(value).unwrap()).unwrap();
    }
}

fn commands(v: &Value) -> Vec<String> {
    let mut out = Vec::new();
    fn walk(v: &Value, out: &mut Vec<String>) {
        match v {
            Value::Object(m) => {
                if let Some(Value::String(c)) = m.get("command") {
                    out.push(c.clone());
                }
                m.values().for_each(|x| walk(x, out));
            }
            Value::Array(a) => a.iter().for_each(|x| walk(x, out)),
            _ => {}
        }
    }
    walk(v, &mut out);
    out
}

fn ours(v: &Value) -> usize {
    commands(v)
        .iter()
        .filter(|c| c.contains("another-hook.sh"))
        .count()
}

/// Entries Another installs in one client config: session start, prompt, session end,
/// post-tool, plus child start, stop and post-tool failure for Claude, Codex and Grok.
/// PreToolUse is never installed.
fn installed(rel: &str) -> usize {
    if rel.contains(".cursor") {
        4
    } else {
        7
    }
}

#[test]
fn claude_install_preserves_existing_config_and_is_idempotent() {
    let env = Env::new();
    let original = json!({
        "model": "some-model",
        "permissions": { "allow": ["Bash(ls)"] },
        "hooks": {
            "SessionStart": [{ "hooks": [{ "type": "command", "command": "echo mine" }] }],
            "PreToolUse": [{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "guard.sh" }] }]
        }
    });
    env.write(".claude/settings.json", &original);

    // Dry run writes nothing.
    let dry = env.ok(&[
        "--json",
        "hook",
        "install",
        "--client",
        "claude",
        "--dry-run",
    ]);
    let dry: Value = serde_json::from_str(&dry).unwrap();
    assert_eq!(dry["dry_run"], true);
    assert_eq!(env.read(".claude/settings.json"), original);
    assert!(!env.another_home.join("hooks/another-hook.sh").exists());

    env.ok(&["hook", "install", "--client", "claude"]);
    let after = env.read(".claude/settings.json");
    assert_eq!(after["model"], "some-model");
    assert_eq!(after["permissions"], original["permissions"]);
    // The user's own PreToolUse group is untouched; Another installs no PreToolUse hook.
    let pre = after["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre, original["hooks"]["PreToolUse"].as_array().unwrap());
    let post = after["hooks"]["PostToolUse"].as_array().unwrap();
    assert_eq!(post.len(), 1);
    assert!(
        post[0].get("matcher").is_none(),
        "post-tool runs after every tool"
    );
    assert!(post[0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .ends_with("post-tool --client claude"));
    let start = after["hooks"]["SessionStart"].as_array().unwrap();
    assert_eq!(
        start[0]["hooks"][0]["command"], "echo mine",
        "existing hook kept first"
    );
    assert_eq!(
        ours(&after),
        7,
        "SessionStart, SubagentStart, UserPromptSubmit, SessionEnd, Stop, PostToolUse, PostToolUseFailure"
    );
    assert!(commands(&after)
        .iter()
        .any(|c| c.ends_with("session-start --client claude")));
    assert_eq!(env.backups(".claude/settings.json"), 1);
    let script = env.another_home.join("hooks/another-hook.sh");
    let text = std::fs::read_to_string(&script).unwrap();
    assert!(text.starts_with("#!/bin/sh"));
    assert!(
        !text.contains("permissionDecision"),
        "wrapper must never emit a deny decision: {text}"
    );
    assert!(
        !text.contains("command -v another"),
        "PATH search can pick a hijacked another"
    );
    assert!(text.contains("$HOME/.local/bin/another"));
    assert!(text.contains("$HOME/.cargo/bin/another"));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(
            std::fs::metadata(&script).unwrap().permissions().mode() & 0o111,
            0o111
        );
    }

    // Second install: no change, no new backup.
    let again: Value =
        serde_json::from_str(&env.ok(&["--json", "hook", "install", "--client", "claude"]))
            .unwrap();
    assert!(again["changes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|c| c["change"] == "unchanged"));
    assert_eq!(env.read(".claude/settings.json"), after);
    assert_eq!(env.backups(".claude/settings.json"), 1);

    // Uninstall restores the original content exactly.
    env.ok(&["hook", "uninstall", "--client", "claude"]);
    assert_eq!(env.read(".claude/settings.json"), original);
    assert!(!script.exists(), "script removed when no client uses it");
}

#[test]
fn refuses_to_touch_invalid_or_foreign_files() {
    let env = Env::new();
    let path = env.home.join(".codex/hooks.json");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(&path, "{ not json").unwrap();
    let out = env.run(&["hook", "install", "--client", "codex,claude"]);
    assert!(!out.status.success());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
    // All-or-nothing: claude was not configured either.
    assert!(!env.home.join(".claude/settings.json").exists());

    env.write(
        ".grok/hooks/another.json",
        &json!({ "hooks": { "Stop": [] }, "owner": "someone" }),
    );
    let out = env.run(&["hook", "install", "--client", "grok"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not written by another"));
}

#[test]
fn installs_every_client_format() {
    let env = Env::new();
    env.write(
        ".cursor/hooks.json",
        &json!({ "version": 1, "hooks": { "afterFileEdit": [{ "command": "fmt.sh" }] } }),
    );
    let out: Value =
        serde_json::from_str(&env.ok(&["--json", "hook", "install", "--client", "all"])).unwrap();
    assert!(out["notes"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n.as_str().unwrap().contains("/hooks")));

    let codex = env.read(".codex/hooks.json");
    assert_eq!(ours(&codex), 7);
    assert!(codex["hooks"]["UserPromptSubmit"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .ends_with("prompt --client codex"));
    assert!(
        codex["hooks"].get("PreToolUse").is_none(),
        "no PreToolUse enforcement hook for Codex"
    );

    let grok = env.read(".grok/hooks/another.json");
    assert_eq!(ours(&grok), 7);
    assert_eq!(
        grok["hooks"]["SessionEnd"][0]["hooks"][0]["type"],
        "command"
    );
    assert!(
        grok["hooks"].get("PreToolUse").is_none(),
        "no PreToolUse enforcement hook for Grok"
    );

    let cursor = env.read(".cursor/hooks.json");
    assert_eq!(cursor["version"], 1);
    assert_eq!(ours(&cursor), 4);
    assert_eq!(cursor["hooks"]["afterFileEdit"][0]["command"], "fmt.sh");
    assert!(cursor["hooks"]["sessionStart"][0]["command"]
        .as_str()
        .unwrap()
        .ends_with("session-start --client cursor"));
    assert!(cursor["hooks"]["beforeSubmitPrompt"].is_array());
    assert!(cursor["hooks"]["postToolUse"][0]["command"]
        .as_str()
        .unwrap()
        .ends_with("post-tool --client cursor"));
    assert!(
        cursor["hooks"].get("preToolUse").is_none(),
        "no edit guard for Cursor"
    );

    let status: Value = serde_json::from_str(&env.ok(&["--json", "hook", "status"])).unwrap();
    assert!(status
        .as_array()
        .unwrap()
        .iter()
        .all(|r| r["installed"] == true));

    // Uninstalling one client keeps the shared script for the others.
    env.ok(&["hook", "uninstall", "--client", "grok"]);
    assert!(!env.home.join(".grok/hooks/another.json").exists());
    assert!(env.another_home.join("hooks/another-hook.sh").exists());
    env.ok(&["hook", "uninstall", "--client", "all"]);
    assert_eq!(
        env.read(".cursor/hooks.json"),
        json!({ "version": 1, "hooks": { "afterFileEdit": [{ "command": "fmt.sh" }] } })
    );
    assert!(!env.another_home.join("hooks/another-hook.sh").exists());
}

#[test]
fn agy_install_drift_and_uninstall_preserve_other_owners() {
    let env = Env::new();
    let run = |args: &[&str]| {
        let output = env.native_cmd(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    let rel = ".gemini/config/hooks.json";
    let original = json!({
        "cmux": {"SessionStart":[{"command":"cmux hook","timeout":10}]}
    });
    env.write(rel, &original);
    let original_bytes = std::fs::read(env.home.join(rel)).unwrap();
    run(&["hook", "install", "--client", "agy"]);
    let mut installed = env.read(rel);
    assert_eq!(installed["cmux"], original["cmux"]);
    assert_eq!(ours(&installed["another"]), 5);
    assert_eq!(env.backups(rel), 1);
    run(&["hook", "install", "--client", "agy"]);
    assert_eq!(env.backups(rel), 1);

    run(&["hook", "uninstall", "--client", "agy"]);
    assert_eq!(std::fs::read(env.home.join(rel)).unwrap(), original_bytes);

    run(&["hook", "install", "--client", "agy"]);
    installed["another"]["PreInvocation"][0]["timeout"] = json!(4);
    installed["cmux"]["enabled"] = json!(false);
    env.write(rel, &installed);
    let report: Value = serde_json::from_slice(&run(&["--json", "hook", "status"])).unwrap();
    let agy = report
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["client"] == "agy")
        .unwrap();
    assert_eq!(agy["installed"], true);
    assert!(agy["drift"]
        .as_array()
        .unwrap()
        .iter()
        .any(|entry| { entry.as_str().unwrap().contains("entries differ") }));

    run(&["hook", "uninstall", "--client", "agy"]);
    assert_eq!(env.read(rel), json!({"cmux":installed["cmux"]}));
}

#[test]
fn agy_hooks_register_capture_and_close() {
    use another_core::alerts::{AlertChannel, NewSubscription, SubscribeCaller};
    use another_core::{ParticipantProof, Store};

    let env = Env::new();
    let session = "agy-fixture";
    let start = json!({
        "hookEventName":"SessionStart",
        "conversationId":session,
        "cwd":"",
        "workspacePaths":[env.repo],
    });
    let store = Store::open(&env.another_home).unwrap();
    let start_output = env.hook(
        "session-start",
        "agy",
        &start,
        &[("CMUX_SURFACE_ID", "surface:1")],
    );
    assert_eq!(start_output.trim(), "{}");
    assert!(store.transport_sessions().unwrap().is_empty());

    let grant = env.another_home.join("adapters/v1/agy/participant.json");
    let participant: ParticipantProof =
        serde_json::from_slice(&std::fs::read(grant).unwrap()).unwrap();
    let key = json!(["agy", session, null]).to_string();
    let actor = store
        .resolve_registered_actor(&participant, &key)
        .unwrap()
        .actor;
    assert!(actor.closed_at.is_none());

    env.hook("prompt", "agy", &start, &[("HERDR_PANE_ID", "test:p1")]);
    assert!(store.transport_sessions().unwrap().is_empty());
    store
        .subscribe(
            &env.another_home,
            &SubscribeCaller::Owner,
            NewSubscription {
                label: "wake".into(),
                subscriber: Some(actor.name),
                events: vec!["lane.done".into()],
                scopes: vec!["all".into()],
                channels: vec![AlertChannel::Wake],
            },
        )
        .unwrap();
    env.hook("prompt", "agy", &start, &[("CMUX_SURFACE_ID", "surface:1")]);
    // Outside Herdr a subscribed session gets a resume row, never a terminal one.
    let sessions = store.transport_sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].transport, "resume");
    let prompt = env.hook(
        "prompt",
        "agy",
        &json!({
            "hookEventName":"PreInvocation", "conversationId":session, "cwd":env.repo,
        }),
        &[("HERDR_PANE_ID", "test:p1")],
    );
    assert_eq!(prompt.trim(), "{}");
    let sessions = store.transport_sessions().unwrap();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0].session_id, session);
    assert_eq!(sessions[0].transport, "herdr");
    assert_eq!(sessions[0].target, "test:p1");

    let stop = json!({
        "hookEventName":"Stop", "conversationId":session, "fullyIdle":true,
        "terminationReason":"NO_TOOL_CALL", "continuationActive":false,
    });
    let idle = env.hook("idle", "agy", &stop, &[]);
    assert_eq!(
        serde_json::from_str::<Value>(&idle).unwrap()["decision"],
        "stop"
    );

    let end = json!({"hookEventName":"SessionEnd", "conversationId":session});
    assert_eq!(env.hook("session-end", "agy", &end, &[]).trim(), "{}");
    assert!(store
        .resolve_registered_actor(&participant, &key)
        .unwrap()
        .actor
        .closed_at
        .is_some());
}

#[test]
fn idle_and_end_require_an_existing_native_actor() {
    use another_core::{ParticipantProof, Store};

    for client in ["claude", "codex", "cursor", "grok", "agy"] {
        let env = Env::new();
        let store = Store::open(&env.another_home).unwrap();
        let adapter = env.another_home.join("adapters/v1").join(client);
        let grant = adapter.join("participant.json");
        let input = |session: &str| {
            if client == "agy" {
                json!({"conversationId":session,"cwd":env.repo})
            } else {
                json!({"session_id":session,"cwd":env.repo})
            }
        };
        for event in ["idle", "session-end"] {
            env.run_hook(event, client, &input("unknown"), &[], true);
            assert!(!grant.exists(), "{client} enrolled on {event}");
        }

        env.run_hook("session-start", client, &input("known"), &[], true);
        let participant: ParticipantProof =
            serde_json::from_slice(&std::fs::read(grant).unwrap()).unwrap();
        for event in ["idle", "session-end"] {
            env.run_hook(event, client, &input("unknown"), &[], true);
            let key = json!([client, "unknown", null]).to_string();
            assert!(store.resolve_registered_actor(&participant, &key).is_err());
        }
        env.run_hook("session-end", client, &input("known"), &[], true);
        let key = json!([client, "known", null]).to_string();
        let closed = store
            .resolve_registered_actor(&participant, &key)
            .unwrap()
            .actor;
        assert!(closed.closed_at.is_some());
        env.run_hook("idle", client, &input("known"), &[], true);
        let after = store
            .resolve_registered_actor(&participant, &key)
            .unwrap()
            .actor;
        assert_eq!(after.closed_at, closed.closed_at);
        assert_eq!(after.session_epoch, closed.session_epoch);
    }
}

#[test]
fn setup_prints_instructions_and_appends_only_on_request() {
    let env = Env::new();
    let path = env.repo.join("AGENTS.md");
    let file = path.to_str().unwrap();
    std::fs::write(&path, "# Existing instructions").unwrap();
    let run = |args: &[&str]| {
        let output = env
            .native_cmd(args)
            .env("PATH", &env.repo)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout).unwrap()
    };
    let instructions = run(&["instructions"]);
    for command in ["inbox", "send", "reply", "ack", "hold", "hold release"] {
        assert!(instructions.contains(&format!("`another {command}")));
    }
    assert!(instructions.contains("at session start and between tasks"));
    assert!(run(&["setup"]).ends_with(&format!("\n\n{instructions}")));
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# Existing instructions"
    );
    assert!(
        run(&["setup", "--dry-run", "--append-instructions", file]).contains("Append instructions")
    );
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        "# Existing instructions"
    );
    let expected = format!("# Existing instructions\n\n{instructions}");
    for _ in 0..2 {
        assert!(run(&["setup", "--append-instructions", file]).contains(instructions.trim_end()));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), expected);
    }
}

#[cfg(unix)]
#[test]
fn setup_detects_runnable_harnesses_and_plans_before_writing() {
    use std::os::unix::fs::PermissionsExt;

    let env = Env::new();
    let bin = env.home.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    for name in ["agy", "codex", "cursor"] {
        std::fs::write(bin.join(name), "#!/bin/sh\nexit 0\n").unwrap();
    }
    for name in ["agy", "codex"] {
        std::fs::set_permissions(bin.join(name), std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let setup = |args: &[&str]| {
        cli::another_cmd(&env.another_home)
            .args(["--json", "setup"])
            .args(args)
            .env("HOME", &env.home)
            .env("PATH", &bin)
            .output()
            .unwrap()
    };
    let preview = setup(&["--dry-run"]);
    assert!(preview.status.success());
    let report: Value = serde_json::from_slice(&preview.stdout).unwrap();
    assert_eq!(report["changes"].as_array().unwrap().len(), 3);
    assert!(report["notes"][0].as_str().unwrap().contains("/hooks"));
    assert!(!env.home.join(".gemini").exists());
    assert!(!env.another_home.exists());

    let agy = env.home.join(".gemini/config/hooks.json");
    std::fs::create_dir_all(agy.parent().unwrap()).unwrap();
    std::fs::write(&agy, "{// invalid\n}").unwrap();
    assert!(!setup(&[]).status.success());
    assert!(!env.home.join(".codex").exists());
    assert!(!env.another_home.exists());
    assert_eq!(std::fs::read_to_string(&agy).unwrap(), "{// invalid\n}");

    let personal = json!({"matcher": "custom", "hooks": [{"type": "command", "command": "local"}]});
    let original = json!({"hooks": {"SessionStart": [personal]}});
    std::fs::write(&agy, original.to_string()).unwrap();
    let trust = env.home.join(".codex/config.toml");
    std::fs::create_dir_all(trust.parent().unwrap()).unwrap();
    let prior = "[projects.'/work/other']\ntrust_level = 'trusted'\n";
    std::fs::write(&trust, prior).unwrap();
    assert!(setup(&[]).status.success());
    assert_eq!(ours(&env.read(".gemini/config/hooks.json")), 5);
    assert_eq!(ours(&env.read(".codex/hooks.json")), 7);
    assert!(!env.home.join(".cursor").exists());
    let repeat = setup(&[]);
    assert!(repeat.status.success());
    assert_eq!(std::fs::read_to_string(trust).unwrap(), prior);
    assert!(
        env.read(".gemini/config/hooks.json")["hooks"]["SessionStart"]
            .as_array()
            .unwrap()
            .contains(&personal)
    );
    let report: Value = serde_json::from_slice(&repeat.stdout).unwrap();
    assert!(report["changes"]
        .as_array()
        .unwrap()
        .iter()
        .all(|change| change["change"] == "unchanged"));
}

#[cfg(unix)]
#[test]
fn setup_ignores_empty_path_entries_and_rejects_invalid_instruction_targets() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let env = Env::new();
    let agy = env.repo.join("agy");
    std::fs::write(&agy, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&agy, std::fs::Permissions::from_mode(0o755)).unwrap();
    let preview = || {
        let mut command = env.native_cmd(&["--json", "setup", "--dry-run"]);
        command.current_dir(&env.repo);
        command
    };
    for output in [
        preview().env_remove("PATH").output().unwrap(),
        preview().env("PATH", ":/missing:").output().unwrap(),
    ] {
        assert!(output.status.success());
        let report: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["changes"], json!([]));
    }

    let link = env.repo.join("AGENTS.md");
    symlink(&agy, &link).unwrap();
    let missing_parent = env.repo.join("missing/GEMINI.md");
    for path in [&link, &env.repo, &missing_parent] {
        for dry_run in [true, false] {
            let mut command = env.native_cmd(&["setup", "--append-instructions"]);
            command.arg(path).env("PATH", &env.repo);
            if dry_run {
                command.arg("--dry-run");
            }
            assert!(!command.output().unwrap().status.success());
            assert!(!env.home.join(".gemini").exists());
        }
    }
}

fn stdin_for(repo: &Path, session: &str) -> Value {
    json!({ "session_id": session, "cwd": repo.join("src"), "hook_event_name": "SessionStart" })
}

#[test]
fn hook_run_records_sessions_and_injects_a_capped_digest() {
    let env = Env::new();
    let repo = env.repo.to_str().unwrap();

    // First session start registers claude@shop from the git root of cwd.
    let digest = env.hook("session-start", "claude", &stdin_for(&env.repo, "s1"), &[]);
    assert!(
        digest.contains("Another: claude@shop has 0 unread"),
        "{digest}"
    );

    // Another agent mails it; the next prompt mentions it exactly once.
    env.ok(&[
        "agent",
        "register",
        "codex",
        "--program",
        "codex",
        "--project",
        repo,
    ]);
    env.ok(&[
        "send",
        "--from",
        "codex@shop",
        "--to",
        "claude@shop",
        "--subject",
        "Rebase please",
        "-i",
        "urgent",
        "--body",
        "secret body",
    ]);
    let notice = env.hook("prompt", "claude", &stdin_for(&env.repo, "s1"), &[]);
    assert!(
        notice.contains("1 new message(s) for claude@shop (1 urgent)"),
        "{notice}"
    );
    assert!(notice.contains("Rebase please"));
    assert!(!notice.contains("secret body"));
    assert_eq!(
        env.hook("prompt", "claude", &stdin_for(&env.repo, "s1"), &[]),
        ""
    );

    // A long backlog is capped.
    for i in 0..40 {
        env.ok(&[
            "send",
            "--from",
            "codex@shop",
            "--to",
            "claude@shop",
            "--subject",
            &format!("{i} {}", "x".repeat(200)),
        ]);
    }
    let digest = env.hook("session-start", "claude", &stdin_for(&env.repo, "s2"), &[]);
    assert!(digest.chars().count() <= 1501, "{}", digest.len());
    assert!(digest.contains("41 unread (1 urgent)"), "{digest}");

    // Holds are released at session end, which is recorded.
    env.ok(&[
        "hold",
        "acquire",
        "--agent",
        "claude@shop",
        "--project",
        repo,
        "src/**",
    ]);
    assert_eq!(
        env.hook("session-end", "claude", &stdin_for(&env.repo, "s2"), &[]),
        ""
    );
    let holds: Value = serde_json::from_str(&env.ok(&["--json", "holds"])).unwrap();
    assert!(holds.as_array().unwrap().is_empty());
    let feed: Value =
        serde_json::from_str(&env.ok(&["--json", "activity", "--kinds", "session"])).unwrap();
    let summaries: Vec<&str> = feed["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["summary"].as_str().unwrap())
        .collect();
    assert!(summaries.contains(&"claude@shop started a session (claude)"));
    assert!(summaries.contains(&"claude@shop ended a session (claude)"));
}

#[test]
fn cursor_and_grok_specifics() {
    let env = Env::new();
    let start = env.hook(
        "session-start",
        "cursor",
        &json!({ "conversation_id": "c1", "workspace_roots": [env.repo] }),
        &[],
    );
    assert!(start.trim().is_empty());
    let prompt = env.hook("prompt", "cursor", &json!({}), &[]);
    assert_eq!(
        serde_json::from_str::<Value>(prompt.trim()).unwrap()["continue"],
        true
    );

    // Grok running Claude's hook file acts as grok when no Grok pack is installed...
    let grok_stdin = json!({ "sessionId": "g1", "workspaceRoot": env.repo });
    let out = env.hook(
        "session-start",
        "claude",
        &grok_stdin,
        &[("GROK_HOOK_EVENT", "SessionStart")],
    );
    assert!(out.contains("grok@shop"), "{out}");
    // ...and stands down once the Grok pack is installed, so events run once.
    env.ok(&["hook", "install", "--client", "grok"]);
    let out = env.hook(
        "session-start",
        "claude",
        &grok_stdin,
        &[("GROK_HOOK_EVENT", "SessionStart")],
    );
    assert_eq!(out, "");
}

#[test]
fn grok_uses_shared_hook_when_its_wrapper_cannot_run() {
    let env = Env::new();
    env.ok(&["hook", "install", "--client", "grok"]);
    let wrapper = env.another_home.join("hooks/another-hook.sh");
    let fallback = || {
        let out = env.hook(
            "session-start",
            "claude",
            &json!({ "sessionId": "g1", "workspaceRoot": env.repo }),
            &[("GROK_HOOK_EVENT", "SessionStart")],
        );
        assert!(out.contains("grok@shop"), "{out}");
    };
    let mut config = env.read(".grok/hooks/another.json");
    let start = config["hooks"]
        .as_object_mut()
        .unwrap()
        .remove("SessionStart");
    env.write(".grok/hooks/another.json", &config);
    fallback();
    config["hooks"]["SessionStart"] = start.unwrap();
    let grok_home = env.home.join("Grok's hook home");
    std::fs::create_dir(&grok_home).unwrap();
    let grok_wrapper = grok_home.join("another-hook.sh");
    std::fs::copy(&wrapper, &grok_wrapper).unwrap();
    let executable = grok_wrapper.to_string_lossy().replace('\'', r"'\''");
    config["hooks"]["SessionStart"][0]["hooks"][0]["command"] =
        json!(format!("'{executable}' session-start --client grok"));
    env.write(".grok/hooks/another.json", &config);
    assert_eq!(
        env.hook(
            "session-start",
            "claude",
            &json!({ "sessionId": "g1", "workspaceRoot": env.repo }),
            &[("GROK_HOOK_EVENT", "SessionStart")],
        ),
        ""
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&grok_wrapper, std::fs::Permissions::from_mode(0o600)).unwrap();
        fallback();
    }
    std::fs::remove_file(&grok_wrapper).unwrap();
    fallback();
}

#[test]
fn grok_checks_the_exact_post_tool_event_before_skipping_the_shared_hook() {
    for (client, configured, fired, fallback) in [
        ("claude", "PostToolUse", "PostToolUseFailure", true),
        ("claude", "PostToolUseFailure", "PostToolUseFailure", false),
        ("claude", "PostToolUseFailure", "PostToolUse", true),
        ("claude", "PostToolUse", "PostToolUse", false),
        ("cursor", "PostToolUse", "PostToolUseFailure", true),
        ("cursor", "PostToolUseFailure", "PostToolUseFailure", false),
        ("claude", "PostToolUse", "UnexpectedEvent", false),
    ] {
        let env = Env::new();
        env.ok(&["hook", "install", "--client", "grok"]);
        let rel = ".grok/hooks/another.json";
        let mut config = env.read(rel);
        config["hooks"]
            .as_object_mut()
            .unwrap()
            .retain(|key, _| key == configured);
        env.write(rel, &config);

        env.hook(
            "post-tool",
            client,
            &json!({ "sessionId": "g1", "workspaceRoot": env.repo }),
            &[("GROK_HOOK_EVENT", fired)],
        );
        let agents = env.ok(&["agent", "list"]);
        assert_eq!(
            agents.contains("grok@shop"),
            fallback,
            "{client}, configured {configured}, fired {fired}: {agents}"
        );
    }
}

#[test]
fn uninstall_removes_wrapper_when_other_configs_do_not_name_it() {
    let env = Env::new();
    env.ok(&["hook", "install", "--client", "claude,codex"]);
    let wrapper = env.another_home.join("hooks/another-hook.sh");
    env.ok(&["hook", "uninstall", "--client", "claude"]);
    assert!(wrapper.is_file());
    env.write(
        ".cursor/hooks.json",
        &json!({"description": "another formerly used another-hook.sh", "hooks": {
            "sessionStart": [{"command": "'/old/.wyres/hooks/wyres-hook.sh' session-start"}]
        }}),
    );
    env.ok(&["hook", "uninstall", "--client", "codex"]);
    assert!(!wrapper.exists());
}

#[cfg(unix)]
#[test]
fn installed_wrapper_script_runs_under_sh() {
    let env = Env::new();
    env.ok(&["hook", "install", "--client", "codex"]);
    let codex = env.read(".codex/hooks.json");
    let command = codex["hooks"]["SessionStart"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .to_string();
    // Run exactly what Codex would run, with a minimal environment.
    let mut child = Command::new("/bin/sh")
        .arg("-c")
        .arg(&command)
        .env_clear()
        .env("HOME", &env.home)
        .env("PATH", "/usr/bin:/bin")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_for(&env.repo, "x").to_string().as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.trim().is_empty(), "{text}");
    // ANOTHER_HOME baked in at install time was used.
    assert!(env.another_home.join("another.db").exists());
}

#[cfg(unix)]
#[test]
fn deleted_recorded_exe_does_not_run_a_path_decoy() {
    let env = Env::new();
    env.ok(&["hook", "install", "--client", "codex"]);
    let script = env.another_home.join("hooks/another-hook.sh");
    let text = std::fs::read_to_string(&script).unwrap();
    let gone = env.home.join("gone-another");
    std::fs::write(&gone, "#!/bin/sh\necho GONE\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&gone, std::fs::Permissions::from_mode(0o755)).unwrap();
    let quoted = format!("'{}'", gone.display());
    let mut patched = String::new();
    let mut replaced = false;
    for line in text.lines() {
        if !replaced && line.starts_with("ANOTHER_BIN=") {
            patched.push_str(&format!("ANOTHER_BIN={quoted}\n"));
            replaced = true;
        } else {
            patched.push_str(line);
            patched.push('\n');
        }
    }
    assert!(replaced, "wrapper had no ANOTHER_BIN assignment");
    std::fs::write(&script, patched).unwrap();
    std::fs::remove_file(&gone).unwrap();

    let decoy_dir = env.home.join("decoy-bin");
    std::fs::create_dir_all(&decoy_dir).unwrap();
    let decoy = decoy_dir.join("another");
    let marker = env.home.join("decoy-ran");
    std::fs::write(
        &decoy,
        format!("#!/bin/sh\necho DECOY > '{}'\nexit 0\n", marker.display()),
    )
    .unwrap();
    std::fs::set_permissions(&decoy, std::fs::Permissions::from_mode(0o755)).unwrap();

    let path = format!("{}:/usr/bin:/bin", decoy_dir.display());
    let out = Command::new("/bin/sh")
        .arg(&script)
        .env_clear()
        .env("HOME", &env.home)
        .env("PATH", &path)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "wrapper must still exit 0: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        !marker.exists(),
        "PATH decoy must not run when the recorded exe is gone"
    );
    let status: Value = serde_json::from_str(&env.ok(&["--json", "hook", "status"])).unwrap();
    let notes: Vec<String> = status
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|r| r.get("note").and_then(|n| n.as_str()).map(str::to_string))
        .collect();
    assert!(
        notes
            .iter()
            .any(|n| n.contains("missing or not executable")),
        "{status}"
    );
}

#[cfg(unix)]
fn mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[cfg(unix)]
fn set_mode(path: &Path, m: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(m)).unwrap();
}

#[cfg(unix)]
#[test]
fn install_and_uninstall_preserve_config_permissions() {
    let env = Env::new();
    // Existing private configs for every client that shares a file with other settings.
    let fixtures = [
        (".claude/settings.json", json!({ "model": "x" }), 0o600),
        (".codex/hooks.json", json!({ "hooks": {} }), 0o600),
        (
            ".cursor/hooks.json",
            json!({ "version": 1, "hooks": {} }),
            0o640,
        ),
    ];
    for (rel, value, m) in &fixtures {
        env.write(rel, value);
        set_mode(&env.home.join(rel), *m);
    }

    env.ok(&["hook", "install", "--client", "all"]);
    for (rel, _, m) in &fixtures {
        let path = env.home.join(rel);
        assert_eq!(ours(&env.read(rel)), installed(rel), "{rel} installed");
        assert_eq!(mode(&path), *m, "{rel} keeps its mode after install");
    }
    // A config Another creates is private.
    assert_eq!(mode(&env.home.join(".grok/hooks/another.json")), 0o600);
    // The wrapper script is executable.
    assert_eq!(
        mode(&env.another_home.join("hooks/another-hook.sh")) & 0o111,
        0o111
    );

    env.ok(&["hook", "uninstall", "--client", "all"]);
    for (rel, value, m) in &fixtures {
        let path = env.home.join(rel);
        let after = env.read(rel);
        assert_eq!(ours(&after), 0, "{rel} cleaned");
        for (k, v) in value.as_object().unwrap() {
            if k != "hooks" {
                assert_eq!(&after[k], v, "{rel} keeps {k}");
            }
        }
        assert_eq!(mode(&path), *m, "{rel} keeps its mode after uninstall");
    }
    // No temp files left behind.
    for (rel, _, _) in &fixtures {
        let parent = env.home.join(rel).parent().unwrap().to_path_buf();
        let leftovers: Vec<_> = std::fs::read_dir(&parent)
            .unwrap()
            .filter_map(Result::ok)
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains("another-tmp"))
            .collect();
        assert!(leftovers.is_empty(), "{rel}: {leftovers:?}");
    }
}

#[test]
fn uninstall_sweeps_stale_temp_siblings_and_leaves_unrelated_files() {
    let env = Env::new();
    env.write(".claude/settings.json", &json!({ "model": "x" }));
    env.ok(&["hook", "install", "--client", "claude,grok"]);

    // Plant stale temp siblings across all uninstall paths:
    // 1. Updated config (.claude/settings.json)
    // 2. Deleted config (.grok/hooks/another.json)
    // 3. Deleted wrapper script ($ANOTHER_HOME/hooks/another-hook.sh)
    // 4. Unchanged/absent config (.codex/hooks.json)
    let claude_stale = env
        .home
        .join(".claude/settings.json.another-tmp.99999.0.deadbeef");
    let grok_stale = env
        .home
        .join(".grok/hooks/another.json.another-tmp.99999.0.deadbeef");
    let script_stale = env
        .another_home
        .join("hooks/another-hook.sh.another-tmp.99999.0.deadbeef");
    let codex_dir = env.home.join(".codex");
    std::fs::create_dir_all(&codex_dir).unwrap();
    let codex_stale = codex_dir.join("hooks.json.another-tmp.99999.0.deadbeef");

    for p in [&claude_stale, &grok_stale, &script_stale, &codex_stale] {
        std::fs::write(p, "stale").unwrap();
    }

    // Plant unrelated files that must survive uninstall.
    let claude_other_tmp = env
        .home
        .join(".claude/other.json.another-tmp.99999.0.deadbeef");
    let claude_unrelated = env.home.join(".claude/keep.txt");
    let grok_unrelated = env.home.join(".grok/hooks/keep.txt");
    let script_unrelated = env.another_home.join("hooks/keep.txt");
    let codex_unrelated = codex_dir.join("config.toml");
    for p in [
        &claude_other_tmp,
        &claude_unrelated,
        &grok_unrelated,
        &script_unrelated,
        &codex_unrelated,
    ] {
        std::fs::write(p, "keep").unwrap();
    }

    #[cfg(unix)]
    let (victim, stale_link) = {
        let victim = env.home.join(".grok/hooks/victim.txt");
        std::fs::write(&victim, "do-not-touch").unwrap();
        let link = env
            .home
            .join(".grok/hooks/another.json.another-tmp.66666.0.badc0ffe");
        std::os::unix::fs::symlink(&victim, &link).unwrap();
        (victim, link)
    };

    // Dry run must not sweep anything.
    env.ok(&["hook", "uninstall", "--client", "all", "--dry-run"]);
    for p in [&claude_stale, &grok_stale, &script_stale, &codex_stale] {
        assert!(p.exists(), "dry-run must not sweep {}", p.display());
    }

    env.ok(&["hook", "uninstall", "--client", "all"]);
    for p in [&claude_stale, &grok_stale, &script_stale, &codex_stale] {
        assert!(!p.exists(), "uninstall must sweep {}", p.display());
    }
    for p in [
        &claude_other_tmp,
        &claude_unrelated,
        &grok_unrelated,
        &script_unrelated,
        &codex_unrelated,
    ] {
        assert!(p.exists(), "unrelated file must remain: {}", p.display());
    }

    #[cfg(unix)]
    {
        assert!(std::fs::symlink_metadata(&stale_link)
            .unwrap()
            .file_type()
            .is_symlink());
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "do-not-touch");
    }
}

#[cfg(unix)]
#[test]
fn new_client_configs_are_private_and_symlinks_survive() {
    let env = Env::new();
    env.ok(&["hook", "install", "--client", "claude,codex,cursor"]);
    for rel in [
        ".claude/settings.json",
        ".codex/hooks.json",
        ".cursor/hooks.json",
    ] {
        assert_eq!(mode(&env.home.join(rel)), 0o600, "{rel}");
    }

    // A settings file symlinked from a dotfiles repo is edited in place, not replaced.
    let env = Env::new();
    let dotfiles = env.home.join("dotfiles");
    std::fs::create_dir_all(&dotfiles).unwrap();
    let real = dotfiles.join("claude-settings.json");
    std::fs::write(&real, "{\"theme\": \"dark\"}").unwrap();
    set_mode(&real, 0o600);
    std::fs::create_dir_all(env.home.join(".claude")).unwrap();
    let link = env.home.join(".claude/settings.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    env.ok(&["hook", "install", "--client", "claude"]);
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
    assert_eq!(v["theme"], "dark");
    assert_eq!(ours(&v), installed(".claude/settings.json"));
    assert_eq!(mode(&real), 0o600);
    env.ok(&["hook", "uninstall", "--client", "claude"]);
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(mode(&real), 0o600);
}

#[cfg(unix)]
#[test]
fn symlink_target_near_name_max_installs_and_uninstalls() {
    let env = Env::new();
    let dotfiles = env.home.join("dotfiles");
    std::fs::create_dir_all(&dotfiles).unwrap();

    // 250-byte basename: valid on NAME_MAX=255 filesystems, but appending a full suffix
    // verbatim exceeds NAME_MAX.
    let long_name = format!("{}.json", "a".repeat(245));
    let sibling_long_name = format!("{}b.json", "a".repeat(244));
    assert_eq!(long_name.len(), 250);
    assert_eq!(sibling_long_name.len(), 250);
    let real = dotfiles.join(&long_name);
    std::fs::write(&real, "{\"theme\": \"dark\"}").unwrap();
    set_mode(&real, 0o600);

    let target_hash = &another_core::crypto::sha256_hex(long_name.as_bytes())[..16];
    let sibling_hash = &another_core::crypto::sha256_hex(sibling_long_name.as_bytes())[..16];
    let stale_prefix = format!("{}.another-tmp-long.{target_hash}.", &long_name[..60]);
    let sibling_stale = dotfiles.join(format!(
        "{}.another-tmp-long.{sibling_hash}.99999.0.deadbeef",
        &sibling_long_name[..60]
    ));
    let unrelated = dotfiles.join("keep.txt");
    let victim = dotfiles.join("victim.txt");
    let stale_link = dotfiles.join(format!("{stale_prefix}66666.0.badc0ffe"));
    std::fs::write(&sibling_stale, "other-target-stale").unwrap();
    std::fs::write(&unrelated, "keep").unwrap();
    std::fs::write(&victim, "do-not-touch").unwrap();
    std::os::unix::fs::symlink(&victim, &stale_link).unwrap();

    std::fs::create_dir_all(env.home.join(".claude")).unwrap();
    let link = env.home.join(".claude/settings.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();

    let stale_install = dotfiles.join(format!("{stale_prefix}99999.0.deadbeef"));
    std::fs::write(&stale_install, "crashed-before-install").unwrap();

    env.ok(&["hook", "install", "--client", "claude"]);
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
    assert_eq!(v["theme"], "dark");
    assert_eq!(ours(&v), installed(".claude/settings.json"));
    assert_eq!(mode(&real), 0o600);
    assert!(
        !stale_install.exists(),
        "install must sweep stale temp for 250-byte symlink target"
    );
    assert!(
        sibling_stale.exists(),
        "stale temp for distinct 250-byte target must remain"
    );
    assert!(
        unrelated.exists(),
        "unrelated file must remain after install"
    );

    let stale_uninstall = dotfiles.join(format!("{stale_prefix}88888.1.cafebabe"));
    std::fs::write(&stale_uninstall, "crashed-before-uninstall").unwrap();

    env.ok(&["hook", "uninstall", "--client", "claude"]);
    assert!(std::fs::symlink_metadata(&link)
        .unwrap()
        .file_type()
        .is_symlink());
    let v: Value = serde_json::from_str(&std::fs::read_to_string(&real).unwrap()).unwrap();
    assert_eq!(v["theme"], "dark");
    assert_eq!(ours(&v), 0);
    assert_eq!(mode(&real), 0o600);
    assert!(
        !stale_uninstall.exists(),
        "uninstall must sweep stale temp for 250-byte symlink target"
    );

    // A second uninstall hits the unchanged path (`sweep_hook_temps`) and must also sweep
    // stale temps next to the canonical 250-byte target.
    let stale_unchanged = dotfiles.join(format!("{stale_prefix}77777.2.facefeed"));
    std::fs::write(&stale_unchanged, "crashed-on-unchanged").unwrap();
    env.ok(&["hook", "uninstall", "--client", "claude"]);
    assert!(
        !stale_unchanged.exists(),
        "unchanged uninstall must sweep stale temp for 250-byte symlink target"
    );

    assert!(
        sibling_stale.exists(),
        "stale temp for distinct 250-byte target must remain after uninstall"
    );
    assert!(
        unrelated.exists(),
        "unrelated file must remain after uninstall"
    );
    assert!(std::fs::symlink_metadata(&stale_link)
        .unwrap()
        .file_type()
        .is_symlink());
    assert_eq!(std::fs::read_to_string(&victim).unwrap(), "do-not-touch");
}

#[test]
fn hook_install_and_uninstall_preserve_backup_and_short_sibling_temp() {
    let env = Env::new();
    env.write(".claude/settings.json", &json!({ "model": "x" }));

    let backup = env.home.join(".claude/settings.json.another-tmp.backup");
    let short_rand = env
        .home
        .join(".claude/settings.json.another-tmp.123.0.abcd");
    let upper_hex = env
        .home
        .join(".claude/settings.json.another-tmp.123.0.DEADBEEF");
    let valid_stale = env
        .home
        .join(".claude/settings.json.another-tmp.99999.0.deadbeef");
    for p in [&backup, &short_rand, &upper_hex, &valid_stale] {
        std::fs::write(p, "data").unwrap();
    }

    env.ok(&["hook", "install", "--client", "claude"]);
    assert!(!valid_stale.exists(), "valid stale temp must be swept");
    assert!(
        backup.exists(),
        "settings.json.another-tmp.backup must survive install"
    );
    assert!(
        short_rand.exists(),
        "4-hex-digit suffix must survive install"
    );
    assert!(
        upper_hex.exists(),
        "uppercase hex suffix must survive install"
    );

    env.ok(&["hook", "uninstall", "--client", "claude"]);
    assert!(
        backup.exists(),
        "settings.json.another-tmp.backup must survive uninstall"
    );
    assert!(
        short_rand.exists(),
        "4-hex-digit suffix must survive uninstall"
    );
    assert!(
        upper_hex.exists(),
        "uppercase hex suffix must survive uninstall"
    );

    #[cfg(unix)]
    {
        let env = Env::new();
        let dotfiles = env.home.join("dotfiles");
        std::fs::create_dir_all(&dotfiles).unwrap();

        let long_name = format!("{}.json", "a".repeat(245));
        assert_eq!(long_name.len(), 250);
        let long_hash = &another_core::crypto::sha256_hex(long_name.as_bytes())[..16];
        let short_sibling = format!("{}.{long_hash}", &long_name[..60]);
        assert_eq!(short_sibling.len(), 77);

        let real = dotfiles.join(&long_name);
        std::fs::write(&real, "{\"theme\": \"dark\"}").unwrap();
        set_mode(&real, 0o600);

        let short_sibling_temp =
            dotfiles.join(format!("{short_sibling}.another-tmp.99999.0.deadbeef"));
        std::fs::write(&short_sibling_temp, "short-sibling-valid-temp").unwrap();

        std::fs::create_dir_all(env.home.join(".claude")).unwrap();
        let link = env.home.join(".claude/settings.json");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        env.ok(&["hook", "install", "--client", "claude"]);
        assert!(
            short_sibling_temp.exists(),
            "installing through 250-byte symlink must preserve 77-byte sibling's valid temp"
        );

        env.ok(&["hook", "uninstall", "--client", "claude"]);
        assert!(
            short_sibling_temp.exists(),
            "uninstalling through 250-byte symlink must preserve 77-byte sibling's valid temp"
        );
    }
}

/// Hook entries written by development builds from before the rename (DECISIONS D35).
fn legacy_command(event: &str, client: &str) -> String {
    format!("'/old/.wyres/hooks/wyres-hook.sh' {event} --client {client}")
}

#[test]
fn install_and_uninstall_clean_up_pre_rename_hooks() {
    let env = Env::new();
    let claude = json!({
        "hooks": {
            "SessionStart": [
                { "hooks": [{ "type": "command", "command": "echo mine" }] },
                { "hooks": [{ "type": "command", "command": legacy_command("session-start", "claude") }] }
            ],
            "UserPromptSubmit": [{ "hooks": [{ "type": "command", "command": legacy_command("prompt", "claude") }] }]
        }
    });
    env.write(".claude/settings.json", &claude);
    env.write(
        ".cursor/hooks.json",
        &json!({ "version": 1, "hooks": { "sessionStart": [{ "command": legacy_command("session-start", "cursor") }] } }),
    );
    env.write(
        ".grok/hooks/wyres.json",
        &json!({ "hooks": { "SessionStart": [{ "hooks": [{ "type": "command", "command": legacy_command("session-start", "grok") }] }] } }),
    );

    // Install migrates old entries in place: one current entry per event, no old ones.
    env.ok(&["hook", "install", "--client", "claude,cursor,grok"]);
    for rel in [
        ".claude/settings.json",
        ".cursor/hooks.json",
        ".grok/hooks/another.json",
    ] {
        let v = env.read(rel);
        let cmds = commands(&v);
        assert_eq!(ours(&v), installed(rel), "{rel}: {cmds:?}");
        assert!(
            !cmds.iter().any(|c| c.contains("wyres-hook.sh")),
            "{rel}: {cmds:?}"
        );
    }
    assert!(commands(&env.read(".claude/settings.json")).contains(&"echo mine".to_string()));
    assert!(
        !env.home.join(".grok/hooks/wyres.json").exists(),
        "old Grok file removed"
    );
    assert_eq!(
        env.backups(".grok/hooks/wyres.json"),
        1,
        "and backed up first"
    );

    // Uninstall alone also removes old entries left anywhere.
    let env = Env::new();
    env.write(".claude/settings.json", &claude);
    env.write(
        ".grok/hooks/wyres.json",
        &json!({ "hooks": { "SessionStart": [{ "hooks": [{ "type": "command", "command": legacy_command("session-start", "grok") }] }] } }),
    );
    env.ok(&["hook", "uninstall", "--client", "all"]);
    let v = env.read(".claude/settings.json");
    assert_eq!(commands(&v), vec!["echo mine".to_string()]);
    assert!(v["hooks"].get("UserPromptSubmit").is_none());
    assert!(!env.home.join(".grok/hooks/wyres.json").exists());
}

const CODEX_LABELS: [(&str, &str); 7] = [
    ("Stop", "Another: checking for new messages"),
    ("SessionStart", "Another: registering this session"),
    ("UserPromptSubmit", "Another: recording actor presence"),
    ("PostToolUse", "Another: recording the tool outcome"),
    ("SessionEnd", "Another: closing this session"),
    ("SubagentStart", "Another: registering this child"),
    ("PostToolUseFailure", "Another: recording the tool outcome"),
];
const CODEX_DESCRIPTION: &str =
    "Another coordination hooks (toanother.one): messages and presence between coding agents";

/// Another's handler for one event in a matcher-group config.
fn our_handler(config: &Value, event: &str) -> Value {
    config["hooks"][event]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|g| g["hooks"].as_array().unwrap().iter())
        .find(|h| h["command"].as_str().unwrap().contains("another-hook.sh"))
        .unwrap_or_else(|| panic!("no Another hook for {event}: {config}"))
        .clone()
}

fn has_key(v: &Value, key: &str) -> bool {
    match v {
        Value::Object(m) => m.contains_key(key) || m.values().any(|x| has_key(x, key)),
        Value::Array(a) => a.iter().any(|x| has_key(x, key)),
        _ => false,
    }
}

fn install_changes(env: &Env, client: &str) -> Vec<String> {
    let out: Value =
        serde_json::from_str(&env.ok(&["--json", "hook", "install", "--client", client])).unwrap();
    let expected = env.home.join(".codex").join("hooks.json");
    out["changes"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|c| Path::new(c["path"].as_str().unwrap()) == expected)
        .map(|c| c["change"].as_str().unwrap().to_string())
        .collect()
}

#[test]
fn codex_install_and_status_distinguish_configuration_from_trust() {
    let env = Env::new();
    let client_config = env.home.join(".codex/config.toml");
    std::fs::create_dir_all(client_config.parent().unwrap()).unwrap();
    std::fs::write(&client_config, "unrelated_setting = true\n").unwrap();
    let install = env.ok(&["hook", "install", "--client", "codex"]);
    assert!(install.contains("Codex trust is not checked"));
    assert!(install.contains("review and trust them yourself in Codex /hooks"));
    assert!(install.contains("In Codex's default trust flow"));
    assert!(install.contains("--dangerously-bypass-hook-trust"));
    assert!(install.contains("Another does not recommend it"));
    let before = std::fs::read(env.home.join(".codex/hooks.json")).unwrap();
    let status = env.ok(&["hook", "status"]);
    assert!(status.contains("Codex trust is not checked"));
    assert!(status.contains("no automatic message coverage"));
    assert!(status.contains("--dangerously-bypass-hook-trust"));
    let json: Value = serde_json::from_str(&env.ok(&["--json", "hook", "status"])).unwrap();
    let codex = json
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["client"] == "codex")
        .unwrap();
    assert_eq!(codex["installed"], true);
    assert!(codex["trust_note"]
        .as_str()
        .unwrap()
        .contains("Another does not grant trust"));
    assert_eq!(
        std::fs::read(env.home.join(".codex/hooks.json")).unwrap(),
        before
    );
    assert_eq!(
        std::fs::read_to_string(client_config).unwrap(),
        "unrelated_setting = true\n"
    );
}

#[test]
fn codex_hooks_are_named_for_the_trust_dialog() {
    let env = Env::new();
    let herdr = json!({ "hooks": [{ "type": "command", "command": "herdr hook session-start --agent codex", "timeout": 5 }] });
    env.write(
        ".codex/hooks.json",
        &json!({ "hooks": { "SessionStart": [herdr.clone()] } }),
    );
    assert_eq!(install_changes(&env, "codex"), ["update"]);
    let after = env.read(".codex/hooks.json");
    for (event, label) in CODEX_LABELS {
        let h = our_handler(&after, event);
        assert_eq!(h["statusMessage"], label, "{event}");
        assert_eq!(h["type"], "command");
        assert!(h["timeout"].is_number());
    }
    assert_eq!(after["description"], CODEX_DESCRIPTION);
    // The Herdr hook is kept, first and unchanged.
    assert_eq!(after["hooks"]["SessionStart"][0], herdr);
    assert_eq!(after["hooks"]["SessionStart"].as_array().unwrap().len(), 2);
    assert_eq!(env.backups(".codex/hooks.json"), 1);

    // Installing again changes nothing and writes no backup.
    assert_eq!(install_changes(&env, "codex"), ["unchanged"]);
    assert_eq!(env.read(".codex/hooks.json"), after);
    assert_eq!(env.backups(".codex/hooks.json"), 1);

    // Uninstall removes Another's hooks and the description it filled; Herdr's hook stays.
    env.ok(&["hook", "uninstall", "--client", "codex"]);
    let left = env.read(".codex/hooks.json");
    assert_eq!(ours(&left), 0);
    assert_eq!(left, json!({ "hooks": { "SessionStart": [herdr] } }));
}

/// Write `text` byte for byte (no reformatting) at `rel` under HOME.
fn write_raw(env: &Env, rel: &str, text: &str) {
    let path = env.home.join(rel);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}

fn read_raw(env: &Env, rel: &str) -> String {
    std::fs::read_to_string(env.home.join(rel)).unwrap()
}

#[test]
fn uninstall_restores_an_unedited_file_byte_for_byte() {
    let env = Env::new();
    let files = [
        (
            ".claude/settings.json",
            "{\"theme\":\"dark\",\n  \"hooks\":{\"SessionStart\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"echo mine\"}]}]}}",
        ),
        (
            ".codex/hooks.json",
            "{ \"hooks\": { \"SessionStart\": [ { \"hooks\": [ { \"type\": \"command\", \"command\": \"herdr hook session-start\" } ] } ] } }\n",
        ),
        (
            ".cursor/hooks.json",
            "{\"hooks\":{\"afterFileEdit\":[{\"command\":\"fmt.sh\"}]}}",
        ),
    ];
    for (rel, text) in files {
        write_raw(&env, rel, text);
    }
    env.ok(&["hook", "install", "--client", "claude,codex,cursor"]);
    assert_eq!(
        env.read(".codex/hooks.json")["description"],
        CODEX_DESCRIPTION
    );
    assert_eq!(env.read(".cursor/hooks.json")["version"], 1);
    // A second install that changes nothing keeps the exact restore possible.
    env.ok(&["hook", "install", "--client", "claude,codex,cursor"]);

    env.ok(&["hook", "uninstall", "--client", "claude,codex,cursor"]);
    for (rel, text) in files {
        assert_eq!(read_raw(&env, rel), text, "{rel}");
    }
}

#[test]
fn uninstall_after_user_edits_keeps_them_and_drops_installer_keys() {
    let env = Env::new();
    write_raw(
        &env,
        ".codex/hooks.json",
        "{\"theme\":\"x\",\"hooks\":{\"SessionStart\":[{\"hooks\":[{\"type\":\"command\",\"command\":\"herdr hook session-start\"}]}]}}",
    );
    write_raw(
        &env,
        ".cursor/hooks.json",
        "{\"hooks\":{\"afterFileEdit\":[{\"command\":\"fmt.sh\"}]}}",
    );
    env.ok(&["hook", "install", "--client", "codex,cursor"]);

    // The user adds hooks after install; a stale backup must not wipe them.
    let mut codex = env.read(".codex/hooks.json");
    codex["hooks"]["Stop"] = json!([{ "hooks": [{ "type": "command", "command": "notify.sh" }] }]);
    env.write(".codex/hooks.json", &codex);
    let mut cursor = env.read(".cursor/hooks.json");
    cursor["hooks"]["stop"] = json!([{ "command": "bell.sh" }]);
    env.write(".cursor/hooks.json", &cursor);

    env.ok(&["hook", "uninstall", "--client", "codex,cursor"]);
    assert_eq!(
        env.read(".codex/hooks.json"),
        json!({
            "theme": "x",
            "hooks": {
                "SessionStart": [{ "hooks": [{ "type": "command", "command": "herdr hook session-start" }] }],
                "Stop": [{ "hooks": [{ "type": "command", "command": "notify.sh" }] }]
            }
        })
    );
    // Cursor requires `version` while any hooks remain, so the one install added stays.
    assert_eq!(
        env.read(".cursor/hooks.json"),
        json!({ "version": 1, "hooks": { "afterFileEdit": [{ "command": "fmt.sh" }], "stop": [{ "command": "bell.sh" }] } })
    );
}

#[test]
fn uninstall_drops_an_added_cursor_version_only_when_no_hooks_remain() {
    let env = Env::new();
    write_raw(&env, ".cursor/hooks.json", "{}");
    env.ok(&["hook", "install", "--client", "cursor"]);
    let mut cursor = env.read(".cursor/hooks.json");
    cursor["hooks"]["stop"] = json!([{ "command": "bell.sh" }]);
    env.write(".cursor/hooks.json", &cursor);
    env.ok(&["hook", "uninstall", "--client", "cursor"]);
    assert_eq!(
        env.read(".cursor/hooks.json"),
        json!({ "version": 1, "hooks": { "stop": [{ "command": "bell.sh" }] } })
    );

    let env = Env::new();
    write_raw(&env, ".cursor/hooks.json", "{}");
    env.ok(&["hook", "install", "--client", "cursor"]);
    let mut cursor = env.read(".cursor/hooks.json");
    cursor["note"] = json!("edited");
    env.write(".cursor/hooks.json", &cursor);
    env.ok(&["hook", "uninstall", "--client", "cursor"]);
    assert_eq!(env.read(".cursor/hooks.json"), json!({ "note": "edited" }));
}

#[test]
fn uninstall_keeps_a_codex_description_that_matched_ours_before_install() {
    let env = Env::new();
    env.write(
        ".codex/hooks.json",
        &json!({ "description": CODEX_DESCRIPTION, "hooks": {} }),
    );
    env.ok(&["hook", "install", "--client", "codex"]);
    let mut codex = env.read(".codex/hooks.json");
    codex["hooks"]["Stop"] = json!([{ "hooks": [{ "type": "command", "command": "notify.sh" }] }]);
    env.write(".codex/hooks.json", &codex);
    env.ok(&["hook", "uninstall", "--client", "codex"]);
    assert_eq!(
        env.read(".codex/hooks.json"),
        json!({
            "description": CODEX_DESCRIPTION,
            "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "notify.sh" }] }] }
        })
    );
}

#[test]
fn uninstall_drops_a_codex_description_install_filled() {
    // Filled into a blank value: the blank value comes back.
    let env = Env::new();
    env.write(
        ".codex/hooks.json",
        &json!({ "description": "", "theme": "x" }),
    );
    env.ok(&["hook", "install", "--client", "codex"]);
    let mut codex = env.read(".codex/hooks.json");
    codex["note"] = json!("edited");
    env.write(".codex/hooks.json", &codex);
    env.ok(&["hook", "uninstall", "--client", "codex"]);
    assert_eq!(
        env.read(".codex/hooks.json"),
        json!({ "description": "", "theme": "x", "note": "edited" })
    );

    // A file install created has no backup; the description install wrote goes.
    let env = Env::new();
    env.ok(&["hook", "install", "--client", "codex"]);
    let mut codex = env.read(".codex/hooks.json");
    codex["note"] = json!("edited");
    env.write(".codex/hooks.json", &codex);
    env.ok(&["hook", "uninstall", "--client", "codex"]);
    assert_eq!(
        env.read(".codex/hooks.json"),
        json!({ "hooks": {}, "note": "edited" })
    );
}

#[test]
fn uninstall_keeps_a_cursor_version_and_codex_description_the_user_had() {
    let env = Env::new();
    env.write(
        ".codex/hooks.json",
        &json!({ "description": "My own hooks", "hooks": {} }),
    );
    env.write(".cursor/hooks.json", &json!({ "version": 1, "hooks": {} }));
    env.ok(&["hook", "install", "--client", "codex,cursor"]);
    // An edit after install forces the key-by-key path rather than an exact restore.
    for rel in [".codex/hooks.json", ".cursor/hooks.json"] {
        let mut v = env.read(rel);
        v["note"] = json!("edited");
        env.write(rel, &v);
    }
    env.ok(&["hook", "uninstall", "--client", "codex,cursor"]);
    assert_eq!(
        env.read(".codex/hooks.json"),
        json!({ "description": "My own hooks", "hooks": {}, "note": "edited" })
    );
    assert_eq!(
        env.read(".cursor/hooks.json"),
        json!({ "version": 1, "hooks": {}, "note": "edited" })
    );
}

#[test]
fn uninstall_refuses_a_config_that_is_not_strict_json() {
    let env = Env::new();
    env.ok(&["hook", "install", "--client", "claude"]);
    let jsonc = format!("// comment\n{}", read_raw(&env, ".claude/settings.json"));
    write_raw(&env, ".claude/settings.json", &jsonc);
    let out = env.run(&["hook", "uninstall", "--client", "claude"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not valid JSON"));
    assert_eq!(read_raw(&env, ".claude/settings.json"), jsonc);
}

#[test]
fn codex_fresh_install_writes_labels_and_description() {
    let env = Env::new();
    assert_eq!(install_changes(&env, "codex"), ["create"]);
    let after = env.read(".codex/hooks.json");
    assert_eq!(ours(&after), 7);
    for (event, label) in CODEX_LABELS {
        assert_eq!(our_handler(&after, event)["statusMessage"], label);
    }
    assert_eq!(after["description"], CODEX_DESCRIPTION);
    assert_eq!(install_changes(&env, "codex"), ["unchanged"]);
}

#[test]
fn codex_keeps_a_description_the_user_set() {
    let env = Env::new();
    env.write(
        ".codex/hooks.json",
        &json!({ "description": "My own hooks", "hooks": {} }),
    );
    env.ok(&["hook", "install", "--client", "codex"]);
    assert_eq!(env.read(".codex/hooks.json")["description"], "My own hooks");
    // An empty or null description counts as missing.
    for blank in [json!(""), json!(null)] {
        env.write(
            ".codex/hooks.json",
            &json!({ "description": blank, "hooks": {} }),
        );
        env.ok(&["hook", "install", "--client", "codex"]);
        assert_eq!(
            env.read(".codex/hooks.json")["description"],
            CODEX_DESCRIPTION
        );
    }
}

#[test]
fn codex_refresh_labels_hooks_installed_before_labels() {
    let env = Env::new();
    env.ok(&["hook", "install", "--client", "codex"]);
    // Strip the labels and description, as an install from before them left the file.
    let mut old = env.read(".codex/hooks.json");
    old.as_object_mut().unwrap().remove("description");
    for (event, _) in CODEX_LABELS {
        for g in old["hooks"][event].as_array_mut().unwrap() {
            for h in g["hooks"].as_array_mut().unwrap() {
                h.as_object_mut().unwrap().remove("statusMessage");
            }
        }
    }
    env.write(".codex/hooks.json", &old);
    assert!(!has_key(&old, "statusMessage"));
    assert_eq!(install_changes(&env, "codex"), ["update"]);
    let after = env.read(".codex/hooks.json");
    assert_eq!(ours(&after), 7);
    for (event, label) in CODEX_LABELS {
        assert_eq!(our_handler(&after, event)["statusMessage"], label);
    }
    assert_eq!(after["description"], CODEX_DESCRIPTION);
}

#[test]
fn only_codex_gets_labels_and_a_description() {
    let env = Env::new();
    env.ok(&["hook", "install", "--client", "all"]);
    for rel in [
        ".claude/settings.json",
        ".grok/hooks/another.json",
        ".cursor/hooks.json",
    ] {
        let v = env.read(rel);
        assert!(!has_key(&v, "statusMessage"), "{rel}: {v}");
        assert!(v.get("description").is_none(), "{rel}: {v}");
    }
    assert!(has_key(&env.read(".codex/hooks.json"), "statusMessage"));
}

/// `hook status` drift for one client, from the JSON output.
fn drift(env: &Env, client: &str) -> Vec<String> {
    let rows: Value = serde_json::from_str(&env.ok(&["--json", "hook", "status"])).unwrap();
    rows.as_array()
        .unwrap()
        .iter()
        .find(|r| r["client"] == client)
        .unwrap()["drift"]
        .as_array()
        .unwrap()
        .iter()
        .map(|d| d.as_str().unwrap().to_string())
        .collect()
}

#[test]
fn status_reports_drift_and_reinstall_repairs_it() {
    let env = Env::new();
    env.write(
        ".claude/settings.json",
        &json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": "notify.sh" }] }] } }),
    );
    env.ok(&["hook", "install", "--client", "claude,codex"]);
    for client in ["claude", "codex", "grok", "cursor"] {
        assert!(drift(&env, client).is_empty(), "{client}");
    }
    assert!(!env.ok(&["hook", "status"]).contains("out of date"));

    // Formatting alone is not drift.
    let claude = env.read(".claude/settings.json");
    std::fs::write(
        env.home.join(".claude/settings.json"),
        serde_json::to_string(&claude).unwrap(),
    )
    .unwrap();
    assert!(drift(&env, "claude").is_empty());

    // A removed event and an edited matcher are reported, each for its own client.
    let mut claude = env.read(".claude/settings.json");
    claude["hooks"]
        .as_object_mut()
        .unwrap()
        .remove("PostToolUse");
    env.write(".claude/settings.json", &claude);
    let mut codex = env.read(".codex/hooks.json");
    codex["hooks"]["PostToolUse"][0]["matcher"] = json!("Edit");
    env.write(".codex/hooks.json", &codex);
    let d = drift(&env, "claude");
    assert!(
        d.iter().any(|l| l == "no Another hook for PostToolUse"),
        "{d:?}"
    );
    assert!(d
        .last()
        .unwrap()
        .contains("another hook install --client claude"));
    let d = drift(&env, "codex");
    assert!(d.iter().any(|l| l.contains("differ from what")), "{d:?}");
    let text = env.ok(&["hook", "status"]);
    assert!(
        text.contains("out of date") && text.contains("no Another hook for PostToolUse"),
        "{text}"
    );
    assert!(drift(&env, "grok").is_empty(), "not installed is not drift");

    // A re-install repairs both and keeps the user's own hook; a second one changes nothing.
    env.ok(&["hook", "install", "--client", "claude,codex"]);
    assert!(drift(&env, "claude").is_empty());
    assert!(drift(&env, "codex").is_empty());
    assert_eq!(
        env.read(".claude/settings.json")["hooks"]["Stop"][0]["hooks"][0]["command"],
        "notify.sh"
    );
    let out: Value =
        serde_json::from_str(&env.ok(&["--json", "hook", "install", "--client", "claude,codex"]))
            .unwrap();
    assert!(
        out["changes"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["change"] == "unchanged"),
        "{out}"
    );

    // The wrapper: rewritten, then missing. Both clients share it.
    let script = env.another_home.join("hooks/another-hook.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    for client in ["claude", "codex"] {
        let d = drift(&env, client);
        assert!(
            d.iter().any(|l| l.contains("different another binary")),
            "{d:?}"
        );
    }
    std::fs::remove_file(&script).unwrap();
    assert!(drift(&env, "claude")
        .iter()
        .any(|l| l.contains("is missing")));
    env.ok(&["hook", "install", "--client", "claude"]);
    assert!(drift(&env, "claude").is_empty());
    assert!(drift(&env, "codex").is_empty());

    // A config that is no longer JSON but still names the wrapper.
    std::fs::write(
        env.home.join(".codex/hooks.json"),
        "{ another-hook.sh broken",
    )
    .unwrap();
    let d = drift(&env, "codex");
    assert!(d[0].contains("is not a JSON object"), "{d:?}");
}

#[cfg(unix)]
#[test]
fn status_reports_a_wrapper_that_lost_its_execute_bit() {
    let env = Env::new();
    env.ok(&["hook", "install", "--client", "codex"]);
    let script = env.another_home.join("hooks/another-hook.sh");
    // 0645 and 0654 keep an execute bit for another class, but the owner (who runs the
    // hooks) still gets EACCES, so neither may read as current (Codex review of 63836cec).
    for mode in [0o644, 0o645, 0o654] {
        set_mode(&script, mode);
        let d = drift(&env, "codex");
        let want = format!("has mode {mode:04o}");
        assert!(d.iter().any(|l| l.contains(&want)), "{mode:o}: {d:?}");
        env.ok(&["hook", "install", "--client", "codex"]);
        assert!(drift(&env, "codex").is_empty(), "{mode:o}");
    }
}

/// A FIFO where the configured wrapper should be must not block `hook status`, whether the
/// pack belongs to the status home or to a foreign home named only by the config (Codex
/// review of 63836cec).
#[cfg(unix)]
#[test]
fn status_does_not_open_a_wrapper_that_is_not_a_regular_file() {
    use std::os::unix::fs::OpenOptionsExt;
    for foreign in [false, true] {
        let env = Env::new();
        let used_home = if foreign {
            env.home.join("other home")
        } else {
            env.another_home.clone()
        };
        std::fs::create_dir_all(&used_home).unwrap();
        let out = env
            .cmd(&["hook", "install", "--client", "codex"])
            .env("ANOTHER_HOME", &used_home)
            .stdin(Stdio::null())
            .output()
            .unwrap();
        assert!(out.status.success(), "{foreign}");
        let script = used_home.join("hooks/another-hook.sh");
        std::fs::remove_file(&script).unwrap();
        let made = Command::new("mkfifo").arg(&script).status().unwrap();
        assert!(made.success());
        let mut child = env
            .cmd(&["--json", "hook", "status"])
            .env("ANOTHER_HOME", &env.another_home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let start = std::time::Instant::now();
        let mut blocked = false;
        while child.try_wait().unwrap().is_none() {
            if start.elapsed() > std::time::Duration::from_secs(20) {
                // Open the write end, repeatedly, so every blocked open returns and the
                // child exits on its own.
                blocked = true;
                let _ = std::fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK)
                    .open(&script);
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let out = child.wait_with_output().unwrap();
        assert!(
            !blocked,
            "{foreign}: hook status blocked on the FIFO wrapper"
        );
        assert!(
            out.status.success(),
            "{foreign}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
        let text = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["client"] == "codex")
            .unwrap()["drift"]
            .to_string();
        assert!(text.contains("is not a regular file"), "{foreign}: {text}");
    }
}

/// Adversarial F1 (#163): a pack installed under the pre-rename name (`wyres-hook.sh`) is
/// drift that `hook status` reports, so it must not also call the client "not installed";
/// `installed: false` with a non-empty `drift` contradicts itself for scripts.
#[test]
fn adv163_a_legacy_pack_is_out_of_date_not_not_installed() {
    let env = Env::new();
    env.write(
        ".claude/settings.json",
        &json!({ "hooks": { "SessionStart": [{ "hooks": [{
            "type": "command", "command": legacy_command("session-start", "claude") }] }] } }),
    );
    let rows: Value = serde_json::from_str(&env.ok(&["--json", "hook", "status"])).unwrap();
    let claude = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["client"] == "claude")
        .unwrap();
    let drift = claude["drift"].as_array().unwrap();
    assert!(!drift.is_empty(), "{claude}");
    assert_eq!(
        claude["installed"], true,
        "drift listed for a client called not installed: {claude}"
    );
    assert!(env.ok(&["hook", "status"]).contains("out of date"));
}

/// Adversarial F2 (#163): run with a different `ANOTHER_HOME`, a healthy pack is reported
/// with "the wrapper … is missing" for the *current* home and told to reinstall, which
/// would repoint every client at the current home. Drift must name the home the client's
/// hooks actually use, so the repair is not a silent home switch.
#[test]
fn adv163_drift_names_the_home_the_hooks_use() {
    let env = Env::new();
    env.ok(&["hook", "install", "--client", "claude"]);
    let other = env.home.join("other-home");
    let out = env
        .cmd(&["--json", "hook", "status"])
        .env("ANOTHER_HOME", &other)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    let claude = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["client"] == "claude")
        .unwrap();
    // The lines as text: JSON would double each `\` in a Windows path.
    let text = claude["drift"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    let used = env.another_home.to_string_lossy().into_owned();
    assert!(
        text.contains(&used),
        "drift does not say the hooks use {used}: {text}"
    );
}

#[test]
fn status_reports_a_malformed_event_value_and_does_not_call_it_current() {
    let env = Env::new();
    env.ok(&["hook", "install", "--client", "claude"]);
    let mut claude = env.read(".claude/settings.json");
    let command = claude["hooks"]["PostToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .to_string();
    claude["hooks"]["PostToolUse"] = json!(command);
    env.write(".claude/settings.json", &claude);
    let d = drift(&env, "claude");
    assert!(
        d.iter()
            .any(|l| l.contains("hooks.PostToolUse is not an array")),
        "{d:?}"
    );
    assert!(d.iter().any(|l| l.contains("fix the config")), "{d:?}");
    assert!(
        !d.iter()
            .any(|l| l == "run `another hook install --client claude` to repair"),
        "must not recommend a reinstall that still refuses: {d:?}"
    );

    // The same invalid shape without the wrapper marker also has to name the
    // prerequisite fix: install refuses either way.
    claude["hooks"]["PostToolUse"] = json!("not-an-array");
    env.write(".claude/settings.json", &claude);
    let d = drift(&env, "claude");
    assert!(
        d.iter()
            .any(|l| l.contains("hooks.PostToolUse is not an array")),
        "{d:?}"
    );
    assert!(d.iter().any(|l| l.contains("fix the config")), "{d:?}");
}

#[cfg(unix)]
#[test]
fn status_reports_foreign_home_event_and_mode_drift_and_quotes_the_home() {
    let env = Env::new();
    let used_home = env.home.join("Jacob's other home");
    std::fs::create_dir_all(&used_home).unwrap();
    let out = env
        .cmd(&["hook", "install", "--client", "claude"])
        .env("ANOTHER_HOME", &used_home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );

    let mut claude = env.read(".claude/settings.json");
    claude["hooks"]
        .as_object_mut()
        .unwrap()
        .remove("PostToolUse");
    env.write(".claude/settings.json", &claude);
    let script = used_home.join("hooks/another-hook.sh");
    set_mode(&script, 0o644);

    let other = env.home.join("status-home");
    let out = env
        .cmd(&["--json", "hook", "status"])
        .env("ANOTHER_HOME", &other)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    let claude = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["client"] == "claude")
        .unwrap();
    let text = claude["drift"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    let used = used_home.to_string_lossy().into_owned();
    assert!(
        text.contains(&used),
        "drift does not say the hooks use {used}: {text}"
    );
    assert!(text.contains("no Another hook for PostToolUse"), "{text}");
    assert!(text.contains("has mode 0644"), "{text}");
    let quoted = format!("ANOTHER_HOME='{}'", used.replace('\'', r"'\''"));
    assert!(
        text.contains(&quoted),
        "repair command does not quote the home: {text}"
    );
}

#[test]
fn status_reports_a_legacy_grok_file_whether_or_not_the_new_pack_is_present() {
    let env = Env::new();
    let legacy = json!({ "hooks": { "SessionStart": [{ "hooks": [{
        "type": "command", "command": legacy_command("session-start", "grok") }] }] } });
    env.write(".grok/hooks/wyres.json", &legacy);
    let rows: Value = serde_json::from_str(&env.ok(&["--json", "hook", "status"])).unwrap();
    let grok = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["client"] == "grok")
        .unwrap();
    assert_eq!(
        grok["installed"], true,
        "a leftover Grok file must not look uninstalled: {grok}"
    );
    let d = grok["drift"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>();
    assert!(d.iter().any(|l| l.contains("wyres.json")), "{d:?}");
    assert!(env.ok(&["hook", "status"]).contains("out of date"));

    env.ok(&["hook", "install", "--client", "grok"]);
    assert!(
        !env.home.join(".grok/hooks/wyres.json").exists(),
        "install should still remove the leftover file"
    );
    env.write(".grok/hooks/wyres.json", &legacy);
    let d = drift(&env, "grok");
    assert!(
        d.iter().any(|l| l.contains("wyres.json")),
        "a healthy new pack must still report the leftover file: {d:?}"
    );
}

#[cfg(unix)]
#[test]
fn status_reports_malformed_foreign_home_pack_without_a_reinstall_command() {
    let env = Env::new();
    let used_home = env.home.join("Jacob's other home");
    std::fs::create_dir_all(&used_home).unwrap();
    let out = env
        .cmd(&["hook", "install", "--client", "claude"])
        .env("ANOTHER_HOME", &used_home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut claude = env.read(".claude/settings.json");
    let command = claude["hooks"]["PostToolUse"][0]["hooks"][0]["command"]
        .as_str()
        .unwrap()
        .to_string();
    claude["hooks"]["PostToolUse"] = json!(command);
    env.write(".claude/settings.json", &claude);

    let other = env.home.join("status-home");
    let out = env
        .cmd(&["--json", "hook", "status"])
        .env("ANOTHER_HOME", &other)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    let text = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["client"] == "claude")
        .unwrap()["drift"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("hooks.PostToolUse is not an array"), "{text}");
    // The follow-up after the hand fix names the home the hooks use: a bare install from
    // the status home would move them there (Codex review of 63836cec).
    let used = used_home.to_string_lossy().into_owned();
    let deferred = format!(
        "fix the config, then run `ANOTHER_HOME='{}' another hook install --client claude`",
        used.replace('\'', r"'\''")
    );
    assert!(text.contains(&deferred), "{text}");
    assert!(
        !text.contains("then run `another hook install"),
        "a bare follow-up install would move the hooks: {text}"
    );
    assert!(
        !text.contains("to keep that home"),
        "must not recommend a reinstall that still refuses: {text}"
    );
    assert!(
        !text.contains("to repair"),
        "must not recommend a reinstall that still refuses: {text}"
    );
}

#[cfg(unix)]
#[test]
fn status_reports_stale_foreign_wrapper_contents_and_a_lost_execute_bit() {
    let env = Env::new();
    let used_home = env.home.join("Jacob's other home");
    std::fs::create_dir_all(&used_home).unwrap();
    let out = env
        .cmd(&["hook", "install", "--client", "claude"])
        .env("ANOTHER_HOME", &used_home)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut claude = env.read(".claude/settings.json");
    claude["hooks"]
        .as_object_mut()
        .unwrap()
        .remove("PostToolUse");
    env.write(".claude/settings.json", &claude);
    let script = used_home.join("hooks/another-hook.sh");
    std::fs::write(&script, "#!/bin/sh\nexit 0\n").unwrap();
    set_mode(&script, 0o644);

    let other = env.home.join("status-home");
    let out = env
        .cmd(&["--json", "hook", "status"])
        .env("ANOTHER_HOME", &other)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let rows: Value = serde_json::from_slice(&out.stdout).unwrap();
    let text = rows
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["client"] == "claude")
        .unwrap()["drift"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .collect::<Vec<_>>()
        .join("\n");
    assert!(text.contains("no Another hook for PostToolUse"), "{text}");
    assert!(text.contains("different another binary or home"), "{text}");
    assert!(text.contains("has mode 0644"), "{text}");
}

#[test]
fn install_and_uninstall_remove_obsolete_pre_tool_use_and_preserve_user_hooks() {
    let env = Env::new();
    let script_cmd = format!(
        "'{}' pre-edit --client claude",
        env.another_home.join("hooks/another-hook.sh").display()
    );
    env.write(
        ".claude/settings.json",
        &json!({
            "hooks": {
                "PreToolUse": [
                    { "matcher": "Bash", "hooks": [{ "type": "command", "command": "guard.sh" }] },
                    { "hooks": [{ "type": "command", "command": script_cmd }] }
                ]
            }
        }),
    );
    let codex_cmd = format!(
        "'{}' pre-edit --client codex",
        env.another_home.join("hooks/another-hook.sh").display()
    );
    env.write(
        ".codex/hooks.json",
        &json!({
            "hooks": {
                "PreToolUse": [
                    { "hooks": [{ "type": "command", "command": codex_cmd }] }
                ]
            }
        }),
    );

    // Status flags obsolete PreToolUse as drift.
    let d_claude = drift(&env, "claude");
    assert!(
        d_claude
            .iter()
            .any(|l| l.contains("obsolete Another PreToolUse")),
        "{d_claude:?}"
    );
    let d_codex = drift(&env, "codex");
    assert!(
        d_codex
            .iter()
            .any(|l| l.contains("obsolete Another PreToolUse")),
        "{d_codex:?}"
    );

    // Install strips Another's PreToolUse while preserving Claude's guard.sh.
    env.ok(&["hook", "install", "--client", "claude,codex"]);
    let claude = env.read(".claude/settings.json");
    assert_eq!(
        claude["hooks"]["PreToolUse"],
        json!([{ "matcher": "Bash", "hooks": [{ "type": "command", "command": "guard.sh" }] }])
    );
    let codex = env.read(".codex/hooks.json");
    assert!(codex["hooks"].get("PreToolUse").is_none());
    assert!(drift(&env, "claude").is_empty());
    assert!(drift(&env, "codex").is_empty());
}
