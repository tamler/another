use std::collections::HashMap;

use another_core::detectors::{HostProbe, ProcSample, SystemProbe};
use another_core::PresenceClaim;

fn hostname() -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        std::fs::read_to_string("/proc/sys/kernel/hostname")
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        let mut buf = [0u8; 256];
        // SAFETY: the buffer is valid for writes and its length fits in the platform type.
        let rc = unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc != 0 {
            return None;
        }
        let len = buf.iter().position(|b| *b == 0).unwrap_or(buf.len());
        std::str::from_utf8(&buf[..len])
            .ok()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    }
    #[cfg(windows)]
    {
        std::env::var("COMPUTERNAME")
            .ok()
            .map(|text| text.trim().to_owned())
            .filter(|text| !text.is_empty())
    }
    #[cfg(not(any(unix, windows)))]
    {
        None
    }
}

fn samples() -> HashMap<u32, ProcSample> {
    SystemProbe
        .processes()
        .into_iter()
        .map(|sample| (sample.pid, sample))
        .collect()
}

fn helper_process(exe: &str) -> bool {
    matches!(
        exe,
        "another"
            | "sh"
            | "bash"
            | "dash"
            | "zsh"
            | "fish"
            | "env"
            | "python"
            | "python3"
            | "node"
            | "cmd.exe"
            | "powershell.exe"
            | "pwsh.exe"
    )
}

fn choose_parent_session(map: &HashMap<u32, ProcSample>, pid: u32) -> Option<ProcSample> {
    let mut next = map.get(&pid)?.ppid;
    let mut hops = 0;
    let mut fallback = None;
    while hops < 16 {
        let sample = map.get(&next)?.clone();
        fallback.get_or_insert_with(|| sample.clone());
        if !helper_process(sample.exe.as_str()) {
            return Some(sample);
        }
        if sample.ppid == 0 || sample.ppid == sample.pid {
            break;
        }
        next = sample.ppid;
        hops += 1;
    }
    fallback
}

fn claim_from(sample: Option<ProcSample>) -> PresenceClaim {
    PresenceClaim {
        hostname: hostname(),
        pid: sample.as_ref().map(|sample| sample.pid),
        started: sample.map(|sample| sample.started),
    }
}

/// The current process is the actor's session process: stdio adapter and joined stdio MCP.
pub(crate) fn current_process_claim() -> PresenceClaim {
    let map = samples();
    claim_from(map.get(&std::process::id()).cloned())
}

/// This call runs in a short-lived helper. Report the first non-helper ancestor when one is
/// visible. Otherwise leave the process unknown rather than report the helper itself.
pub(crate) fn helper_session_claim() -> PresenceClaim {
    let map = samples();
    let current = std::process::id();
    claim_from(choose_parent_session(&map, current))
}
