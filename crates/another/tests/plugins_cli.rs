use std::process::Command;

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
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
