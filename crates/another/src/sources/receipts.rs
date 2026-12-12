use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
#[cfg(unix)]
use std::os::unix::{
    ffi::OsStrExt,
    fs::OpenOptionsExt,
    io::{AsRawFd, FromRawFd},
};
use std::path::Path;

use another_core::alerts::ExternalFact;
use another_core::crypto::sha256_hex;

const MAX_RECEIPT_BYTES: u64 = 64 * 1024;

#[derive(Default)]
pub(super) struct State {
    samples: BTreeMap<String, (String, u8)>,
}

pub(super) fn poll(root: &Path, state: &mut State) -> Vec<super::Observation> {
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    #[cfg(unix)]
    let Ok(root_fd) = open_directory(root) else {
        return Vec::new();
    };
    let mut observations = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for entry in entries.flatten() {
        let lane_name = entry.file_name();
        #[cfg(unix)]
        let Ok(dir_fd) = openat_file(
            root_fd.as_raw_fd(),
            &lane_name,
            libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK,
        ) else {
            continue;
        };
        #[cfg(unix)]
        if !dir_fd.metadata().is_ok_and(|metadata| metadata.is_dir()) {
            continue;
        }
        #[cfg(not(unix))]
        let dir_fd = entry.path();
        let target = root.join(&lane_name);
        let Some(lane) = lane_name.to_str() else {
            continue;
        };
        for name in ["DONE.md", "STATUS.md", "REVIEW.md"] {
            let Some(contents) = read_inside(root, &target, &dir_fd, name) else {
                continue;
            };
            let path = target.join(name);
            let key = path.to_string_lossy().into_owned();
            seen.insert(key.clone());
            if stable(state, &key, &contents) {
                let Some((event, revision, fact)) = receipt(name, &contents, lane, &path) else {
                    continue;
                };
                observations.push(super::Observation {
                    key,
                    revision,
                    event,
                    fact,
                });
            }
        }
    }
    state.samples.retain(|key, _| seen.contains(key));
    observations
}

#[cfg(unix)]
fn read_inside(_root: &Path, _lane: &Path, dir_fd: &impl AsRawFd, name: &str) -> Option<String> {
    let name_os = std::ffi::OsStr::new(name);
    let file = openat_file(
        dir_fd.as_raw_fd(),
        name_os,
        libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_RDONLY,
    )
    .ok()?;
    read_bounded(file)
}

#[cfg(not(unix))]
fn read_inside(root: &Path, lane: &Path, _dir_fd: &Path, name: &str) -> Option<String> {
    let path = lane.join(name);
    let canonical = fs::canonicalize(&path).ok()?;
    if lane.is_symlink() || path.is_symlink() || !canonical.starts_with(root) {
        return None;
    }
    read_bounded(fs::File::open(canonical).ok()?)
}

fn read_bounded(file: fs::File) -> Option<String> {
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_RECEIPT_BYTES {
        return None;
    }
    let mut bytes = Vec::with_capacity(metadata.len() as usize);
    file.take(MAX_RECEIPT_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    if bytes.len() as u64 > MAX_RECEIPT_BYTES {
        return None;
    }
    String::from_utf8(bytes).ok()
}

#[cfg(unix)]
fn open_directory(path: &Path) -> std::io::Result<fs::File> {
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
}

#[cfg(unix)]
fn openat_file(parent_fd: i32, name: &std::ffi::OsStr, flags: i32) -> std::io::Result<fs::File> {
    let name = std::ffi::CString::new(name.as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    // SAFETY: `name` is a valid, NUL-terminated path component and the returned descriptor
    // is immediately owned by File. O_NOFOLLOW prevents traversing a symlink at this level.
    let fd = unsafe { libc::openat(parent_fd, name.as_ptr(), flags | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: openat returned a fresh descriptor owned by this call.
    Ok(unsafe { fs::File::from_raw_fd(fd) })
}

fn stable(state: &mut State, key: &str, contents: &str) -> bool {
    let sample = sha256_hex(contents.as_bytes());
    let count = match state.samples.get(key) {
        Some((old, count)) if old == &sample => count.saturating_add(1),
        _ => 1,
    };
    state.samples.insert(key.to_owned(), (sample, count));
    count == 2
}

fn receipt(
    name: &str,
    contents: &str,
    lane: &str,
    path: &Path,
) -> Option<(&'static str, String, ExternalFact)> {
    let fact = match name {
        "DONE.md" => {
            if contents.trim().is_empty() || contains_not_done(contents) {
                return None;
            }
            ExternalFact {
                lane: Some(lane.to_owned()),
                status: Some("completed".to_owned()),
                receipt_path: Some(path.to_string_lossy().into_owned()),
                ..Default::default()
            }
        }
        "STATUS.md" => {
            let values = fields(contents);
            let current = values.get("status").or_else(|| values.get("state"))?;
            let status = if current.eq_ignore_ascii_case("needs_input")
                || current.eq_ignore_ascii_case("needs input")
            {
                "needs_input"
            } else if current.eq_ignore_ascii_case("blocked") {
                "blocked"
            } else if current.eq_ignore_ascii_case("cleared")
                || current.eq_ignore_ascii_case("ready")
                || current.eq_ignore_ascii_case("working")
                || current.eq_ignore_ascii_case("running")
            {
                "cleared"
            } else {
                return None;
            };
            ExternalFact {
                lane: Some(lane.to_owned()),
                status: Some(status.to_owned()),
                receipt_path: Some(path.to_string_lossy().into_owned()),
                ..Default::default()
            }
        }
        "REVIEW.md" => {
            let fields = fields(contents);
            let status = fields
                .get("verdict")
                .or_else(|| fields.get("status"))?
                .to_ascii_lowercase();
            let pr = fields
                .get("pr")
                .map(|s| s.to_ascii_lowercase())
                .or_else(|| {
                    lane.split(['-', '_']).find_map(|part| {
                        let number = part.strip_prefix("pr")?;
                        (!number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
                            .then(|| format!("#{number}"))
                    })
                })?;
            let sha = fields
                .get("head_sha")
                .or_else(|| fields.get("head sha"))
                .or_else(|| fields.get("head"))?
                .to_ascii_lowercase();
            ExternalFact {
                lane: Some(lane.to_owned()),
                status: Some(status),
                pr: Some(pr),
                head_sha: Some(sha),
                receipt_path: Some(path.to_string_lossy().into_owned()),
                ..Default::default()
            }
        }
        _ => return None,
    };
    let event = match (name, fact.status.as_deref()) {
        ("DONE.md", _) => "lane.done",
        ("STATUS.md", Some("blocked")) => "lane.blocked",
        ("STATUS.md", Some("needs_input")) => "lane.needs_input",
        ("STATUS.md", _) => "",
        ("REVIEW.md", _) => "review.verdict",
        _ => return None,
    };
    let revision = match name {
        "DONE.md" => format!("lane.done:{}", sha256_hex(contents.as_bytes())),
        "STATUS.md" => format!("status:{}", fact.status.as_deref().unwrap_or("")),
        "REVIEW.md" => format!(
            "review:{}:{}:{}",
            fact.status.as_deref().unwrap_or(""),
            fact.pr.as_deref().unwrap_or(""),
            fact.head_sha.as_deref().unwrap_or("")
        ),
        _ => return None,
    };
    Some((event, revision, fact))
}

fn contains_not_done(contents: &str) -> bool {
    contents.to_ascii_lowercase().contains("not done")
}

fn fields(contents: &str) -> BTreeMap<String, String> {
    contents
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once(':')?;
            let key = key
                .trim()
                .trim_matches(['|', '*', '`', ' ', '#', '-'])
                .to_ascii_lowercase();
            let value = value
                .trim()
                .trim_matches(['|', '*', '`', ' ', '"', '\'', '-'])
                .to_owned();
            matches!(
                key.as_str(),
                "status" | "state" | "verdict" | "pr" | "head_sha" | "head sha" | "head"
            )
            .then_some((key, value))
        })
        .collect()
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn write(root: &Path, lane: &str, name: &str, text: &str) {
        let dir = root.join(lane);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join(name), text).unwrap();
    }

    #[test]
    fn receipt_files_are_debounced_and_revisions_are_identified() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "lane-a", "DONE.md", "finished successfully\n");
        let mut state = State::default();
        assert!(poll(temp.path(), &mut state).is_empty());
        let first = poll(temp.path(), &mut state);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].event, "lane.done");
        assert!(poll(temp.path(), &mut state).is_empty());

        write(temp.path(), "lane-a", "DONE.md", "finished revision two\n");
        assert!(poll(temp.path(), &mut state).is_empty());
        let revision = poll(temp.path(), &mut state);
        assert_eq!(revision.len(), 1);
        assert_ne!(revision[0].revision, first[0].revision);
    }

    #[test]
    fn placeholders_status_and_review_are_interpreted() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "lane-a", "DONE.md", "Not done yet.\n");
        write(temp.path(), "lane-a", "STATUS.md", "- Status: blocked\n");
        write(
            temp.path(),
            "lane-a",
            "REVIEW.md",
            "status: approve\npr: 42\nhead_sha: abcdef1\n",
        );
        let mut state = State::default();
        assert!(poll(temp.path(), &mut state).is_empty());
        let events = poll(temp.path(), &mut state);
        assert_eq!(events.len(), 2);
        assert!(events.iter().any(|event| event.event == "lane.blocked"));
        let review = events
            .iter()
            .find(|event| event.event == "review.verdict")
            .unwrap();
        assert_eq!(review.fact.pr.as_deref(), Some("42"));
        assert_eq!(review.fact.head_sha.as_deref(), Some("abcdef1"));
    }

    #[test]
    fn lane_name_can_supply_the_review_pr() {
        let temp = tempfile::tempdir().unwrap();
        write(
            temp.path(),
            "app-pr42-review",
            "REVIEW.md",
            "Verdict: FAIL\nHead: abc0123",
        );
        let mut state = State::default();
        assert!(poll(temp.path(), &mut state).is_empty());
        let sample = poll(temp.path(), &mut state).pop().unwrap();
        assert_eq!(sample.fact.status.as_deref(), Some("fail"));
        assert_eq!(sample.fact.pr.as_deref(), Some("#42"));
        assert_eq!(sample.fact.head_sha.as_deref(), Some("abc0123"));
    }

    #[test]
    fn status_changes_and_clear_are_reported_after_stability() {
        let temp = tempfile::tempdir().unwrap();
        write(temp.path(), "lane-a", "STATUS.md", "status: needs_input\n");
        let mut state = State::default();
        assert!(poll(temp.path(), &mut state).is_empty());
        assert_eq!(poll(temp.path(), &mut state)[0].event, "lane.needs_input");
        write(temp.path(), "lane-a", "STATUS.md", "status: working\n");
        assert!(poll(temp.path(), &mut state).is_empty());
        assert_eq!(poll(temp.path(), &mut state)[0].event, "");
    }

    #[test]
    fn symlink_escape_and_oversized_receipts_are_ignored() {
        let temp = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        write(
            outside.path(),
            "elsewhere",
            "DONE.md",
            "secret completion\n",
        );
        fs::create_dir_all(temp.path().join("lanes")).unwrap();
        symlink(outside.path().join("elsewhere"), temp.path().join("escape")).unwrap();
        symlink(
            outside.path().join("elsewhere/DONE.md"),
            temp.path().join("lanes/DONE.md"),
        )
        .unwrap();
        write(temp.path(), "large", "DONE.md", &"x".repeat(70 * 1024));
        let mut state = State::default();
        assert!(poll(temp.path(), &mut state).is_empty());
        assert!(poll(temp.path(), &mut state).is_empty());
    }
}
