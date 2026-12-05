//! The fields the macOS and Windows probes derive from a command line, the same way the
//! Linux probe derives them from `/proc/<pid>/cmdline`.

use crate::crypto::sha256_hex;

/// The hash of a whole command line, or an empty string when the command line could not
/// be read. An unread command line is unknown, not empty: hashing nothing would give every
/// such process the same hash, so unrelated jobs in one directory would look like
/// duplicates. Duplicate detection skips an empty hash.
pub(super) fn command_hash(cmdline: &[u8]) -> String {
    if cmdline.is_empty() {
        String::new()
    } else {
        sha256_hex(cmdline)
    }
}

/// The executable's file name from its first argument: the last path component, without
/// `.exe` on Windows.
pub(super) fn exe_name(first: &str) -> String {
    let name = first.rsplit(['/', '\\']).next().unwrap_or(first);
    if cfg!(windows) {
        let len = name.len();
        if len > 4 && name.is_char_boundary(len - 4) && name[len - 4..].eq_ignore_ascii_case(".exe")
        {
            return name[..len - 4].to_string();
        }
    }
    name.to_string()
}

/// The argument after the executable when it is a plain word (`test` in `cargo test`).
pub(super) fn verb(second: Option<&str>) -> Option<String> {
    second
        .filter(|a| {
            !a.is_empty()
                && a.len() <= 32
                && a.chars()
                    .all(|c| c.is_ascii_lowercase() || c == '-' || c == '_')
        })
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::{command_hash, exe_name, verb};

    #[test]
    fn an_unread_command_line_has_no_hash() {
        assert_eq!(command_hash(b""), "");
        assert_eq!(command_hash(b"cargo\0test\0").len(), 64);
        assert_ne!(
            command_hash(b"cargo\0test\0"),
            command_hash(b"cargo\0build\0")
        );
    }

    #[test]
    fn exe_name_is_the_file_name() {
        assert_eq!(exe_name("/usr/local/bin/cargo"), "cargo");
        assert_eq!(exe_name("cargo"), "cargo");
        if cfg!(windows) {
            assert_eq!(exe_name(r"C:\Users\me\.cargo\bin\cargo.exe"), "cargo");
            assert_eq!(exe_name("CARGO.EXE"), "CARGO");
            assert_eq!(exe_name(".exe"), ".exe");
        }
    }

    #[test]
    fn verb_is_a_plain_word_only() {
        assert_eq!(verb(Some("test")), Some("test".into()));
        assert_eq!(verb(Some("run-all_x")), Some("run-all_x".into()));
        assert_eq!(verb(Some("--release")), Some("--release".into()));
        assert_eq!(verb(Some("Test")), None);
        assert_eq!(verb(Some("tok=abc")), None);
        assert_eq!(verb(Some("")), None);
        assert_eq!(verb(None), None);
    }
}
