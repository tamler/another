//! One directory is one project, whichever way its path was spelled and whichever entry
//! point (CLI or MCP) named it first. Spellings covered: a symlink to the directory (as
//! macOS `/var` is to `/private/var`), and on Windows the path as the OS hands it out
//! (short 8.3 names, the drive-letter case, no `\\?\` prefix) against its canonical form.
//!
//! Plain-name registration and holds are the operator repair surface since SPEC-B7, so the
//! CLI runs with `--unguarded-repair` and MCP is served by `AnotherMcp::legacy_repair`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use another::mcp::AnotherMcp;
use another_core::Store;
use rmcp::model::{CallToolRequestParams, ClientConfig};
use rmcp::service::RunningService;
use rmcp::{RoleClient, ServiceExt};
use serde_json::{json, Value};

type Client = RunningService<RoleClient, ClientConfig>;

async fn mcp(home: &Path) -> Client {
    let store = Store::open(home).unwrap();
    let (server_io, client_io) = tokio::io::duplex(64 * 1024);
    tokio::spawn(async move {
        let server = AnotherMcp::legacy_repair(store)
            .serve(server_io)
            .await
            .unwrap();
        let _ = server.waiting().await;
    });
    ClientConfig::default().serve(client_io).await.unwrap()
}

async fn call(client: &Client, tool: &str, args: Value) -> Value {
    let res = client
        .call_tool(
            CallToolRequestParams::new(tool.to_string())
                .with_arguments(args.as_object().cloned().unwrap()),
        )
        .await
        .unwrap();
    assert_ne!(res.is_error, Some(true), "{tool} failed: {res:?}");
    res.structured_content.expect("structured output")
}

fn cli(home: &Path, cwd: &Path, args: &[&str]) -> Value {
    let mut all = vec!["--json", "--unguarded-repair"];
    all.extend_from_slice(args);
    let out = Command::new(env!("CARGO_BIN_EXE_another"))
        .args(&all)
        .current_dir(cwd)
        .env("ANOTHER_HOME", home)
        .env_remove("ANOTHER_AGENT")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{args:?}: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).unwrap()
}

/// The registered project paths. None may carry a Windows `\\?\` verbatim prefix: the store
/// rewrites separators to `/`, which a verbatim path does not accept, so such a project's
/// `.git` is never found and its sibling checkouts drop off the board.
fn project_paths(home: &Path) -> Vec<String> {
    let paths: Vec<String> = Store::open(home)
        .unwrap()
        .projects()
        .unwrap()
        .into_iter()
        .map(|p| p.abs_path)
        .collect();
    assert!(
        paths.iter().all(|p| !p.starts_with(r"\\?\")),
        "verbatim project path: {paths:?}"
    );
    paths
}

/// A directory and a second spelling of the same directory.
struct Spellings {
    _dir: tempfile::TempDir,
    home: PathBuf,
    /// The spelling an MCP client would send as given.
    given: PathBuf,
}

fn spellings() -> Spellings {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let real = dir.path().join("work").join("shop");
    std::fs::create_dir_all(&real).unwrap();
    #[cfg(unix)]
    let given = {
        let link = dir.path().join("shop-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        link
    };
    #[cfg(not(unix))]
    let given = real.clone();
    Spellings {
        _dir: dir,
        home,
        given,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_ensure_project_and_the_cli_agree_on_one_project() {
    let s = spellings();
    let given = s.given.to_string_lossy().into_owned();
    // The CLI registers the directory from inside it (it resolves the path).
    cli(
        &s.home,
        &s.given,
        &[
            "agent",
            "register",
            "w",
            "--program",
            "codex",
            "--project",
            ".",
        ],
    );
    // An MCP client names the same directory as it knows it.
    let client = mcp(&s.home).await;
    let p = call(&client, "ensure_project", json!({ "path": given })).await;
    let paths = project_paths(&s.home);
    assert_eq!(
        paths.len(),
        1,
        "one directory, two projects: {paths:?} (mcp gave {p})"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_first_then_the_cli_still_one_project() {
    let s = spellings();
    let given = s.given.to_string_lossy().into_owned();
    let client = mcp(&s.home).await;
    call(&client, "ensure_project", json!({ "path": given })).await;
    cli(
        &s.home,
        &s.given,
        &[
            "agent",
            "register",
            "w",
            "--program",
            "codex",
            "--project",
            ".",
        ],
    );
    let paths = project_paths(&s.home);
    assert_eq!(paths.len(), 1, "{paths:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_register_agent_with_a_project_path_uses_the_same_project() {
    let s = spellings();
    let given = s.given.to_string_lossy().into_owned();
    cli(
        &s.home,
        &s.given,
        &[
            "agent",
            "register",
            "w",
            "--program",
            "codex",
            "--project",
            ".",
        ],
    );
    let client = mcp(&s.home).await;
    call(
        &client,
        "register_agent",
        json!({ "name": "c", "program": "claude", "project": given }),
    )
    .await;
    let paths = project_paths(&s.home);
    assert_eq!(paths.len(), 1, "{paths:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_mcp_hold_through_another_spelling_conflicts_with_a_cli_hold() {
    let s = spellings();
    let given = s.given.to_string_lossy().into_owned();
    cli(
        &s.home,
        &s.given,
        &[
            "agent",
            "register",
            "w",
            "--program",
            "codex",
            "--project",
            ".",
        ],
    );
    cli(
        &s.home,
        &s.given,
        &[
            "agent",
            "register",
            "c",
            "--program",
            "claude",
            "--project",
            ".",
        ],
    );
    cli(
        &s.home,
        &s.given,
        &["hold", "acquire", "-a", "w", "src/lib.rs"],
    );
    let client = mcp(&s.home).await;
    let file = s
        .given
        .join("src")
        .join("lib.rs")
        .to_string_lossy()
        .into_owned();
    let out = call(
        &client,
        "hold_paths",
        json!({ "agent": "c", "action": "check", "project": given, "paths": [file] }),
    )
    .await;
    let conflicts = out["conflicts"].as_array().cloned().unwrap_or_default();
    assert_eq!(conflicts.len(), 1, "{out}");
}

/// `agent register --project PATH` and `board --project PATH` with the other spelling given
/// explicitly. On Windows `.` itself comes back as the short-name spelling (seen in CI);
/// on macOS the working directory comes back resolved, so an explicit path is the probe.
#[tokio::test(flavor = "multi_thread")]
async fn an_explicit_cli_project_path_is_resolved_too() {
    let s = spellings();
    let given = s.given.to_string_lossy().into_owned();
    let client = mcp(&s.home).await;
    call(&client, "ensure_project", json!({ "path": given })).await;
    let elsewhere = s.home.parent().unwrap().to_path_buf();
    cli(
        &s.home,
        &elsewhere,
        &[
            "agent",
            "register",
            "w",
            "--program",
            "codex",
            "--project",
            &given,
        ],
    );
    let paths = project_paths(&s.home);
    assert_eq!(paths.len(), 1, "{paths:?}");
    let board = cli(&s.home, &elsewhere, &["board", "--project", &given]);
    assert_eq!(
        board["projects"].as_array().map(Vec::len),
        Some(1),
        "{board}"
    );
}

/// `agent register --project PATH` and then the repair hook run from the same directory
/// under the other spelling: one git checkout stays one project and one agent. The repair
/// hook used to register the checkout lexically, so a symlink (or on Windows a short name)
/// split it into `shop` and `shop-link` (or `shop-2`), each with its own `claude@...`.
#[test]
fn an_alias_registration_and_the_repair_hook_agree_on_one_project() {
    use std::io::Write;
    let s = spellings();
    let given = s.given.to_string_lossy().into_owned();
    std::fs::create_dir_all(s.given.join(".git")).unwrap();
    let elsewhere = s.home.parent().unwrap().to_path_buf();
    let registered = cli(
        &s.home,
        &elsewhere,
        &[
            "agent",
            "register",
            "claude",
            "--program",
            "claude",
            "--project",
            &given,
        ],
    );
    let user_home = elsewhere.join("user");
    std::fs::create_dir_all(&user_home).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_another"))
        .args([
            "--unguarded-repair",
            "hook",
            "run",
            "session-start",
            "--client",
            "claude",
        ])
        .current_dir(&elsewhere)
        .env("ANOTHER_HOME", &s.home)
        .env("HOME", &user_home)
        .env_remove("ANOTHER_AGENT")
        .env_remove("GROK_HOOK_EVENT")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            json!({ "session_id": "s1", "cwd": given })
                .to_string()
                .as_bytes(),
        )
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let paths = project_paths(&s.home);
    assert_eq!(paths.len(), 1, "{paths:?}");
    let agents: Vec<String> = Store::open(&s.home)
        .unwrap()
        .agents()
        .unwrap()
        .into_iter()
        .map(|a| a.address)
        .collect();
    assert_eq!(
        agents,
        vec![registered["address"].as_str().unwrap().to_string()]
    );
}
