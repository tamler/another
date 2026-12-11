use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::{Resource, ResourceLiveness};

pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_millis(100);

pub(crate) fn probe(resource: &Resource, deadline: Instant) -> ResourceLiveness {
    let mut verdict = ResourceLiveness::Unknown;
    if let Some(pid) = resource.pid.filter(|_| !resource.pid_unverified) {
        match process_running(pid) {
            Some(true) => return ResourceLiveness::Alive,
            Some(false) => verdict = ResourceLiveness::Dead,
            None => {}
        }
    }
    let Some(addr) = local_addr(resource) else {
        return verdict;
    };
    let timeout = deadline
        .saturating_duration_since(Instant::now())
        .min(PROBE_TIMEOUT);
    if timeout.is_zero() {
        return ResourceLiveness::Unknown;
    }
    match TcpStream::connect_timeout(&addr, timeout) {
        Ok(_) => ResourceLiveness::Alive,
        Err(err) if err.kind() == ErrorKind::ConnectionRefused => ResourceLiveness::Dead,
        Err(_) => ResourceLiveness::Unknown,
    }
}

fn local_addr(resource: &Resource) -> Option<SocketAddr> {
    let endpoint = resource.endpoint.as_deref().unwrap_or("127.0.0.1");
    let mut addr = crate::federation::resource_socket_addr(endpoint, resource.port, true)?;
    if let Some(port) = resource.port {
        addr.set_port(port);
    }
    addr.set_ip(match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    });
    (addr.port() != 0).then_some(addr)
}

#[cfg(target_os = "linux")]
fn process_running(pid: u32) -> Option<bool> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Some(false);
    }
    // Like ps stat, but reads one kernel record without starting a subprocess.
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Ok(stat) => stat
            .rsplit_once(") ")
            .and_then(|(_, rest)| rest.chars().next())
            .map(|state| !matches!(state, 'Z' | 'X' | 'x')),
        Err(err)
            if err.kind() == ErrorKind::NotFound
                && std::path::Path::new("/proc/self/stat").exists() =>
        {
            Some(false)
        }
        Err(_) => None,
    }
}

#[cfg(target_os = "macos")]
fn process_running(pid: u32) -> Option<bool> {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return Some(false);
    };
    if pid == 0 {
        return Some(false);
    }
    // SAFETY: proc_pidinfo writes at most the size of this plain C record.
    let mut info: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
    let size = std::mem::size_of_val(&info) as libc::c_int;
    let got =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDTBSDINFO, 0, (&raw mut info).cast(), size) };
    if got == size {
        return Some(info.pbi_status != libc::SZOMB);
    }
    // SAFETY: signal zero checks existence without sending a signal.
    let gone = unsafe { libc::kill(pid, 0) } == -1
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::ESRCH);
    gone.then_some(false)
}

#[cfg(windows)]
fn process_running(pid: u32) -> Option<bool> {
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_INVALID_PARAMETER, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::System::Threading::{
        OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
    };

    // SAFETY: OpenProcess takes a PID and returns a new handle on success.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        return (std::io::Error::last_os_error().raw_os_error()
            == Some(ERROR_INVALID_PARAMETER as i32))
        .then_some(false);
    }
    // SAFETY: the handle is valid and owned here. The wait is a nonblocking check.
    let status = unsafe { WaitForSingleObject(handle, 0) };
    unsafe { CloseHandle(handle) };
    match status {
        WAIT_TIMEOUT => Some(true),
        WAIT_OBJECT_0 => Some(false),
        _ => None,
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn process_running(_pid: u32) -> Option<bool> {
    None
}
