use std::path::Path;
use std::process::Command;

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[cfg(unix)]
#[test]
fn once_mode_uses_only_read_commands_and_shows_only_the_quit_key() {
    use std::os::unix::fs::PermissionsExt;

    let dir = tempfile::tempdir().unwrap();
    let log = dir.path().join("calls.log");
    let fake = dir.path().join("fake-another");
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
    std::fs::write(
        &fake,
        format!(
            "#!/bin/sh
set -eu
printf '%s\n' \"$*\" >> '{log}'
case \"$*\" in
  \"--json plugin feed read\"*) cat '{feed}' ;;
  \"--json board --limit 50\") cat '{board}' ;;
  \"--json resources\") cat '{resources}' ;;
  \"--json orphans --no-scan\") cat '{orphans}' ;;
  *) echo \"unexpected args: $*\" >&2; exit 1 ;;
esac
",
            log = log.display(),
            feed = fixtures.join("plugin-feed.json").display(),
            board = fixtures.join("board.json").display(),
            resources = fixtures.join("resources.json").display(),
            orphans = fixtures.join("orphans.json").display(),
        ),
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();

    let credential = dir.path().join("plugin.json");
    std::fs::write(&credential, "{}\n").unwrap();
    let output = Command::new(env!("CARGO_BIN_EXE_another-top"))
        .args(["--once", "--credential"])
        .arg(&credential)
        .env("ANOTHER_TOP_ANOTHER_BIN", &fake)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));

    let stdout = text(&output.stdout);
    assert!(
        stdout.contains("another-top  read-only companion"),
        "{stdout}"
    );
    assert!(stdout.contains("Recent presence feed events"), "{stdout}");
    assert!(!stdout.contains("approve"), "{stdout}");
    assert!(!stdout.contains("reap"), "{stdout}");
    assert!(!stdout.contains("wake"), "{stdout}");

    let calls = std::fs::read_to_string(&log).unwrap();
    let calls: Vec<&str> = calls.lines().collect();
    assert_eq!(calls.len(), 4, "{calls:?}");
    assert!(calls[0].contains("plugin feed read"), "{calls:?}");
    assert!(calls[1].contains(" board --limit 50"), "{calls:?}");
    assert_eq!(calls[2], "--json resources", "{calls:?}");
    assert_eq!(calls[3], "--json orphans --no-scan", "{calls:?}");
    for call in calls {
        assert!(!call.contains(" queue "), "{call}");
        assert!(!call.contains("wake"), "{call}");
        assert!(!call.contains("reap"), "{call}");
        assert!(!call.contains("release"), "{call}");
    }
}
