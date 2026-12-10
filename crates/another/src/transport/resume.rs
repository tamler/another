//! The `resume` transport: wake an idle session by resuming its conversation headless
//! through the harness's own CLI, never through the terminal.
//!
//! A hook outside any pane records a `resume` row: the session id, the harness (`hook_client`),
//! the directory, and as the row's target the liveness evidence of its interactive process:
//! `pids:<a>,<b>,...` (the hook's ancestors, nearest first) while the session runs, `ended`
//! once its session-end hook ran. A session is resumed only when that evidence says the
//! interactive process is gone: `ended`, or every recorded ancestor dead. Anything else
//! (a live process, or no evidence) means a TUI may still hold the conversation, and the
//! owner gets one notification instead ([`Notifier`]).
//!
//! Flags, from each tool's `--help` (argv only, no shell, the message as one argument):
//! - Claude Code: `claude --resume <session> -p <line>`
//! - Codex: `codex exec resume <session> <line>`
//! - Grok CLI: `grok --resume <session> -p <line>`
//! - agy: `agy --conversation <session> -p <line>`
//!
//! Each runs in the session's recorded directory (Claude and Codex look sessions up per
//! project). Cursor has no resume flag, so it is notified only.

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::{Duration, Instant};

use super::{bare, ListResult, Observation, State, Transport, WakeOutcome, WakeResult};
use crate::wake::Bounded;

/// Longest wake line, in characters.
const MAX_LINE_CHARS: usize = 1000;
/// How long one notifier command may run.
const NOTIFY_DEADLINE: Duration = Duration::from_secs(5);

const SESSION_ENV: [&str; 4] = [
    "CLAUDE_CODE_SESSION_ID",
    "CODEX_THREAD_ID",
    "GROK_SESSION_ID",
    "GROK_HOOK_EVENT",
];

/// The transport name of a session that is outside every pane.
pub const NAME: &str = "resume";
/// The row target once the session-end hook ran.
pub const ENDED: &str = "ended";

/// The harness argv that resumes `session` with `line`, or `None` when the harness has no
/// headless resume. `line` and `session` never start with `-`, checked by the caller.
pub fn resume_argv(client: &str, session: &str, line: &str) -> Option<Vec<String>> {
    let v = |parts: &[&str]| parts.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let mut argv = match client {
        "claude" => v(&["claude", "--resume", session, "-p"]),
        "codex" => v(&["codex", "exec", "resume", session]),
        "grok" => v(&["grok", "--resume", session, "-p"]),
        "agy" => v(&["agy", "--conversation", session, "-p"]),
        _ => return None,
    };
    argv.push(line.to_string());
    Some(argv)
}

/// Whether a harness has a headless resume.
pub fn can_resume(client: &str) -> bool {
    resume_argv(client, "x", "x").is_some()
}

/// Set in the environment of every headless resume: the daemon's process id. The hooks of
/// the resumed session stop their ancestor chain before it, so the daemon that started the
/// turn never counts as the session's terminal.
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

/// The resume transport of one session row.
pub struct ResumeTransport {
    pub client: String,
    pub session_id: String,
    pub cwd: PathBuf,
    /// Run this instead of the harness's name (tests).
    pub program: Option<PathBuf>,
    /// The store's home, handed to the child as `ANOTHER_HOME`.
    pub home: Option<PathBuf>,
    /// How long to watch the started process for an early failure.
    pub window: Duration,
    /// The process id of the run left going by the last `wake` (0: none).
    child: AtomicU32,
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
            child: AtomicU32::new(0),
        }
    }

    /// Run the child against this home (the store that started it).
    pub fn with_home(mut self, home: Option<&std::path::Path>) -> ResumeTransport {
        self.home = home.map(|h| h.to_path_buf());
        self
    }

    /// The wake line as one short line without control characters.
    fn clean(line: &str) -> String {
        another_core::single_line(line, MAX_LINE_CHARS)
    }

    fn unsafe_input(&self, line: &str) -> Option<String> {
        if self.session_id.is_empty() || self.session_id.starts_with('-') {
            Some("the session id is empty or reads as an option".into())
        } else if line.trim().is_empty() || line.starts_with('-') {
            Some("the wake line is empty or reads as an option".into())
        } else if !self.cwd.is_absolute() || !self.cwd.is_dir() {
            Some(format!(
                "the session directory {} is gone",
                self.cwd.display()
            ))
        } else {
            None
        }
    }
}

impl Transport for ResumeTransport {
    fn name(&self) -> &str {
        NAME
    }

    fn wake(&self, target: &str, line: &str, cancel: Option<&AtomicBool>) -> WakeResult {
        let line = &Self::clean(line);
        if let Err(why) = process_gone(target) {
            return WakeResult::new(WakeOutcome::RefusedBlocked, format!("not resumed: {why}"));
        }
        if let Some(why) = self.unsafe_input(line) {
            return WakeResult::new(WakeOutcome::Undelivered, why);
        }
        let Some(mut argv) = resume_argv(&self.client, &self.session_id, line) else {
            return WakeResult::new(
                WakeOutcome::Undelivered,
                format!("{} has no headless resume", self.client),
            );
        };
        if let Some(program) = &self.program {
            argv[0] = program.display().to_string();
        }
        let mut cmd = Command::new(&argv[0]);
        // The child is its own session: nothing of the daemon's pane, multiplexer or
        // another session's identity is inherited (ANOTHER_HOME is the store's).
        for (k, _) in std::env::vars_os() {
            let k = k.to_string_lossy().into_owned();
            let ours = k.starts_with("ANOTHER_");
            if ours
                || k.starts_with("HERDR_")
                || k.starts_with("TMUX")
                || k.starts_with("CMUX_")
                || SESSION_ENV.contains(&k.as_str())
            {
                cmd.env_remove(&k);
            }
        }
        if let Some(home) = &self.home {
            cmd.env("ANOTHER_HOME", home);
        }
        let spawned = cmd
            .args(&argv[1..])
            .current_dir(&self.cwd)
            .env(PARENT_ENV, std::process::id().to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn();
        let mut child = match spawned {
            Ok(child) => child,
            Err(e) => {
                return WakeResult::new(
                    WakeOutcome::Undelivered,
                    format!("could not start {}: {e}", argv[0]),
                )
            }
        };
        let began = Instant::now();
        loop {
            match child.try_wait() {
                Ok(Some(status)) if status.success() => {
                    return WakeResult::new(
                        WakeOutcome::Unconfirmed,
                        format!("{} resumed the session and finished at once", self.client),
                    )
                }
                Ok(Some(status)) => {
                    return WakeResult::new(
                        WakeOutcome::Undelivered,
                        format!("{} exited with {status}", self.client),
                    )
                }
                Ok(None) => {}
                Err(e) => return WakeResult::new(WakeOutcome::Unknown, e.to_string()),
            }
            if cancel.is_some_and(|c| c.load(Ordering::SeqCst)) {
                // Not watched for the whole window: the start is not confirmed, but the
                // run is left going, so it is recorded as the session's process.
                self.child.store(child.id(), Ordering::SeqCst);
                std::thread::spawn(move || {
                    let _ = child.wait();
                });
                return WakeResult::new(
                    WakeOutcome::Unconfirmed,
                    format!(
                        "{} was started, then the daemon stopped watching",
                        self.client
                    ),
                );
            }
            if began.elapsed() >= self.window {
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        // Still running: the turn is under way. Reap it on the side.
        self.child.store(child.id(), Ordering::SeqCst);
        std::thread::spawn(move || {
            let _ = child.wait();
        });
        WakeResult::new(
            WakeOutcome::Started,
            format!("{} is running the resumed session", self.client),
        )
    }

    fn started_pid(&self) -> Option<u32> {
        Some(self.child.load(Ordering::SeqCst)).filter(|p| *p != 0)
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

    fn wake_argv(&self, _target: &str, line: &str) -> Vec<Vec<String>> {
        resume_argv(&self.client, &self.session_id, &Self::clean(line))
            .map(|mut argv| {
                if let Some(program) = &self.program {
                    argv[0] = program.display().to_string();
                }
                argv
            })
            .into_iter()
            .collect()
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
