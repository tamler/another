//! The `resume` transport: notification-only fallback for sessions running outside any
//! terminal pane.
//!
//! Another is a communication and information channel only and never starts or resumes a
//! harness process. A hook outside any pane records a `resume` row (the session id, the
//! harness, the directory, and ancestor process evidence) so the daemon can send a desktop
//! notification ([`Notifier`]) when mail or an alert waits. Messages stay unread in the
//! inbox and are delivered on the session's next natural turn or inbox read.

use std::path::PathBuf;
use std::process::Command;
#[cfg(unix)]
use std::process::Stdio;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

use super::{bare, ListResult, Observation, State, Transport, WakeOutcome, WakeResult};
use crate::wake::Bounded;

/// Longest wake line, in characters.
const MAX_LINE_CHARS: usize = 1000;
/// How long one notifier command may run.
const NOTIFY_DEADLINE: Duration = Duration::from_secs(5);

/// The transport name of a session that is outside every pane.
pub const NAME: &str = "resume";
/// The row target once the session-end hook ran.
pub const ENDED: &str = "ended";
/// Why headless resume never runs a harness process.
pub const DISABLED_REASON: &str =
    "headless resume is disabled: Another is notification-only and never starts or resumes a harness process";

/// Always `None`: Another never constructs or runs a harness resume command.
pub fn resume_argv(_client: &str, _session: &str, _line: &str) -> Option<Vec<String>> {
    None
}

/// Always `false`: headless resume is disabled for every harness.
pub fn can_resume(_client: &str) -> bool {
    false
}

/// Legacy environment variable kept for compatibility when walking ancestor processes.
pub const PARENT_ENV: &str = "ANOTHER_RESUME_PARENT";

/// The row target for a session running now: the hook's ancestor processes.
pub fn live_target() -> String {
    let chain = ancestors();
    if chain.is_empty() {
        "unknown".to_string()
    } else {
        let list: Vec<String> = chain.iter().map(|p| p.to_string()).collect();
        format!("pids:{}", list.join(","))
    }
}

#[cfg(unix)]
fn parent_of(pid: u32) -> Option<u32> {
    if let Ok(stat) = std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        // pid (comm) state ppid ...; comm may hold spaces and parentheses.
        let rest = stat.rsplit_once(')')?.1;
        return rest.split_whitespace().nth(1)?.parse().ok();
    }
    let out = Command::new("ps")
        .args(["-o", "ppid=", "-p", &pid.to_string()])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    String::from_utf8_lossy(&out.stdout).trim().parse().ok()
}

#[cfg(unix)]
fn ancestors() -> Vec<u32> {
    let mut chain = Vec::new();
    // SAFETY: getppid has no preconditions.
    let mut pid = unsafe { libc::getppid() } as u32;
    let stop: Option<u32> = std::env::var(PARENT_ENV).ok().and_then(|v| v.parse().ok());
    while pid > 1 && chain.len() < 8 && !chain.contains(&pid) && Some(pid) != stop {
        chain.push(pid);
        match parent_of(pid) {
            Some(next) => pid = next,
            None => break,
        }
    }
    chain
}

#[cfg(not(unix))]
fn ancestors() -> Vec<u32> {
    Vec::new()
}

#[cfg(unix)]
fn alive(pid: libc::pid_t) -> bool {
    // SAFETY: signal 0 only checks that the process exists. `pid` is positive, so this
    // never reaches a process group.
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(not(unix))]
fn alive(_pid: i32) -> bool {
    true
}

/// What the row's target says about the interactive process: `Ok` when it is gone, `Err`
/// with the reason when it may be there.
pub fn process_gone(target: &str) -> Result<(), String> {
    if target == ENDED {
        return Ok(());
    }
    let Some(list) = target.strip_prefix("pids:") else {
        return Err("no record of the session's process".into());
    };
    // Every entry must be a positive process id; one bad entry means the record cannot be
    // trusted, so the session counts as possibly live.
    let mut pids: Vec<i32> = Vec::new();
    for token in list.split(',') {
        match token.parse::<i32>() {
            Ok(pid) if pid > 0 => pids.push(pid),
            _ => {
                return Err(format!(
                    "the session's process record is malformed ({token:?})"
                ))
            }
        }
    }
    match pids.iter().find(|p| alive(**p)) {
        Some(p) => Err(format!("process {p} of the session's terminal is alive")),
        None => Ok(()),
    }
}

/// The resume transport of one session row. Process-starting headless resume is disabled,
/// so `wake` never spawns a harness process.
pub struct ResumeTransport {
    pub client: String,
    pub session_id: String,
    pub cwd: PathBuf,
    /// Inert: headless resume is disabled and never runs a program.
    pub program: Option<PathBuf>,
    /// Inert: headless resume is disabled and never spawns a child.
    pub home: Option<PathBuf>,
    /// Inert: headless resume is disabled and never watches a child.
    pub window: Duration,
}

impl ResumeTransport {
    pub fn new(client: &str, session_id: &str, cwd: &str) -> ResumeTransport {
        ResumeTransport {
            client: client.to_string(),
            session_id: session_id.to_string(),
            cwd: PathBuf::from(cwd),
            program: None,
            home: None,
            window: Duration::from_secs(3),
        }
    }

    /// Kept for source compatibility; inert because headless resume is disabled.
    pub fn with_home(mut self, home: Option<&std::path::Path>) -> ResumeTransport {
        self.home = home.map(|h| h.to_path_buf());
        self
    }
}

impl Transport for ResumeTransport {
    fn name(&self) -> &str {
        NAME
    }

    fn wake(&self, _target: &str, _line: &str, _cancel: Option<&AtomicBool>) -> WakeResult {
        WakeResult::new(WakeOutcome::Undelivered, DISABLED_REASON)
    }

    fn started_pid(&self) -> Option<u32> {
        None
    }

    fn status(&self, target: &str, _cancel: Option<&AtomicBool>) -> Observation {
        let mut seen = match process_gone(target) {
            Ok(()) => bare(State::Idle, "the session's process is gone"),
            Err(why) => bare(State::Working, why),
        };
        seen.session_id = Some(self.session_id.clone());
        seen
    }

    fn list(&self, _cancel: Option<&AtomicBool>) -> ListResult {
        ListResult::Unsupported
    }

    fn wake_argv(&self, _target: &str, _line: &str) -> Vec<Vec<String>> {
        Vec::new()
    }
}

/// One desktop notification: `osascript` on macOS, `notify-send` on Linux, otherwise a log
/// line. Text goes as an argument, never into a shell or a script body.
#[derive(Default)]
pub struct Notifier {
    /// Run this instead of the platform's notifier (tests).
    pub program: Option<PathBuf>,
}

impl Notifier {
    pub fn argv(&self, title: &str, text: &str) -> Option<Vec<String>> {
        let s = |x: &str| x.to_string();
        let mut argv = if cfg!(target_os = "macos") {
            vec![
                s("osascript"),
                s("-e"),
                s("on run argv"),
                s("-e"),
                s("display notification (item 1 of argv) with title (item 2 of argv)"),
                s("-e"),
                s("end run"),
                s("--"),
                s(text),
                s(title),
            ]
        } else if cfg!(target_os = "linux") {
            vec![
                s("notify-send"),
                s("-a"),
                s("Another"),
                s("--"),
                s(title),
                s(text),
            ]
        } else if let Some(program) = &self.program {
            vec![program.display().to_string(), s(title), s(text)]
        } else {
            return None;
        };
        if let Some(program) = &self.program {
            argv[0] = program.display().to_string();
        }
        Some(argv)
    }

    /// Whether a notifier ran and succeeded. Bounded in time and stopped by `cancel`.
    pub fn send(&self, title: &str, text: &str, cancel: Option<&AtomicBool>) -> bool {
        let title = another_core::single_line(title, 200);
        let text = another_core::single_line(text, MAX_LINE_CHARS);
        let Some(argv) = self.argv(&title, &text) else {
            tracing::info!(%title, %text, "no desktop notifier on this platform");
            return false;
        };
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..]);
        match crate::wake::run_bounded(&mut cmd, NOTIFY_DEADLINE, cancel) {
            Ok(Bounded::Done(ran)) if ran.status.success() => true,
            other => {
                tracing::info!(%title, %text, result = ?other.map(|_| "failed"), "notification not shown");
                false
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notifier_argv_ends_options_before_the_text() {
        // No notifier argv exists on other platforms (Windows): nothing to check there.
        let Some(argv) = Notifier::default().argv("T", "-e evil") else {
            return;
        };
        let at = argv.iter().position(|a| a == "--").expect("a -- guard");
        assert_eq!(
            &argv[at + 1..],
            if cfg!(target_os = "macos") {
                ["-e evil", "T"]
            } else {
                ["T", "-e evil"]
            }
        );
    }

    #[test]
    fn malformed_or_huge_pid_lists_are_not_gone() {
        assert!(process_gone("pids:bad,99999999").is_err());
        assert!(process_gone("pids:4294967295").is_err());
        assert!(process_gone("pids:0").is_err());
        assert!(process_gone("pids:").is_err());
        assert!(process_gone("ended").is_ok());
    }
}
