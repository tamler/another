//! The macOS probe: libproc and `KERN_PROCARGS2` for processes, `getloadavg`, sysctl and
//! the Mach host statistics for the host. It only reads.

use std::ffi::{c_int, c_void, CStr};
use std::mem::{size_of, zeroed};
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::OnceLock;

use super::command::{command_hash, exe_name, verb};
use super::{HostSample, ProcSample};

pub fn host() -> Option<HostSample> {
    let mut loads = [0f64; 3];
    // SAFETY: the buffer holds the three values asked for.
    if unsafe { libc::getloadavg(loads.as_mut_ptr(), 3) } < 1
        || !loads[0].is_finite()
        || loads[0] < 0.0
    {
        return None;
    }
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    let total: u64 = sysctl_by_name(c"hw.memsize")?;
    // SAFETY: sysconf has no preconditions.
    let page = u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
        .ok()
        .filter(|p| *p > 0)?;
    // SAFETY: an all-zero vm_statistics64 is valid; the count is its size in integers.
    let mut vm: libc::vm_statistics64 = unsafe { zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: vm and count describe one writable vm_statistics64.
    let kr = unsafe {
        libc::host_statistics64(
            host_port(),
            libc::HOST_VM_INFO64,
            (&raw mut vm).cast(),
            &mut count,
        )
    };
    if kr != libc::KERN_SUCCESS || total == 0 {
        return None;
    }
    // Memory in use as Activity Monitor counts it: app memory (anonymous pages that are
    // not purgeable), wired memory and the compressor's pages.
    let internal = u64::from(vm.internal_page_count);
    let purgeable = u64::from(vm.purgeable_count);
    let used_pages = internal.saturating_sub(purgeable)
        + u64::from(vm.wire_count)
        + u64::from(vm.compressor_page_count);
    let memory_percent = (used_pages.saturating_mul(page) as f64 / total as f64 * 100.0).min(100.0);
    let swap: Option<libc::xsw_usage> = sysctl_by_name(c"vm.swapusage");
    Some(HostSample {
        load1: loads[0],
        cores: u32::try_from(cores).unwrap_or(u32::MAX),
        memory_percent,
        swap_percent: swap
            .filter(|s| s.xsu_total > 0)
            .map(|s| (s.xsu_used as f64 / s.xsu_total as f64 * 100.0).clamp(0.0, 100.0)),
    })
}

pub fn processes() -> Vec<ProcSample> {
    // SAFETY: geteuid has no preconditions.
    let me = unsafe { libc::geteuid() };
    // SAFETY: a null buffer asks for the number of processes.
    let Ok(n) = usize::try_from(unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) }) else {
        return Vec::new();
    };
    // Room for processes started between the two calls.
    let mut pids: Vec<libc::pid_t> = vec![0; n + 64];
    let bytes = c_int::try_from(pids.len() * size_of::<libc::pid_t>()).unwrap_or(c_int::MAX);
    // SAFETY: the buffer holds `bytes` bytes of pids.
    let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    let Ok(got) = usize::try_from(got) else {
        return Vec::new();
    };
    pids.truncate(got);
    pids.into_iter()
        .filter(|pid| *pid > 0)
        .filter_map(|pid| one(pid, me))
        .collect()
}

fn one(pid: libc::pid_t, me: libc::uid_t) -> Option<ProcSample> {
    // SAFETY: an all-zero proc_taskallinfo is valid.
    let mut info: libc::proc_taskallinfo = unsafe { zeroed() };
    let size = c_int::try_from(size_of::<libc::proc_taskallinfo>()).ok()?;
    // SAFETY: the buffer is one proc_taskallinfo of `size` bytes.
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDTASKALLINFO,
            0,
            (&raw mut info).cast::<c_void>(),
            size,
        )
    };
    // Only the user's own processes: the same user Another runs as.
    if got != size || info.pbsd.pbi_uid != me {
        return None;
    }
    let block = procargs(pid).unwrap_or_default();
    let (first, verb, command_hash) = command_fields(&parse_procargs(&block));
    let exe = match first {
        Some(a) => exe_name(&a),
        None => {
            let comm = &info.pbsd.pbi_comm;
            // SAFETY: pbi_comm is a contiguous array of c_char, viewed as bytes.
            let bytes =
                unsafe { std::slice::from_raw_parts(comm.as_ptr().cast::<u8>(), comm.len()) };
            let name = CStr::from_bytes_until_nul(bytes).map_or(bytes, CStr::to_bytes);
            String::from_utf8_lossy(name).into_owned()
        }
    };
    let task = info.ptinfo;
    let ticks = task.pti_total_user.saturating_add(task.pti_total_system);
    Some(ProcSample {
        pid: u32::try_from(pid).ok()?,
        ppid: info.pbsd.pbi_ppid,
        started: info
            .pbsd
            .pbi_start_tvsec
            .saturating_mul(1_000_000)
            .saturating_add(info.pbsd.pbi_start_tvusec),
        exe,
        verb,
        command_hash,
        cwd: cwd(pid),
        rss_bytes: task.pti_resident_size,
        cpu_seconds: ticks as f64 * tick_nanos() / 1e9,
    })
}

/// The working directory of `pid`, when the kernel reports one.
fn cwd(pid: libc::pid_t) -> Option<PathBuf> {
    // SAFETY: an all-zero proc_vnodepathinfo is valid.
    let mut info: libc::proc_vnodepathinfo = unsafe { zeroed() };
    let size = c_int::try_from(size_of::<libc::proc_vnodepathinfo>()).ok()?;
    // SAFETY: the buffer is one proc_vnodepathinfo of `size` bytes.
    let got = unsafe {
        libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&raw mut info).cast::<c_void>(),
            size,
        )
    };
    if got != size {
        return None;
    }
    let raw = &info.pvi_cdir.vip_path;
    // SAFETY: the path is a contiguous array of c_char, viewed as bytes.
    let bytes = unsafe {
        std::slice::from_raw_parts(raw.as_ptr().cast::<u8>(), std::mem::size_of_val(raw))
    };
    let path = CStr::from_bytes_until_nul(bytes).ok()?.to_bytes();
    (!path.is_empty()).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(path)))
}

/// The raw `KERN_PROCARGS2` block of `pid`: the argument count, the executable path,
/// then the arguments and the environment.
fn procargs(pid: libc::pid_t) -> Option<Vec<u8>> {
    let max = argmax()?;
    let mut buf = vec![0u8; max];
    let mut len = buf.len();
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    // SAFETY: buf and len describe `max` writable bytes.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            3,
            buf.as_mut_ptr().cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    if rc != 0 {
        return None;
    }
    buf.truncate(len);
    Some(buf)
}

/// The kernel's largest argument block, asked for until one call succeeds. A failed call
/// is not cached, so one failure does not hide every later command line.
fn argmax() -> Option<usize> {
    static ARGMAX: OnceLock<usize> = OnceLock::new();
    if let Some(max) = ARGMAX.get() {
        return Some(*max);
    }
    let mut mib = [libc::CTL_KERN, libc::KERN_ARGMAX];
    let mut value: c_int = 0;
    let mut len = size_of::<c_int>();
    // SAFETY: value and len describe one writable c_int.
    let rc = unsafe {
        libc::sysctl(
            mib.as_mut_ptr(),
            2,
            (&raw mut value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    let max = usize::try_from(value).ok().filter(|m| rc == 0 && *m > 0)?;
    Some(*ARGMAX.get_or_init(|| max))
}

/// The first argument, the verb and the command hash from the arguments of a
/// `KERN_PROCARGS2` block. No arguments (the block could not be read) means the command
/// line is unknown: no first argument, no verb and an empty hash, so the process is never
/// counted as a duplicate.
fn command_fields(args: &[&[u8]]) -> (Option<String>, Option<String>, String) {
    let first = args
        .first()
        .map(|a| String::from_utf8_lossy(a).into_owned());
    let second = args.get(1).map(|a| String::from_utf8_lossy(a).into_owned());
    // The same shape as Linux `/proc/<pid>/cmdline`: each argument ends in a NUL.
    let mut cmdline = Vec::new();
    for a in args {
        cmdline.extend_from_slice(a);
        cmdline.push(0);
    }
    (first, verb(second.as_deref()), command_hash(&cmdline))
}

/// The arguments in a `KERN_PROCARGS2` block. The environment after them is never read.
fn parse_procargs(buf: &[u8]) -> Vec<&[u8]> {
    let Some((count, rest)) = buf.split_first_chunk::<4>() else {
        return Vec::new();
    };
    let argc = usize::try_from(i32::from_ne_bytes(*count)).unwrap_or(0);
    // Skip the executable path and the NUL padding after it.
    let Some(end) = rest.iter().position(|b| *b == 0) else {
        return Vec::new();
    };
    let Some(start) = rest[end..].iter().position(|b| *b != 0) else {
        return Vec::new();
    };
    rest[end + start..].split(|b| *b == 0).take(argc).collect()
}

/// The Mach host port, asked for once. libc marks its Mach calls deprecated in favour of
/// another crate; these two are stable system calls and are used as they are.
#[allow(deprecated)]
fn host_port() -> libc::mach_port_t {
    static PORT: OnceLock<libc::mach_port_t> = OnceLock::new();
    // SAFETY: mach_host_self has no preconditions.
    *PORT.get_or_init(|| unsafe { libc::mach_host_self() })
}

/// Nanoseconds per Mach time unit. Task CPU times are in Mach time units, which are
/// nanoseconds on Intel Macs and not on Apple silicon.
#[allow(deprecated)]
fn tick_nanos() -> f64 {
    static NANOS: OnceLock<f64> = OnceLock::new();
    *NANOS.get_or_init(|| {
        let mut tb = libc::mach_timebase_info { numer: 0, denom: 0 };
        // SAFETY: tb is one writable mach_timebase_info.
        if unsafe { libc::mach_timebase_info(&mut tb) } == 0 && tb.denom != 0 {
            f64::from(tb.numer) / f64::from(tb.denom)
        } else {
            1.0
        }
    })
}

/// One fixed-size value read with `sysctlbyname`.
fn sysctl_by_name<T: Copy>(name: &CStr) -> Option<T> {
    // SAFETY: only plain C value types are read this way; all-zero is valid for them.
    let mut value: T = unsafe { zeroed() };
    let mut len = size_of::<T>();
    // SAFETY: value and len describe one writable T.
    let rc = unsafe {
        libc::sysctlbyname(
            name.as_ptr(),
            (&raw mut value).cast(),
            &mut len,
            std::ptr::null_mut(),
            0,
        )
    };
    (rc == 0 && len == size_of::<T>()).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::{command_fields, parse_procargs};

    #[test]
    fn procargs_skip_the_path_and_padding_and_stop_before_the_environment() {
        let mut buf = 2i32.to_ne_bytes().to_vec();
        buf.extend_from_slice(b"/usr/bin/cargo\0\0\0\0cargo\0test\0HOME=/Users/me\0");
        assert_eq!(parse_procargs(&buf), vec![&b"cargo"[..], &b"test"[..]]);
        assert!(parse_procargs(b"\x01\0").is_empty());
        assert!(parse_procargs(&[]).is_empty());
    }

    #[test]
    fn an_unread_argument_block_leaves_the_command_unknown() {
        // procargs failed: the block is empty, so there are no arguments.
        let (first, verb, hash) = command_fields(&parse_procargs(&[]));
        assert_eq!((first, verb, hash), (None, None, String::new()));
    }

    #[test]
    fn a_read_argument_block_is_hashed() {
        let mut block = 2i32.to_ne_bytes().to_vec();
        block.extend_from_slice(b"/usr/bin/make\0\0\0make\0all\0HOME=/x\0");
        let args = parse_procargs(&block);
        let (first, verb, hash) = command_fields(&args);
        assert_eq!(first.as_deref(), Some("make"));
        assert_eq!(verb.as_deref(), Some("all"));
        assert_eq!(hash.len(), 64);
    }
}
