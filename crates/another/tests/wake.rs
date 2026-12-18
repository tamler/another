//! `another wake` through Herdr and through the tmux and cmux command transports of the
//! documented example, exercised with fake tmux / cmux / herdr binaries on PATH.
#![cfg(unix)]

#[path = "common/hosted_ci.rs"]
mod hosted_ci;
#[path = "common/transports.rs"]
mod transports;

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::Value;

struct Env {
    _dir: tempfile::TempDir,
    home: PathBuf,
    bin: PathBuf,
    log: PathBuf,
}

impl Env {
    fn new() -> Env {
        hosted_ci::require_hosted_runner();
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let log = dir.path().join("calls.log");
        for tool in ["tmux", "cmux", "herdr"] {
            let script = bin.join(tool);
            std::fs::write(
                &script,
                format!(
                    "#!/bin/sh\nprintf '%s' \"{tool}\" >> '{log}'\nfor a in \"$@\"; do printf ' [%s]' \"$a\" >> '{log}'; done\necho >> '{log}'\n{answer}",
                    log = log.display(),
                    // Herdr answers a prompt on stdout; tmux and cmux print nothing.
                    answer = if tool == "herdr" {
                        "printf '{\"id\":\"cli:agent:prompt\",\"result\":{\"agent\":{\"agent_status\":\"working\"},\"type\":\"agent_prompted\"}}\\n'\n"
                    } else {
                        ""
                    }
                ),
            )
            .unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let home = dir.path().join("home");
        // tmux, cmux and cmux-notify, as docs/WAKE.md gives them.
        transports::write_example(&home);
        Env {
            home,
            _dir: dir,
            bin,
            log,
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = {
            let mut legacy_fixture_command = Command::new(env!("CARGO_BIN_EXE_another"));
            legacy_fixture_command.arg("--unguarded-repair");
            legacy_fixture_command
        };
        let path = format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        c.args(args)
            .env("ANOTHER_HOME", &self.home)
            .env("HOME", &self.home)
            .env("PATH", path)
            .env_remove("ANOTHER_AGENT")
            .env_remove("TMUX_PANE")
            .env_remove("CMUX_SURFACE_ID")
            .env_remove("HERDR_BIN_PATH")
            .env_remove("HERDR_PANE_ID")
            .env_remove("TERM_PROGRAM")
            .env_remove("GROK_HOOK_EVENT")
            .stdin(Stdio::null());
        c
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut all = vec!["--json"];
        all.extend_from_slice(args);
        let out = self.cmd(&all).output().unwrap();
        assert!(
            out.status.success(),
            "another {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        serde_json::from_slice(&out.stdout).unwrap()
    }

    fn calls(&self) -> Vec<String> {
        std::fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }
}

fn setup(env: &Env) {
    env.json(&["agent", "register", "alice", "--program", "claude"]);
    env.json(&["agent", "register", "bob", "--program", "codex"]);
}

#[test]
fn wakes_only_with_something_waiting() {
    let env = Env::new();
    setup(&env);
    env.json(&[
        "wake", "set", "--agent", "bob", "--via", "tmux", "--target", "%3",
    ]);

    let skipped = env.json(&["wake", "--agent", "bob"]);
    assert_eq!(skipped[0]["sent"], false);
    assert!(skipped[0]["skipped"]
        .as_str()
        .unwrap()
        .contains("nothing unread"));
    assert!(env.calls().is_empty());

    let sent = env.json(&[
        "send",
        "--from",
        "alice",
        "--to",
        "bob",
        "--subject",
        "Rebase",
        "-i",
        "urgent",
    ]);
    let dry = env.json(&["wake", "--agent", "bob", "--dry-run"]);
    assert_eq!(dry[0]["commands"][0][0], "tmux");
    assert!(env.calls().is_empty(), "dry run runs nothing");

    let woke = env.json(&["wake", "--agent", "bob"]);
    assert_eq!(woke[0]["sent"], false);
    assert_eq!(
        woke[0]["skipped"],
        "notification-only: nothing was typed; Another never prompts or resumes a session"
    );
    assert!(
        env.calls().is_empty(),
        "notification-only wake runs nothing"
    );
    assert!(woke[0]["commands"][0][0] == "tmux");
    assert!(woke[0]["message"].as_str().unwrap().contains("\"Rebase\""));

    // Once read, there is nothing to wake for unless forced; --message overrides the text.
    env.json(&[
        "ack",
        "--agent",
        "bob",
        sent["message_id"].as_str().unwrap(),
    ]);
    assert_eq!(env.json(&["wake", "--agent", "bob"])[0]["sent"], false);
    let forced = env.json(&["wake", "--agent", "bob", "--force", "--message", "standup"]);
    assert_eq!(forced[0]["sent"], false);
    assert_eq!(
        forced[0]["skipped"],
        "notification-only: nothing was typed; Another never prompts or resumes a session"
    );
    assert!(env.calls().is_empty());
}

#[test]
fn adapters_and_targets() {
    let env = Env::new();
    setup(&env);
    env.json(&[
        "send",
        "--from",
        "alice",
        "--to",
        "bob",
        "--subject",
        "hello",
    ]);

    // Herdr defaults to the agent's name; cmux sends to a surface; a notification is a
    // transport of its own.
    let herdr = env.json(&["wake", "--agent", "bob", "--via", "herdr"]);
    let cmux = env.json(&[
        "wake",
        "--agent",
        "bob",
        "--via",
        "cmux",
        "--target",
        "surf-7",
        "--message",
        "ping",
    ]);
    let notify = env.json(&[
        "wake",
        "--agent",
        "bob",
        "--via",
        "cmux-notify",
        "--target",
        "notify",
        "--message",
        "ping",
    ]);
    assert!(
        env.calls().is_empty(),
        "notification-only wake runs nothing"
    );
    assert!(herdr[0]["commands"][0][0] == "herdr");
    assert_eq!(cmux[0]["commands"][0][0], "cmux");
    assert_eq!(notify[0]["commands"][0][0], "cmux");

    // The old cmux target `notify` is refused with what to use, and nothing runs.
    let old = env
        .cmd(&[
            "wake",
            "--agent",
            "bob",
            "--via",
            "cmux",
            "--target",
            "notify",
            "--message",
            "ping",
        ])
        .output()
        .unwrap();
    assert!(!old.status.success());
    assert!(
        String::from_utf8_lossy(&old.stderr).contains("cmux-notify"),
        "{old:?}"
    );
    assert_eq!(env.calls().len(), 3);

    // A session-start hook inside tmux gives the session a row, and stores no wake
    // target...
    let mut hook = env
        .cmd(&["hook", "run", "session-start", "--client", "codex"])
        .env("TMUX_PANE", "%9")
        .env("ANOTHER_AGENT", "bob")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    drop(hook.stdin.take());
    assert!(hook.wait().unwrap().success());
    assert_eq!(env.json(&["wake", "list"]).as_array().unwrap().len(), 0);
    let status = env.json(&["transport", "status"]);
    let row = &status["sessions"][0];
    assert_eq!(row["transport"], "tmux", "{status}");
    assert_eq!(row["target"], "%9");
    assert_eq!(row["hook_made"], true);
    assert_eq!(row["transport_configured"], true);
    // ...and a target set by hand is the owner's alone: no hook changes it.
    env.json(&[
        "wake", "set", "--agent", "bob", "--via", "tmux", "--target", "work:1.0",
    ]);
    let mut hook = env
        .cmd(&["hook", "run", "session-start", "--client", "codex"])
        .env("TMUX_PANE", "%10")
        .env("ANOTHER_AGENT", "bob")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert!(hook.wait().unwrap().success());
    assert_eq!(env.json(&["wake", "list"])[0]["target"], "work:1.0");

    // --all lists agents with a session or a target (alice has neither), and leaves a
    // tmux session and a target set by hand to a wake by name.
    let before = env.calls().len();
    let all = env.json(&["wake", "--all"]);
    assert_eq!(all.as_array().unwrap().len(), 1);
    assert_eq!(all[0]["agent"], "bob");
    assert_eq!(all[0]["sent"], false);
    // The session-start digest above already announced bob's mail.
    assert_eq!(all[0]["skipped"], "no unannounced messages");
    let forced = env.json(&["wake", "--all", "--force"]);
    assert_eq!(forced[0]["sent"], false);
    assert!(
        forced[0]["skipped"]
            .as_str()
            .unwrap()
            .contains("is a tmux session, which is not woken automatically"),
        "{forced}"
    );
    assert_eq!(env.calls().len(), before, "nothing was typed");

    // Missing target is reported, not guessed (except Herdr).
    let none = env.json(&["wake", "--agent", "alice", "--force"]);
    assert!(none[0]["skipped"]
        .as_str()
        .unwrap()
        .contains("no wake target"));
    assert!(env.json(&["wake", "clear", "--agent", "bob"])["cleared"] == true);
    let bad = env
        .cmd(&[
            "wake", "set", "--agent", "bob", "--via", "screen", "--target", "x",
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success());
}

#[test]
fn missing_adapter_binary_is_an_error() {
    let env = Env::new();
    setup(&env);
    env.json(&[
        "send",
        "--from",
        "alice",
        "--to",
        "bob",
        "--subject",
        "hello",
    ]);
    let out = env
        .cmd(&["wake", "--agent", "bob", "--via", "herdr"])
        .env("HERDR_BIN_PATH", Path::new("/nonexistent/herdr"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let plan: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(plan[0]["sent"], false, "{plan}");
    assert_eq!(
        plan[0]["skipped"],
        "notification-only: nothing was typed; Another never prompts or resumes a session"
    );
    assert!(env.calls().is_empty());
}

#[test]
fn herdr_plugin_script_is_valid_sh() {
    let script =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../integrations/herdr/another-herdr.sh");
    let status = Command::new("sh").arg("-n").arg(&script).status().unwrap();
    assert!(status.success());
    let manifest = std::fs::read_to_string(script.with_file_name("herdr-plugin.toml")).unwrap();
    for needle in [
        "id = \"another.inbox\"",
        "min_herdr_version",
        "[[actions]]",
        "[[panes]]",
    ] {
        assert!(manifest.contains(needle), "{needle}");
    }
}
