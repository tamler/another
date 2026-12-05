//! The Windows probe: a Tool Help snapshot and the process APIs for processes, memory
//! status, system times and performance counters for the host. It only reads: processes
//! are opened for query and memory read access, never to terminate or change them.

use std::mem::{size_of, zeroed};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{CloseHandle, FILETIME, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::{
    GetLengthSid, GetTokenInformation, TokenUser, TOKEN_QUERY, TOKEN_USER,
};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows_sys::Win32::System::Performance::{
    PdhAddEnglishCounterW, PdhCloseQuery, PdhCollectQueryData, PdhGetFormattedCounterValue,
    PdhOpenQueryW, PDH_FMT_COUNTERVALUE, PDH_FMT_DOUBLE, PDH_HCOUNTER, PDH_HQUERY,
};
use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows_sys::Win32::System::Threading::{
    GetActiveProcessorCount, GetCurrentProcess, GetProcessTimes, GetSystemTimes, OpenProcess,
    OpenProcessToken, ALL_PROCESSOR_GROUPS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_READ,
};

use super::command::{command_hash, exe_name, verb};
use super::{HostSample, ProcSample};

/// A handle closed when dropped.
struct Owned(HANDLE);

impl Drop for Owned {
    fn drop(&mut self) {
        // SAFETY: the handle was opened by this module and is closed once.
        unsafe { CloseHandle(self.0) };
    }
}

fn open(handle: HANDLE) -> Option<Owned> {
    (!handle.is_null() && handle != INVALID_HANDLE_VALUE).then_some(Owned(handle))
}

fn ticks(t: FILETIME) -> u64 {
    (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
}

// ---------------------------------------------------------------------------------------
// Host
// ---------------------------------------------------------------------------------------

/// System CPU times at the last host sample, and the load figure built from them.
struct CpuState {
    at: Instant,
    idle: u64,
    total: u64,
    load: f64,
}

static CPU: Mutex<Option<CpuState>> = Mutex::new(None);

fn system_times() -> Option<(u64, u64)> {
    let (mut idle, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: three writable FILETIMEs.
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    // Kernel time includes idle time.
    Some((ticks(idle), ticks(kernel).saturating_add(ticks(user))))
}

pub fn host() -> Option<HostSample> {
    // SAFETY: no preconditions.
    let cores = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) }.max(1);
    // SAFETY: an all-zero MEMORYSTATUSEX with its length set is the documented input.
    let mut mem: MEMORYSTATUSEX = unsafe { zeroed() };
    mem.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: mem is one writable MEMORYSTATUSEX.
    if unsafe { GlobalMemoryStatusEx(&mut mem) } == 0 || mem.ullTotalPhys == 0 {
        return None;
    }
    let memory_percent =
        mem.ullTotalPhys.saturating_sub(mem.ullAvailPhys) as f64 / mem.ullTotalPhys as f64 * 100.0;
    let [queue, page_file] = counters([
        r"\System\Processor Queue Length",
        r"\Paging File(_Total)\% Usage",
    ]);
    let load1 = load(f64::from(cores), queue.unwrap_or(0.0))?;
    Some(HostSample {
        load1,
        cores,
        memory_percent,
        swap_percent: page_file.map(|p| p.clamp(0.0, 100.0)),
    })
}

/// A load figure comparable to a Unix load average: the cores busy since the last
/// sample plus the threads waiting for a core, damped over one minute the way the
/// one-minute load average is. The first sample in a process measures a short window.
fn load(cores: f64, queue: f64) -> Option<f64> {
    let mut state = CPU.lock().unwrap_or_else(|e| e.into_inner());
    let (before_at, before_idle, before_total, before_load) = match state.as_ref() {
        Some(s) => (s.at, s.idle, s.total, Some(s.load)),
        None => {
            let (idle, total) = system_times()?;
            let at = Instant::now();
            std::thread::sleep(Duration::from_millis(250));
            (at, idle, total, None)
        }
    };
    let (idle, total) = system_times()?;
    let now = Instant::now();
    let spent = total.saturating_sub(before_total);
    let busy = if spent > 0 {
        spent.saturating_sub(idle.saturating_sub(before_idle)) as f64 / spent as f64
    } else {
        0.0
    };
    let current = busy.clamp(0.0, 1.0) * cores + queue.max(0.0);
    let value = match before_load {
        Some(prev) => {
            let keep = (-now.duration_since(before_at).as_secs_f64() / 60.0).exp();
            prev * keep + current * (1.0 - keep)
        }
        None => current,
    };
    *state = Some(CpuState {
        at: now,
        idle,
        total,
        load: value,
    });
    Some(value)
}

/// The current values of instantaneous performance counters, by their English names.
/// A counter the host does not have (no page file, say) reads as `None`.
fn counters<const N: usize>(paths: [&str; N]) -> [Option<f64>; N] {
    let mut out = [None; N];
    let mut query: PDH_HQUERY = std::ptr::null_mut();
    // SAFETY: a null data source opens a real-time query into `query`.
    if unsafe { PdhOpenQueryW(std::ptr::null(), 0, &mut query) } != 0 {
        return out;
    }
    let mut handles: [PDH_HCOUNTER; N] = [std::ptr::null_mut(); N];
    for (path, handle) in paths.iter().zip(handles.iter_mut()) {
        let wide: Vec<u16> = path.encode_utf16().chain(Some(0)).collect();
        // SAFETY: wide is NUL-terminated and lives for the call.
        if unsafe { PdhAddEnglishCounterW(query, wide.as_ptr(), 0, handle) } != 0 {
            *handle = std::ptr::null_mut();
        }
    }
    // SAFETY: query is open.
    if unsafe { PdhCollectQueryData(query) } == 0 {
        for (handle, slot) in handles.iter().zip(out.iter_mut()) {
            if handle.is_null() {
                continue;
            }
            let mut value = PDH_FMT_COUNTERVALUE::default();
            // SAFETY: handle belongs to query; value is writable.
            let rc = unsafe {
                PdhGetFormattedCounterValue(
                    *handle,
                    PDH_FMT_DOUBLE,
                    std::ptr::null_mut(),
                    &mut value,
                )
            };
            // Status 0 is valid data and 1 new data.
            if rc == 0 && value.CStatus <= 1 {
                // SAFETY: PDH_FMT_DOUBLE fills the double.
                let v = unsafe { value.Anonymous.doubleValue };
                *slot = v.is_finite().then_some(v);
            }
        }
    }
    // SAFETY: query is open and closed once.
    unsafe { PdhCloseQuery(query) };
    out
}

// ---------------------------------------------------------------------------------------
// Processes
// ---------------------------------------------------------------------------------------

/// The user SID of the process behind `process`, as bytes.
fn user_of(process: HANDLE) -> Option<Vec<u8>> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: process is a valid handle; token is writable.
    if unsafe { OpenProcessToken(process, TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let token = open(token)?;
    let mut len = 0u32;
    // SAFETY: a null buffer asks for the size.
    unsafe { GetTokenInformation(token.0, TokenUser, std::ptr::null_mut(), 0, &mut len) };
    if (len as usize) < size_of::<TOKEN_USER>() {
        return None;
    }
    // u64 words keep the TOKEN_USER aligned.
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: buf holds `len` writable bytes.
    if unsafe { GetTokenInformation(token.0, TokenUser, buf.as_mut_ptr().cast(), len, &mut len) }
        == 0
    {
        return None;
    }
    // SAFETY: the call filled a TOKEN_USER at the start of buf.
    let sid = unsafe { (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid };
    // The SID must lie inside buf, past the TOKEN_USER, before it is read.
    let start = buf.as_ptr() as usize;
    let end = start + len as usize;
    let at = sid as usize;
    if sid.is_null() || at < start + size_of::<TOKEN_USER>() || at >= end {
        return None;
    }
    // SAFETY: sid points inside the filled buffer.
    let sid_len = unsafe { GetLengthSid(sid) } as usize;
    if sid_len == 0 || sid_len > end - at {
        return None;
    }
    // SAFETY: the SID is sid_len bytes long and lies inside buf.
    Some(unsafe { std::slice::from_raw_parts(sid.cast::<u8>(), sid_len) }.to_vec())
}

pub fn processes() -> Vec<ProcSample> {
    // SAFETY: the pseudo handle of this process needs no closing.
    let Some(me) = user_of(unsafe { GetCurrentProcess() }) else {
        return Vec::new();
    };
    // SAFETY: no preconditions.
    let Some(snap) = open(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut entry = PROCESSENTRY32W {
        dwSize: size_of::<PROCESSENTRY32W>() as u32,
        ..Default::default()
    };
    // SAFETY: entry is writable with its size set.
    let mut more = unsafe { Process32FirstW(snap.0, &mut entry) } != 0;
    while more {
        if entry.th32ProcessID != 0 {
            if let Some(p) = one(&entry, &me) {
                out.push(p);
            }
        }
        // SAFETY: as above.
        more = unsafe { Process32NextW(snap.0, &mut entry) } != 0;
    }
    out
}

fn one(entry: &PROCESSENTRY32W, me: &[u8]) -> Option<ProcSample> {
    let pid = entry.th32ProcessID;
    // Memory read access is only for the command line and directory; without it the
    // process is still measured.
    // SAFETY: OpenProcess has no preconditions.
    let (process, readable) = match open(unsafe {
        OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_VM_READ, 0, pid)
    }) {
        Some(h) => (h, true),
        // SAFETY: as above.
        None => (
            open(unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) })?,
            false,
        ),
    };
    // Only the user's own processes: the same user Another runs as.
    if user_of(process.0)? != me {
        return None;
    }
    let (mut created, mut exited, mut kernel, mut user) = (
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
        FILETIME::default(),
    );
    // SAFETY: four writable FILETIMEs.
    if unsafe { GetProcessTimes(process.0, &mut created, &mut exited, &mut kernel, &mut user) } == 0
    {
        return None;
    }
    let mut mem = PROCESS_MEMORY_COUNTERS {
        cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: mem is writable with its size set.
    let rss = if unsafe { K32GetProcessMemoryInfo(process.0, &mut mem, mem.cb) } != 0 {
        mem.WorkingSetSize as u64
    } else {
        0
    };
    let (command, cwd) = if readable {
        peb::command_and_cwd(process.0)
    } else {
        (None, None)
    };
    let name_len = entry
        .szExeFile
        .iter()
        .position(|c| *c == 0)
        .unwrap_or(entry.szExeFile.len());
    let image = String::from_utf16_lossy(&entry.szExeFile[..name_len]);
    let (verb, command_hash) = command_fields(command.as_deref());
    Some(ProcSample {
        pid,
        ppid: entry.th32ParentProcessID,
        started: ticks(created),
        exe: exe_name(&image),
        verb,
        command_hash,
        cwd,
        rss_bytes: rss,
        // FILETIME durations count 100-nanosecond intervals.
        cpu_seconds: ticks(kernel).saturating_add(ticks(user)) as f64 / 1e7,
    })
}

/// The verb and the command hash from a command line read from the parameter block. A
/// command line that could not be read is unknown: no verb and an empty hash, so the
/// process is never counted as a duplicate even when its directory was read.
fn command_fields(command: Option<&[u16]>) -> (Option<String>, String) {
    let command = command.map(String::from_utf16_lossy).unwrap_or_default();
    (
        verb(second_word(&command)),
        command_hash(command.as_bytes()),
    )
}

/// The second word of a Windows command line. The first is the program, which may be
/// quoted and hold spaces. Only a plain word is used as a verb, and a plain word reads
/// the same under every argument-splitting rule.
fn second_word(command: &str) -> Option<&str> {
    let rest = command.trim_start();
    let rest = match rest.strip_prefix('"') {
        Some(quoted) => &quoted[quoted.find('"')? + 1..],
        None => &rest[rest.find(char::is_whitespace).unwrap_or(rest.len())..],
    };
    rest.split_whitespace().next()
}

/// The command line and working directory, read from the process's parameter block.
/// The block's layout is the one 64-bit Windows has kept for every release; 32-bit
/// processes under WOW64 keep a separate block and report neither.
#[cfg(target_pointer_width = "64")]
mod peb {
    use std::ffi::{c_void, OsString};
    use std::mem::{size_of, zeroed};
    use std::os::windows::ffi::OsStringExt;
    use std::path::PathBuf;

    use windows_sys::Wdk::System::Threading::{NtQueryInformationProcess, ProcessBasicInformation};
    use windows_sys::Win32::Foundation::HANDLE;
    use windows_sys::Win32::System::Diagnostics::Debug::ReadProcessMemory;
    use windows_sys::Win32::System::Threading::{IsWow64Process, PROCESS_BASIC_INFORMATION};

    /// Offsets in the 64-bit process environment block and its parameter block.
    const PEB_PROCESS_PARAMETERS: usize = 0x20;
    const PARAMS_CURRENT_DIRECTORY: usize = 0x38;
    const PARAMS_COMMAND_LINE: usize = 0x70;
    /// The longest string read, in UTF-16 units (the command line limit is 32767).
    const MAX_UNITS: usize = 32_768;

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct UnicodeString {
        length: u16,
        maximum_length: u16,
        buffer: usize,
    }

    fn read<T: Copy>(process: HANDLE, address: usize) -> Option<T> {
        // SAFETY: only plain C value types are read this way; all-zero is valid for them.
        let mut value: T = unsafe { zeroed() };
        let mut got = 0usize;
        // SAFETY: value is size_of::<T>() writable bytes.
        let ok = unsafe {
            ReadProcessMemory(
                process,
                address as *const c_void,
                (&raw mut value).cast(),
                size_of::<T>(),
                &mut got,
            )
        };
        (ok != 0 && got == size_of::<T>()).then_some(value)
    }

    fn read_string(process: HANDLE, address: usize) -> Option<Vec<u16>> {
        let s: UnicodeString = read(process, address)?;
        let units = usize::from(s.length) / 2;
        if s.buffer == 0 || units == 0 || units > MAX_UNITS {
            return None;
        }
        let mut buf = vec![0u16; units];
        let mut got = 0usize;
        // SAFETY: buf is units * 2 writable bytes.
        let ok = unsafe {
            ReadProcessMemory(
                process,
                s.buffer as *const c_void,
                buf.as_mut_ptr().cast(),
                units * 2,
                &mut got,
            )
        };
        (ok != 0 && got == units * 2).then_some(buf)
    }

    pub(super) fn command_and_cwd(process: HANDLE) -> (Option<Vec<u16>>, Option<PathBuf>) {
        let mut wow = 0;
        // SAFETY: wow is writable.
        if unsafe { IsWow64Process(process, &mut wow) } == 0 || wow != 0 {
            return (None, None);
        }
        // SAFETY: an all-zero PROCESS_BASIC_INFORMATION is valid.
        let mut info: PROCESS_BASIC_INFORMATION = unsafe { zeroed() };
        // SAFETY: info is one writable PROCESS_BASIC_INFORMATION.
        let status = unsafe {
            NtQueryInformationProcess(
                process,
                ProcessBasicInformation,
                (&raw mut info).cast(),
                size_of::<PROCESS_BASIC_INFORMATION>() as u32,
                std::ptr::null_mut(),
            )
        };
        if status < 0 || info.PebBaseAddress.is_null() {
            return (None, None);
        }
        // The addresses come from the other process's memory: never let them wrap.
        let Some(params) = (info.PebBaseAddress as usize)
            .checked_add(PEB_PROCESS_PARAMETERS)
            .and_then(|at| read::<usize>(process, at))
            .filter(|p| *p != 0)
        else {
            return (None, None);
        };
        let command = params
            .checked_add(PARAMS_COMMAND_LINE)
            .and_then(|at| read_string(process, at));
        let cwd = params
            .checked_add(PARAMS_CURRENT_DIRECTORY)
            .and_then(|at| read_string(process, at))
            .map(|mut w| {
                // The directory ends in a backslash; drop it unless it is a drive root.
                if w.len() > 3 && w.last() == Some(&u16::from(b'\\')) {
                    w.pop();
                }
                PathBuf::from(OsString::from_wide(&w))
            });
        (command, cwd)
    }
}

#[cfg(not(target_pointer_width = "64"))]
mod peb {
    use std::path::PathBuf;
    use windows_sys::Win32::Foundation::HANDLE;

    pub(super) fn command_and_cwd(_process: HANDLE) -> (Option<Vec<u16>>, Option<PathBuf>) {
        (None, None)
    }
}

#[cfg(test)]
mod tests {
    use super::{command_fields, second_word};

    #[test]
    fn an_unread_command_line_leaves_the_command_unknown() {
        assert_eq!(command_fields(None), (None, String::new()));
        let line: Vec<u16> = r"C:\bin\cargo.exe test".encode_utf16().collect();
        let (verb, hash) = command_fields(Some(&line));
        assert_eq!(verb.as_deref(), Some("test"));
        assert_eq!(hash.len(), 64);
    }

    #[test]
    fn second_word_skips_a_quoted_program() {
        assert_eq!(
            second_word(r#""C:\Program Files\x\cargo.exe" test --all"#),
            Some("test")
        );
        assert_eq!(second_word(r"C:\bin\cargo.exe build"), Some("build"));
        assert_eq!(second_word("cargo"), None);
        assert_eq!(second_word(r#""unterminated"#), None);
        assert_eq!(second_word(""), None);
    }
}
