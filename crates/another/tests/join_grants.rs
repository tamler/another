#![cfg(unix)]

use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::{Command, Stdio};

use another::hooks::{self, Client, HookEnv, HookEvent, HookInput};
use another::join_grants::issue;
use another_core::Store;
use serde_json::{json, Value};

fn command(home: &Path, grant: Option<&Path>) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_another"));
    cmd.arg("--home")
        .arg(home)
        .env_remove("ANOTHER_CREDENTIAL")
        .env_remove("ANOTHER_JOIN_GRANT_FILE");
    if let Some(path) = grant {
        cmd.env("ANOTHER_JOIN_GRANT_FILE", path);
    }
    cmd
}

fn run_owner(home: &Path, args: &[&str], answer: &str) {
    let mut cmd = Command::new("script");
    let exe = env!("CARGO_BIN_EXE_another");
    if cfg!(target_os = "linux") {
        let mut line = format!("'{}'", exe.replace('\'', "'\\''"));
        for arg in args {
            line.push(' ');
            line.push('\'');
            line.push_str(&arg.replace('\'', "'\\''"));
            line.push('\'');
        }
        cmd.args(["-qec", &line, "/dev/null"]);
    } else {
        cmd.args(["-q", "/dev/null", exe]);
        cmd.args(args);
    }
    let mut child = cmd
        .env("ANOTHER_HOME", home)
        .env_remove("ANOTHER_CREDENTIAL")
        .env("USER", "jacob")
        .env("LOGNAME", "jacob")
        .env("HOSTNAME", "personal")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    writeln!(child.stdin.as_mut().unwrap(), "{answer}").unwrap();
    assert!(
        child.wait().unwrap().success(),
        "owner command failed: {args:?}"
    );
}

fn join(home: &Path, name: &str) -> Value {
    let grant = issue(home, name, 600).unwrap();
    let out = command(home, Some(&grant))
        .args(["--json", "join", "--name", name])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

#[test]
fn no_invite_creates_only_a_pending_request() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let out = command(home, None)
        .args(["join", "--name", "pending-test"])
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert!(Store::open(home)
        .unwrap()
        .contract_actors()
        .unwrap()
        .is_empty());
    let out = command(home, None)
        .args(["--json", "join", "grants"])
        .output()
        .unwrap();
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(list["requests"][0]["name"], "pending-test");
}

#[test]
fn all_local_transports_reject_invalid_grants_and_replay() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = Store::open(home).unwrap();
    let wrong = issue(home, "Claude", 600).unwrap();
    let expired = issue(home, "claude", 0).unwrap();
    let valid = issue(home, "claude", 600).unwrap();
    let replay = home.join("copy");
    fs::copy(&valid, &replay).unwrap();
    let native = |id: &str, path: Option<&Path>| {
        let env = HookEnv {
            home: home.into(),
            another_home: home.into(),
            exe: env!("CARGO_BIN_EXE_another").into(),
            join_grant_file: path.map(Path::to_owned),
        };
        hooks::run(
            &store,
            &env,
            HookEvent::SessionStart,
            Client::Claude,
            HookInput::parse(&json!({"session_id":id,"source":"startup","cwd":home}).to_string()),
        )
    };
    native("approved", Some(&valid)).unwrap();
    native("approved", None).unwrap();
    let participant = store.enroll_participant().unwrap();
    let event = json!({"major":1,"minor":0,"request_id":"registration","operation":{
        "operation":"register","participant":participant,"native_key":"custom","label":"claude"
    }});
    let register = |path: Option<&Path>| {
        let mut child = command(home, path)
            .args(["adapter", "event"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        writeln!(child.stdin.take().unwrap(), "{event}").unwrap();
        child.wait_with_output().unwrap()
    };
    for path in [None, Some(wrong.as_path()), Some(&expired), Some(&replay)] {
        for args in [
            &["join", "--name", "claude"][..],
            &["serve", "--stdio", "--join", "claude"],
            &["adapter", "stdio", "--label", "claude"],
        ] {
            let out = command(home, path).args(args).output().unwrap();
            assert!(!out.status.success());
            assert!(String::from_utf8_lossy(&out.stderr).contains("join grant"));
        }
        assert!(native("new", path)
            .unwrap_err()
            .to_string()
            .contains("join grant"));
        let out = register(path);
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("join grant"));
    }
    assert_eq!(store.contract_actors().unwrap().len(), 1);
    assert!(register(Some(&issue(home, "claude", 600).unwrap()))
        .status
        .success());
    assert!(register(None).status.success());
    assert_eq!(store.contract_actors().unwrap().len(), 2);
}

#[test]
fn consumed_hook_invite_falls_back_to_pending_requests_for_children_and_later_sessions() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = Store::open(home).unwrap();
    let grant = issue(home, "claude", 600).unwrap();
    let env = HookEnv {
        home: home.into(),
        another_home: home.into(),
        exe: env!("CARGO_BIN_EXE_another").into(),
        join_grant_file: Some(grant.clone()),
    };
    hooks::run(
        &store,
        &env,
        HookEvent::SessionStart,
        Client::Claude,
        HookInput::parse(&json!({"session_id":"root-a","cwd":home}).to_string()),
    )
    .unwrap();
    assert!(!grant.exists(), "the invite should be consumed once");

    let child = hooks::run(
        &store,
        &env,
        HookEvent::ChildStart,
        Client::Claude,
        HookInput::parse(
            &json!({"session_id":"root-a","agent_id":"helper","cwd":home}).to_string(),
        ),
    )
    .unwrap_err()
    .to_string();
    assert!(child.contains("Pending join grant"), "{child}");

    let later = hooks::run(
        &store,
        &env,
        HookEvent::SessionStart,
        Client::Claude,
        HookInput::parse(&json!({"session_id":"root-b","cwd":home}).to_string()),
    )
    .unwrap_err()
    .to_string();
    assert!(later.contains("Pending join grant"), "{later}");

    let out = command(home, None)
        .args(["--json", "join", "grants"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let list: Value = serde_json::from_slice(&out.stdout).unwrap();
    let requests = list["requests"].as_array().unwrap();
    assert_eq!(requests.len(), 2, "{list}");
    let names: Vec<_> = requests
        .iter()
        .map(|row| row["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"claude"), "{names:?}");
    let child_name = format!(
        "child-{}",
        &another_core::crypto::sha256_hex(b"helper")[..12]
    );
    assert!(names.contains(&child_name.as_str()), "{names:?}");
}

#[test]
fn approved_root_does_not_approve_its_children() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = Store::open(home).unwrap();
    let callback = |event, payload: Value, grant| {
        let env = HookEnv {
            home: home.into(),
            another_home: home.into(),
            exe: env!("CARGO_BIN_EXE_another").into(),
            join_grant_file: grant,
        };
        hooks::run(
            &store,
            &env,
            event,
            Client::Grok,
            HookInput::parse(&payload.to_string()),
        )
    };
    callback(
        HookEvent::SessionStart,
        json!({"sessionId":"root","cwd":home}),
        Some(issue(home, "grok", 600).unwrap()),
    )
    .unwrap();
    let child = |grant| {
        callback(
            HookEvent::ChildStart,
            json!({"sessionId":"root","subagentId":"helper","cwd":home}),
            grant,
        )
    };
    let label = format!(
        "child-{}",
        &another_core::crypto::sha256_hex(b"helper")[..12]
    );
    for grant in [
        None,
        Some(issue(home, "grok", 600).unwrap()),
        Some(issue(home, &label, 0).unwrap()),
    ] {
        assert!(child(grant).unwrap_err().to_string().contains("join grant"));
    }
    assert_eq!(store.contract_actors().unwrap().len(), 1);
    child(Some(issue(home, &label, 600).unwrap())).unwrap();
    child(None).unwrap();
    assert_eq!(store.contract_actors().unwrap().len(), 2);
}

#[test]
fn concurrent_joins_have_one_winner_and_listing_exposes_only_metadata() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = Store::open(home).unwrap();
    let old = store.join_actor("existing").unwrap();
    let ticket = issue(home, "worker", 600).unwrap();
    let list = || {
        let out = command(home, None)
            .args(["--json", "join", "grants"])
            .output()
            .unwrap();
        assert!(out.status.success());
        serde_json::from_slice::<Value>(&out.stdout).unwrap()
    };
    let before = list();
    assert_eq!(before["joined"], json!([]));
    assert_eq!(before["actors"][0]["id"], old.actor.actor_id);
    assert_eq!(before["actors"][0]["approved"], false);
    let row = &before["pending"][0];
    assert_eq!(row.as_object().unwrap().len(), 3);
    assert_eq!(row["name"], "worker");
    assert!(row["expires_at"].is_i64());
    let verifier = home.join("join-grants").join(row["id"].as_str().unwrap());
    for path in [&ticket, &verifier] {
        assert_eq!(
            fs::metadata(path).unwrap().permissions().mode() & 0o777,
            0o600
        );
    }
    fs::set_permissions(&ticket, fs::Permissions::from_mode(0o644)).unwrap();
    let join = || {
        command(home, Some(&ticket))
            .args(["join", "--name", "worker"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    assert!(!join().wait().unwrap().success());
    fs::set_permissions(&ticket, fs::Permissions::from_mode(0o600)).unwrap();
    let children = [join(), join()];
    assert_eq!(
        children
            .into_iter()
            .map(|mut c| c.wait().unwrap())
            .filter(|s| s.success())
            .count(),
        1
    );
    assert_eq!(list()["pending"], json!([]));
    assert_eq!(store.joined_actors().unwrap().len(), 2);
    assert_eq!(list()["joined"].as_array().unwrap().len(), 1);
}

#[test]
fn old_credential_needs_approval_and_keeps_the_same_mail_after_reapproval() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = Store::open(home).unwrap();
    let old = store.join_actor("legacy").unwrap();
    let id = &old.actor.actor_id;
    let path = home.join(format!("joined-{id}.json"));
    let mut file = fs::File::create(&path).unwrap();
    file.set_permissions(fs::Permissions::from_mode(0o600))
        .unwrap();
    serde_json::to_writer(&mut file, &old.proof).unwrap();
    drop(file);
    let call = |args: &[&str]| {
        command(home, None)
            .env("ANOTHER_CREDENTIAL", &path)
            .args(args)
            .output()
            .unwrap()
    };
    let denial = call(&["inbox"]);
    assert!(!denial.status.success());
    assert!(String::from_utf8_lossy(&denial.stderr).contains("approval required"));
    another::join_grants::approve_actor(&store, id).unwrap();
    assert!(
        call(&["send", &old.actor.name, "migration-check", "history"])
            .status
            .success()
    );
    fs::remove_file(home.join("join-grants").join(format!("{id}.actor"))).unwrap();
    assert!(!call(&["heartbeat"]).status.success());
    assert!(!call(&["inbox"]).status.success());
    another::join_grants::approve_actor(&store, id).unwrap();
    let inbox = call(&["inbox"]);
    assert!(inbox.status.success());
    assert!(String::from_utf8_lossy(&inbox.stdout).contains("migration-check"));
    assert_eq!(store.joined_actors().unwrap().len(), 1);
}

#[test]
fn owner_actions_require_a_terminal_and_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    for args in [
        &["join", "grant", "worker"][..],
        &["join", "grant", "worker", "--owner"],
        &[
            "join",
            "revoke",
            "1234567890abcdef1234567890abcdef",
            "--owner",
        ],
    ] {
        assert!(!command(dir.path(), None)
            .args(args)
            .output()
            .unwrap()
            .status
            .success());
    }
}

#[test]
fn join_grants_text_marks_closed_actors_and_remove_joined_clears_only_that_actor_file() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let closed = join(home, "closed");
    let closed_id = closed["actor"]["id"].as_str().unwrap().to_owned();
    let closed_credential = closed["credential_path"].as_str().unwrap().to_owned();
    let closed_approval = home.join("join-grants").join(format!("{closed_id}.actor"));
    assert!(closed_approval.exists());
    let closed_leave = command(home, None)
        .env("ANOTHER_CREDENTIAL", &closed_credential)
        .arg("leave")
        .output()
        .unwrap();
    assert!(closed_leave.status.success());

    let grants = command(home, None)
        .args(["join", "grants"])
        .output()
        .unwrap();
    assert!(grants.status.success());
    let grants = String::from_utf8(grants.stdout).unwrap();
    assert!(grants.contains(&closed_id), "{grants}");
    assert!(grants.contains("approved, closed"), "{grants}");

    let active = join(home, "active");
    let active_id = active["actor"]["id"].as_str().unwrap().to_owned();
    let active_name = active["actor"]["name"].as_str().unwrap().to_owned();
    let active_credential = active["credential_path"].as_str().unwrap().to_owned();
    let active_approval = home.join("join-grants").join(format!("{active_id}.actor"));
    assert!(active_approval.exists());
    run_owner(home, &["remove-joined", &active_name, "--owner"], "yes");
    assert!(
        !active_approval.exists(),
        "removed actor approval file left behind"
    );
    assert!(
        closed_approval.exists(),
        "remove-joined cleaned another actor's approval file"
    );
    assert!(
        !Path::new(&active_credential).exists(),
        "remove-joined must revoke the removed credential"
    );
}

#[test]
fn owner_can_revoke_a_grant_before_use() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let terminal = |action: &str, target: &str, answer: &str| {
        let mut cmd = Command::new("script");
        let exe = env!("CARGO_BIN_EXE_another");
        if cfg!(target_os = "linux") {
            let line = format!(
                "'{}' join {action} {target} --owner",
                exe.replace('\'', "'\\''")
            );
            cmd.args(["-qec", &line, "/dev/null"]);
        } else {
            cmd.args(["-q", "/dev/null", exe, "join", action, target, "--owner"]);
        }
        let mut child = cmd
            .env("ANOTHER_HOME", home)
            .env_remove("ANOTHER_CREDENTIAL")
            .env("USER", "jacob")
            .env("LOGNAME", "jacob")
            .env("HOSTNAME", "personal")
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        writeln!(child.stdin.as_mut().unwrap(), "{answer}").unwrap();
        child.wait().unwrap();
    };
    let pending = || {
        let output = command(home, None)
            .args(["--json", "join", "grants"])
            .output()
            .unwrap();
        assert!(output.status.success());
        serde_json::from_slice::<Value>(&output.stdout).unwrap()["pending"].clone()
    };
    terminal("grant", "worker", "wrong");
    assert_eq!(pending(), json!([]));
    terminal("grant", "worker", "worker");
    let grants = pending();
    #[cfg(target_os = "linux")]
    if std::fs::read_to_string("/proc/sys/kernel/hostname")
        .unwrap()
        .trim()
        .split('.')
        .next()
        == Some("agents")
        && !Path::new("/etc/another/join-owner.uid").exists()
    {
        // The shared worker cannot become the owner through a PTY or environment.
        assert_eq!(grants, json!([]));
        let out = command(home, None)
            .args(["join", "--name", "worker"])
            .output()
            .unwrap();
        assert!(!out.status.success());
        let out = command(home, None)
            .args(["--json", "join", "grants"])
            .output()
            .unwrap();
        let requests: Value = serde_json::from_slice(&out.stdout).unwrap();
        let id = requests["requests"][0]["id"].as_str().unwrap();
        assert!(another_core::crypto::is_request_nonce(id));
        terminal("approve", id, id);
        let out = command(home, None)
            .args(["--json", "join", "grants"])
            .output()
            .unwrap();
        let after: Value = serde_json::from_slice(&out.stdout).unwrap();
        assert_eq!(after["requests"][0]["approved"], false);
        return;
    }
    let id = grants[0]["id"].as_str().unwrap();
    assert!(another_core::crypto::is_request_nonce(id));
    let copy = home.join("copy");
    fs::copy(home.join("join-grants").join(format!("{id}.ticket")), &copy).unwrap();
    terminal("revoke", id, id);
    assert_eq!(pending(), json!([]));
    assert!(!command(home, Some(&copy))
        .args(["join", "--name", "worker"])
        .output()
        .unwrap()
        .status
        .success());
}

#[test]
fn invalid_bearer_content_is_never_echoed_or_recorded() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    let store = Store::open(home).unwrap();
    let ticket = issue(home, "worker", 600).unwrap();
    let marker = another_core::crypto::random_hex(32).unwrap();
    let invalid = json!({"id":ticket.file_stem().unwrap().to_str().unwrap(),"secret":marker});
    fs::write(&ticket, invalid.to_string()).unwrap();
    for args in [
        &["join", "--name", "worker"][..],
        &["doctor"],
        &["join", "grants"],
    ] {
        let output = command(home, Some(&ticket)).args(args).output().unwrap();
        for bytes in [&output.stdout, &output.stderr] {
            assert!(!String::from_utf8_lossy(bytes).contains(&marker));
        }
    }
    assert!(store.contract_actors().unwrap().is_empty());
    assert!(!serde_json::to_string(&store.events(500).unwrap())
        .unwrap()
        .contains(&marker));
}
