//! Process scanning for orphan detection: listening TCP sockets via `lsof` (macOS first,
//! also Linux) with `ss` as a Linux fallback, and per-process details via `ps`.
//! Read-only: nothing here signals or changes a process.

use std::collections::{BTreeSet, HashMap};
use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::Serialize;

/// Upper bound on any single external scan subprocess (`lsof`, `ss`, `ps`, `id`).
const SCAN_CMD_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum PIDs passed to one `ps -p` invocation on Unix.
#[cfg(not(windows))]
const PS_BATCH_SIZE: usize = 200;

#[derive(Debug)]
pub(crate) enum RunError {
    TimedOut(String),
    Failed(String),
}

impl RunError {
    pub(crate) fn into_message(self) -> String {
        match self {
            Self::TimedOut(msg) | Self::Failed(msg) => msg,
        }
    }
}

#[cfg(windows)]
mod windows;

#[cfg(windows)]
pub(crate) use windows::ProcessIdentity as WindowsProcessIdentity;

#[cfg(windows)]
pub(crate) fn windows_observe_process(pid: u32) -> Option<(ProcInfo, WindowsProcessIdentity)> {
    windows::observe_process(pid)
}

#[cfg(windows)]
pub(crate) fn windows_terminate_exact(
    pid: u32,
    identity: &WindowsProcessIdentity,
) -> std::io::Result<()> {
    windows::terminate_exact(pid, identity)
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, schemars::JsonSchema)]
pub struct Listener {
    pub pid: u32,
    pub port: u16,
    /// Short command name as reported by the scanner.
    pub command: String,
    pub user: Option<String>,
    /// Bound address, e.g. `127.0.0.1:5173` or `*:11434`.
    pub address: String,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct ScanResult {
    /// `lsof`, `ss`, or `none`.
    pub scanner: String,
    pub listeners: Vec<Listener>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, schemars::JsonSchema)]
pub struct ProcInfo {
    pub pid: u32,
    pub user: String,
    pub elapsed_seconds: i64,
    pub command: String,
}

/// Process names that are never orphan candidates (system services and shells).
const SYSTEM_PROCESSES: &[&str] = &[
    "launchd",
    "systemd",
    "systemd-resolved",
    "init",
    "sshd",
    "rapportd",
    "ControlCenter",
    "ControlCe",
    "sharingd",
    "mDNSResponder",
    "mDNSResp",
    "cupsd",
    "WindowServer",
    "loginwindow",
    "identityservicesd",
    "remoted",
    "AirPlayXPCHelper",
    "AirPlayXP",
    "UserEventAgent",
    "UserEvent",
    "netbiosd",
    "configd",
    "kdc",
    "dnsmasq",
    "avahi-daemon",
    "containerd",
    "dockerd",
    "tailscaled",
    "another",
];

#[cfg(windows)]
const WINDOWS_SYSTEM_PROCESSES: &[&str] = &[
    "system",
    "registry",
    "smss",
    "csrss",
    "wininit",
    "winlogon",
    "services",
    "lsass",
    "svchost",
    "explorer",
    "dwm",
    "sihost",
    "taskhostw",
    "conhost",
    "powershell",
    "pwsh",
    "cmd",
    "windowsterminal",
];

/// True for processes that must never be listed or reaped as orphans.
pub fn is_system(command: &str) -> bool {
    #[cfg(windows)]
    {
        let base = command.rsplit(['/', '\\']).next().unwrap_or_default();
        let stem = match base.get(base.len().saturating_sub(4)..) {
            Some(suffix) if suffix.eq_ignore_ascii_case(".exe") => &base[..base.len() - 4],
            _ => base,
        };
        SYSTEM_PROCESSES
            .iter()
            .chain(WINDOWS_SYSTEM_PROCESSES)
            .any(|name| name.eq_ignore_ascii_case(stem))
    }
    #[cfg(not(windows))]
    {
        let base = command
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .rsplit('/')
            .next()
            .unwrap_or_default();
        SYSTEM_PROCESSES.contains(&base)
    }
}

fn port_of(address: &str) -> Option<u16> {
    address.rsplit(':').next()?.parse().ok()
}

/// Parse `lsof -nP -iTCP -sTCP:LISTEN -FpcLn` field output.
pub fn parse_lsof(text: &str) -> Vec<Listener> {
    let mut out = BTreeSet::new();
    let (mut pid, mut command, mut user) = (None::<u32>, String::new(), None::<String>);
    for line in text.lines() {
        // The tag is the first character, not the first byte: a line that is not field
        // output may start with a multi-byte character.
        let mut rest = line.chars();
        let tag = rest.next();
        let value = rest.as_str();
        match tag {
            Some('p') => {
                pid = value.parse().ok();
                command.clear();
                user = None;
            }
            Some('c') => command = value.to_string(),
            Some('L') => user = Some(value.to_string()),
            Some('n') => {
                // `n` may carry `local->remote` for connected sockets; listeners have none.
                let local = value.split("->").next().unwrap_or_default();
                if let (Some(pid), Some(port)) = (pid, port_of(local)) {
                    out.insert(Listener {
                        pid,
                        port,
                        command: command.clone(),
                        user: user.clone(),
                        address: local.to_string(),
                    });
                }
            }
            _ => {}
        }
    }
    dedupe(out)
}

/// Parse `ss -ltnpH` output (Linux fallback).
pub fn parse_ss(text: &str) -> Vec<Listener> {
    let mut out = BTreeSet::new();
    for line in text.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        let Some(local) = cols.get(3) else { continue };
        let Some(port) = port_of(local) else { continue };
        let users = cols.get(5).copied().unwrap_or_default();
        // users:(("name",pid=123,fd=4),("name",pid=124,fd=4))
        for entry in users.split("),(") {
            let name = entry.split('"').nth(1).unwrap_or_default().to_string();
            let pid = entry
                .split("pid=")
                .nth(1)
                .and_then(|r| r.split([',', ')']).next())
                .and_then(|p| p.parse().ok());
            if let Some(pid) = pid {
                out.insert(Listener {
                    pid,
                    port,
                    command: name,
                    user: None,
                    address: local.to_string(),
                });
            }
        }
    }
    dedupe(out)
}

/// One entry per (pid, port); IPv4 and IPv6 binds of the same port collapse.
fn dedupe(set: BTreeSet<Listener>) -> Vec<Listener> {
    let mut seen = BTreeSet::new();
    set.into_iter()
        .filter(|l| seen.insert((l.pid, l.port)))
        .collect()
}

fn run(cmd: &str, args: &[&str]) -> Result<String, RunError> {
    run_with_timeout(cmd, args, SCAN_CMD_TIMEOUT)
}

#[cfg(unix)]
fn kill_process_group(pgid: u32) {
    if let Ok(pgid) = i32::try_from(pgid) {
        if pgid > 1 {
            // SAFETY: `pgid` was created by `CommandExt::process_group(0)` for this
            // direct child, so signaling `-pgid` only stops this child and any
            // descendants it spawned that still hold the stdout/stderr pipes open.
            unsafe {
                libc::kill(-pgid, libc::SIGKILL);
            }
        }
    }
}

/// Run an external command with a hard wall-clock deadline covering both process exit
/// and pipe draining. On Unix the child runs in its own process group so a timeout stops
/// descendants holding stdout/stderr open and lets reader threads exit cleanly.
pub(crate) fn run_output_with_timeout(
    cmd: &str,
    args: &[&str],
    env: &[(&str, &str)],
    timeout: Duration,
) -> Result<std::process::Output, RunError> {
    let mut command = Command::new(cmd);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in env {
        command.env(k, v);
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut child = command
        .spawn()
        .map_err(|e| RunError::Failed(format!("{cmd}: {e}")))?;
    #[cfg(unix)]
    let child_pgid = child.id();

    let mut out_pipe = child
        .stdout
        .take()
        .ok_or_else(|| RunError::Failed(format!("{cmd}: missing stdout pipe")))?;
    let mut err_pipe = child
        .stderr
        .take()
        .ok_or_else(|| RunError::Failed(format!("{cmd}: missing stderr pipe")))?;

    let (out_tx, out_rx) = mpsc::channel();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = out_pipe.read_to_end(&mut buf);
        let _ = out_tx.send(buf);
    });
    let (err_tx, err_rx) = mpsc::channel();
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = err_pipe.read_to_end(&mut buf);
        let _ = err_tx.send(buf);
    });

    let deadline = Instant::now() + timeout;
    let timeout_err = || {
        RunError::TimedOut(format!(
            "{cmd}: timed out after {}s",
            timeout.as_secs().max(1)
        ))
    };
    let cleanup_timeout = || {
        // Best-effort bounded drain after killing the child's process group so a normal
        // child/descendant is fully reaped without blocking past the deadline if a
        // descendant escaped to a different process group while keeping a pipe open.
        let _ = out_rx.recv_timeout(Duration::from_millis(50));
        let _ = err_rx.recv_timeout(Duration::from_millis(50));
    };
    let mut sleep = Duration::from_millis(2);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let now = Instant::now();
                if now >= deadline {
                    #[cfg(unix)]
                    kill_process_group(child_pgid);
                    let _ = child.kill();
                    let _ = child.wait();
                    cleanup_timeout();
                    return Err(timeout_err());
                }
                std::thread::sleep(sleep.min(deadline.saturating_duration_since(now)));
                sleep = (sleep * 2).min(Duration::from_millis(25));
            }
            Err(e) => {
                #[cfg(unix)]
                kill_process_group(child_pgid);
                let _ = child.kill();
                let _ = child.wait();
                return Err(RunError::Failed(format!("{cmd}: {e}")));
            }
        }
    };

    let stdout = match out_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(buf) => buf,
        Err(_) => {
            #[cfg(unix)]
            kill_process_group(child_pgid);
            cleanup_timeout();
            return Err(timeout_err());
        }
    };
    let stderr = match err_rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        Ok(buf) => buf,
        Err(_) => {
            #[cfg(unix)]
            kill_process_group(child_pgid);
            cleanup_timeout();
            return Err(timeout_err());
        }
    };
    let _ = out_handle.join();
    let _ = err_handle.join();

    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

fn run_with_timeout(cmd: &str, args: &[&str], timeout: Duration) -> Result<String, RunError> {
    let out = run_output_with_timeout(cmd, args, &[("LC_ALL", "C")], timeout)?;

    // `lsof` and `ps` exit 1 with empty stderr when nothing matches. Any other non-zero
    // exit status (or signal termination) with empty stdout is a failure.
    if !out.status.success() && out.stdout.is_empty() {
        let stderr_msg = String::from_utf8_lossy(&out.stderr);
        let trimmed = stderr_msg.trim();
        if !trimmed.is_empty() {
            return Err(RunError::Failed(format!("{cmd}: {trimmed}")));
        }
        if out.status.code() != Some(1) {
            return Err(RunError::Failed(format!(
                "{cmd}: exited with {}",
                out.status
            )));
        }
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Scan listening TCP sockets with the best available tool.
pub fn scan_listeners() -> ScanResult {
    match run("lsof", &["-nP", "-iTCP", "-sTCP:LISTEN", "-FpcLn"]) {
        Ok(text) => ScanResult {
            scanner: "lsof".into(),
            listeners: parse_lsof(&text),
            error: None,
        },
        Err(lsof_err) => match run("ss", &["-ltnpH"]) {
            Ok(text) => ScanResult {
                scanner: "ss".into(),
                listeners: parse_ss(&text),
                error: None,
            },
            Err(ss_err) => ScanResult {
                scanner: "none".into(),
                listeners: Vec::new(),
                error: Some(format!(
                    "no scanner available ({}; {})",
                    lsof_err.into_message(),
                    ss_err.into_message()
                )),
            },
        },
    }
}

/// Parse `ps` elapsed time: `[[dd-]hh:]mm:ss`.
pub fn parse_etime(raw: &str) -> Option<i64> {
    let raw = raw.trim();
    let (days, rest) = match raw.split_once('-') {
        Some((d, r)) => (d.parse::<i64>().ok()?, r),
        None => (0, raw),
    };
    let parts: Vec<i64> = rest
        .split(':')
        .map(|p| p.parse().ok())
        .collect::<Option<_>>()?;
    let (h, m, s) = match parts.as_slice() {
        [m, s] => (0, *m, *s),
        [h, m, s] => (*h, *m, *s),
        _ => return None,
    };
    Some(days * 86_400 + h * 3600 + m * 60 + s)
}

/// Parse `ps -o pid=,user=,etime=,command= -p ...` output into per-PID entries.
pub fn parse_ps_batch(text: &str) -> HashMap<u32, ProcInfo> {
    let mut out = HashMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let mut it = trimmed.split_whitespace();
        let Some(pid) = it.next().and_then(|raw| raw.parse::<u32>().ok()) else {
            continue;
        };
        let Some(user) = it.next().map(str::to_string) else {
            continue;
        };
        let Some(elapsed_seconds) = it.next().and_then(parse_etime) else {
            continue;
        };
        let command = it.collect::<Vec<_>>().join(" ");
        if command.is_empty() {
            continue;
        }
        out.insert(
            pid,
            ProcInfo {
                pid,
                user,
                elapsed_seconds,
                command,
            },
        );
    }
    out
}

/// Batch owner, age and command lookup for multiple PIDs.
///
/// On Unix this runs `ps -o pid=,user=,etime=,command= -p p1,p2,...` in chunks of up to
/// 200 valid PIDs instead of spawning one `ps` process per PID, falling back to per-PID
/// lookups if a chunk command errors.
#[cfg(not(windows))]
pub fn process_info_batch(pids: &[u32]) -> HashMap<u32, ProcInfo> {
    let unique: Vec<u32> = pids
        .iter()
        .copied()
        .filter(|&pid| pid > 0 && pid <= i32::MAX as u32)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let mut out = HashMap::new();
    for chunk in unique.chunks(PS_BATCH_SIZE) {
        let arg = chunk
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        match run("ps", &["-o", "pid=,user=,etime=,command=", "-p", &arg]) {
            Ok(text) => out.extend(parse_ps_batch(&text)),
            Err(RunError::TimedOut(_)) => break,
            Err(RunError::Failed(_)) if chunk.len() > 1 => {
                for &pid in chunk {
                    if let Some(info) = process_info(pid) {
                        out.insert(pid, info);
                    }
                }
            }
            Err(RunError::Failed(_)) => {}
        }
    }
    out
}

#[cfg(windows)]
pub fn process_info_batch(pids: &[u32]) -> HashMap<u32, ProcInfo> {
    let unique: BTreeSet<u32> = pids.iter().copied().filter(|&pid| pid > 0).collect();
    let mut out = HashMap::new();
    for pid in unique {
        if let Some(info) = windows::process_info(pid) {
            out.insert(pid, info);
        }
    }
    out
}

/// Owner, age and command of a running process. On Windows, command is the executable path.
#[cfg(not(windows))]
pub fn process_info(pid: u32) -> Option<ProcInfo> {
    let out = run(
        "ps",
        &["-o", "user=,etime=,command=", "-p", &pid.to_string()],
    )
    .ok()?;
    let line = out.lines().find(|l| !l.trim().is_empty())?;
    let mut it = line.split_whitespace();
    let user = it.next()?.to_string();
    let elapsed_seconds = parse_etime(it.next()?)?;
    let command = it.collect::<Vec<_>>().join(" ");
    if command.is_empty() {
        return None;
    }
    Some(ProcInfo {
        pid,
        user,
        elapsed_seconds,
        command,
    })
}

#[cfg(windows)]
pub fn process_info(pid: u32) -> Option<ProcInfo> {
    windows::process_info(pid)
}

/// Whether a process is running (exited-but-unreaped zombies count as gone).
///
/// Fails closed (`true`) if `ps` fails or times out so callers never mistake an
/// unconfirmed probe for a confirmed process exit.
#[cfg(not(windows))]
pub fn alive(pid: u32) -> bool {
    match run("ps", &["-o", "stat=", "-p", &pid.to_string()]) {
        Ok(out) => {
            let stat = out.trim();
            !stat.is_empty() && !stat.starts_with('Z')
        }
        Err(_) => true,
    }
}

#[cfg(windows)]
pub fn alive(pid: u32) -> bool {
    windows::alive_or_unknown(pid)
}

/// The user running another.
#[cfg(not(windows))]
pub fn current_user() -> Option<String> {
    run("id", &["-un"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

#[cfg(windows)]
pub fn current_user() -> Option<String> {
    windows::current_user()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn protected_windows_images_ignore_case_and_exe_extension() {
        assert!(is_system(r"C:\Program Files\Another\AnOtHeR.ExE"));
        assert!(is_system(r"C:\Windows\System32\SvChOsT.eXe"));
        assert!(!is_system(r"C:\Users\me\my-worker.exe"));
    }

    #[test]
    fn parses_lsof_fields() {
        let text = "p412\ncollama\nLdev\nn127.0.0.1:11434\np977\ncnode\nLdev\nn*:5173\nn[::1]:5173\np88\ncrapportd\nLdev\nn*:49152\n";
        let ls = parse_lsof(text);
        assert_eq!(ls.len(), 3);
        let ollama = ls.iter().find(|l| l.pid == 412).unwrap();
        assert_eq!((ollama.port, ollama.command.as_str()), (11434, "ollama"));
        assert_eq!(ollama.user.as_deref(), Some("dev"));
        assert_eq!(
            ls.iter().filter(|l| l.pid == 977).count(),
            1,
            "v4/v6 collapse"
        );
    }

    /// A line that starts with a multi-byte character has no ASCII tag to split off.
    #[test]
    fn lsof_lines_that_are_not_fields_are_skipped() {
        let text = "\u{e9}x\n\n\u{1f600}\np\nn\np412\n\u{e9}\ncollama\nn127.0.0.1:11434\n";
        let ls = parse_lsof(text);
        assert_eq!(ls.len(), 1, "{ls:?}");
        assert_eq!((ls[0].pid, ls[0].port), (412, 11434));
    }

    #[test]
    fn parses_ss_output() {
        let text = "LISTEN 0 4096 127.0.0.1:5432 0.0.0.0:* users:((\"postgres\",pid=123,fd=5))\n\
                    LISTEN 0 511 *:3000 *:* users:((\"node\",pid=200,fd=20),(\"node\",pid=201,fd=20))\n\
                    LISTEN 0 128 0.0.0.0:22 0.0.0.0:*\n";
        let ls = parse_ss(text);
        assert_eq!(ls.len(), 3);
        assert!(ls
            .iter()
            .any(|l| l.pid == 123 && l.port == 5432 && l.command == "postgres"));
        assert!(ls.iter().any(|l| l.pid == 201 && l.port == 3000));
    }

    #[test]
    fn parses_etime() {
        assert_eq!(parse_etime("00:07"), Some(7));
        assert_eq!(parse_etime("12:34"), Some(754));
        assert_eq!(parse_etime("01:00:00"), Some(3600));
        assert_eq!(
            parse_etime("2-03:04:05"),
            Some(2 * 86_400 + 3 * 3600 + 4 * 60 + 5)
        );
        assert_eq!(parse_etime("garbage"), None);
    }

    #[test]
    fn system_allowlist() {
        assert!(is_system("launchd"));
        assert!(!is_system("ollama"));
        assert!(!is_system("llama-server"));
    }

    #[cfg(not(windows))]
    #[test]
    fn unix_system_allowlist_recognizes_command_arguments() {
        assert!(is_system("/usr/sbin/sshd -D"));
        assert!(!is_system("/usr/local/bin/sshd-helper -D"));
    }

    #[test]
    fn parses_ps_batch_output() {
        let text = "  412 dev    01:02:03 /usr/local/bin/ollama serve\n\
                     977 alice     05:10 node server.js --port 5173\n\
                     555 empty     00:10\n\
                     bad line\n\
                     888 bob 2-03:04:05 python3 -m http.server\n";
        let map = parse_ps_batch(text);
        assert_eq!(map.len(), 3);
        assert_eq!(map[&412].user, "dev");
        assert_eq!(map[&412].elapsed_seconds, 3723);
        assert_eq!(map[&412].command, "/usr/local/bin/ollama serve");
        assert_eq!(map[&977].elapsed_seconds, 310);
        assert_eq!(map[&977].command, "node server.js --port 5173");
        assert_eq!(
            map[&888].elapsed_seconds,
            2 * 86_400 + 3 * 3600 + 4 * 60 + 5
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn process_info_batch_finds_current_process_and_skips_bogus_pids() {
        let me = std::process::id();
        let map = process_info_batch(&[0, me, 4_000_000_001, me]);
        assert!(
            map.contains_key(&me),
            "expected current pid {me} in {map:?}"
        );
        assert!(!map.contains_key(&0));
        assert!(!map.contains_key(&4_000_000_001));
    }

    #[cfg(not(windows))]
    #[test]
    fn run_with_timeout_kills_hung_command() {
        let err = run_with_timeout("sleep", &["10"], Duration::from_millis(120)).unwrap_err();
        assert!(
            matches!(err, RunError::TimedOut(_)),
            "unexpected error: {err:?}"
        );
        assert!(
            err.into_message().contains("timed out"),
            "expected timeout message"
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn run_with_timeout_bounds_descendant_holding_pipes_open() {
        let started = Instant::now();
        let err = run_with_timeout(
            "sh",
            &["-c", "sleep 2 & exit 0"],
            Duration::from_millis(150),
        )
        .unwrap_err();
        assert!(
            matches!(err, RunError::TimedOut(_)),
            "unexpected error: {err:?}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "pipe drain must not outlive timeout: {:?}",
            started.elapsed()
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn run_with_timeout_treats_non_no_match_exit_without_stderr_as_failure() {
        let err = run_with_timeout("sh", &["-c", "exit 2"], Duration::from_secs(2)).unwrap_err();
        assert!(
            matches!(err, RunError::Failed(_)),
            "exit 2 without stderr must fail closed: {err:?}"
        );
        // Exit 1 without stderr remains an empty no-match success (lsof/ps convention).
        let ok = run_with_timeout("sh", &["-c", "exit 1"], Duration::from_secs(2)).unwrap();
        assert!(ok.is_empty());
    }

    #[cfg(windows)]
    #[test]
    fn windows_system_allowlist_recognizes_native_image_paths() {
        assert!(is_system(r"C:\Windows\System32\SvChOsT.ExE"));
        assert!(is_system(r"C:\Program Files\PowerShell\7\PwSh.ExE"));
        assert!(is_system("C:/Windows/System32/CSRSS.EXE"));
        assert!(!is_system(r"C:\Program Files\PowerShell\7\pwsh-helper.exe"));
        assert!(!is_system(r"C:\Program Files\Ollama\ollama.exe"));
    }
}
