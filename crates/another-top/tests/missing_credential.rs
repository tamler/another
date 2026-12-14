use std::process::Command;

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn missing_plugin_credential_has_a_clear_message() {
    let output = Command::new(env!("CARGO_BIN_EXE_another-top"))
        .arg("--once")
        .env_remove("ANOTHER_PLUGIN_CREDENTIAL")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", text(&output.stderr));
    let stderr = text(&output.stderr);
    assert!(
        stderr.contains("another-top needs a plugin credential"),
        "{stderr}"
    );
    assert!(stderr.contains("ANOTHER_PLUGIN_CREDENTIAL"), "{stderr}");
}
