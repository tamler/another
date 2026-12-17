use std::process::Command;

use another_core::{
    alerts::{EmitCaller, ExternalFact},
    PluginPostGrant, PluginReadGrant, Program, RegisterAgent, Store,
};

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn setup_plugin_home() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let store = Store::open(&home).unwrap();
    let project = dir.path().join("shop");
    std::fs::create_dir_all(&project).unwrap();
    store
        .register_agent(RegisterAgent {
            name: "ann".into(),
            program: Program::Claude,
            project: Some(project.to_string_lossy().into_owned()),
            model: None,
            description: None,
        })
        .unwrap();
    let approved = store
        .approve_plugin(
            &home,
            "lane-watch",
            Some(PluginReadGrant {
                projects: Vec::new(),
                projectless: true,
                events: vec!["lane.done".into()],
                agents: Vec::new(),
                nodes: Vec::new(),
                statuses: Vec::new(),
            }),
            Some(PluginPostGrant {
                projects: vec!["shop".into()],
                events: vec!["plugin.report".into()],
                max_body_bytes: 64,
                max_posts_per_minute: 5,
            }),
        )
        .unwrap();
    store
        .emit_external(
            &home,
            &EmitCaller::Owner,
            "lane.done",
            ExternalFact {
                lane: Some("lane-a".into()),
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
    (dir, home, approved.credential_path.into())
}

#[test]
fn plugin_feed_commands_use_plugin_credentials_even_with_actor_credentials_in_env() {
    let (dir, home, credential) = setup_plugin_home();
    let actor_credential = dir.path().join("actor-credential.json");
    std::fs::write(&actor_credential, "{}\n").unwrap();

    let read_with_flag = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&home)
        .args([
            "plugin",
            "feed",
            "read",
            "--json",
            "--credential",
            credential.to_str().unwrap(),
            "--replay",
            "from_start",
        ])
        .env("ANOTHER_CREDENTIAL", &actor_credential)
        .output()
        .unwrap();
    assert!(
        read_with_flag.status.success(),
        "{}",
        text(&read_with_flag.stderr)
    );
    let stdout = text(&read_with_flag.stdout);
    assert!(stdout.contains("\"plugin\": \"lane-watch\""), "{stdout}");
    assert!(stdout.contains("\"event\": \"lane.done\""), "{stdout}");

    let read_with_env = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&home)
        .args(["plugin", "feed", "read", "--json", "--replay", "from_start"])
        .env("ANOTHER_CREDENTIAL", &actor_credential)
        .env("ANOTHER_PLUGIN_CREDENTIAL", &credential)
        .output()
        .unwrap();
    assert!(
        read_with_env.status.success(),
        "{}",
        text(&read_with_env.stderr)
    );
    assert!(
        text(&read_with_env.stdout).contains("\"event\": \"lane.done\""),
        "{}",
        text(&read_with_env.stdout)
    );

    let post = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&home)
        .args([
            "plugin",
            "feed",
            "post",
            "--json",
            "--credential",
            credential.to_str().unwrap(),
            "--event",
            "plugin.report",
            "--project",
            "shop",
            "--summary",
            "nightly ready",
        ])
        .env("ANOTHER_CREDENTIAL", &actor_credential)
        .output()
        .unwrap();
    assert!(post.status.success(), "{}", text(&post.stderr));
    let stdout = text(&post.stdout);
    assert!(stdout.contains("\"event\": \"plugin.report\""), "{stdout}");
    assert!(stdout.contains("\"created\": true"), "{stdout}");
}

#[cfg(unix)]
#[test]
fn built_in_plugin_commands_do_not_dispatch_an_external_another_plugin_process() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let bin_dir = dir.path().join("bin");
    std::fs::create_dir_all(&bin_dir).unwrap();
    let sentinel = dir.path().join("external-ran");
    let script = bin_dir.join("another-plugin");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf 'external\\n' > '{}'\nexit 97\n",
            sentinel.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let init = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&home)
        .arg("init")
        .env("PATH", &bin_dir)
        .output()
        .unwrap();
    assert!(init.status.success(), "{}", text(&init.stderr));

    let list = Command::new(env!("CARGO_BIN_EXE_another"))
        .arg("--home")
        .arg(&home)
        .args(["plugin", "list", "--json"])
        .env("PATH", &bin_dir)
        .output()
        .unwrap();
    assert!(list.status.success(), "{}", text(&list.stderr));
    assert_eq!(text(&list.stdout).trim(), "[]");
    assert!(!sentinel.exists(), "external another-plugin was executed");
}
