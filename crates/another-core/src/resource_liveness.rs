use std::io::ErrorKind;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use crate::{Resource, ResourceLiveness};

pub(crate) const PROBE_TIMEOUT: Duration = Duration::from_millis(100);

pub(crate) fn can_probe(resource: &Resource) -> bool {
    recorded_pid(resource).is_some() || local_addr(resource).is_some()
}

fn recorded_pid(resource: &Resource) -> Option<u32> {
    resource.pid.filter(|_| !resource.pid_unverified)
}

pub(crate) fn probe(resource: &Resource, deadline: Instant) -> ResourceLiveness {
    let mut verdict = ResourceLiveness::Unknown;
    if let Some(pid) = recorded_pid(resource) {
        match process_running(pid) {
            Some(true) => return ResourceLiveness::Alive,
            Some(false) => verdict = ResourceLiveness::Dead,
            None => {}
        }
    }
    let Some((primary, fallback)) = local_addr(resource) else {
        return verdict;
    };
    let deadline = deadline.min(Instant::now() + PROBE_TIMEOUT);
    probe_addresses(primary, fallback, deadline, |addr, timeout| {
        TcpStream::connect_timeout(&addr, timeout).map(drop)
    })
}

fn probe_addresses(
    primary: SocketAddr,
    fallback: Option<SocketAddr>,
    deadline: Instant,
    connect: impl Fn(SocketAddr, Duration) -> std::io::Result<()> + Copy + Send + 'static,
) -> ResourceLiveness {
    let attempt = move |addr| {
        let timeout = deadline.saturating_duration_since(Instant::now());
        if timeout.is_zero() {
            Err(ErrorKind::TimedOut.into())
        } else {
            connect(addr, timeout)
        }
    };
    let Some(fallback) = fallback else {
        return tcp_verdict([attempt(primary)]);
    };

    // Let either family succeed immediately. Both workers use the original deadline,
    // and a missing result (including a failed spawn) leaves that address unverified.
    let (send, receive) = std::sync::mpsc::sync_channel(2);
    for addr in [primary, fallback] {
        let send = send.clone();
        let _ = std::thread::Builder::new().spawn(move || {
            let _ = send.send(attempt(addr));
        });
    }
    drop(send);
    tcp_verdict((0..2).map(|_| {
        receive
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .unwrap_or_else(|_| Err(ErrorKind::TimedOut.into()))
    }))
}

fn tcp_verdict(results: impl IntoIterator<Item = std::io::Result<()>>) -> ResourceLiveness {
    let mut refused = false;
    let mut uncertain = false;
    for result in results {
        match result {
            Ok(_) => return ResourceLiveness::Alive,
            Err(err) => match err.kind() {
                ErrorKind::ConnectionRefused => refused = true,
                // A disabled loopback address family cannot have a listener.
                ErrorKind::AddrNotAvailable
                | ErrorKind::NetworkUnreachable
                | ErrorKind::Unsupported => {}
                _ => uncertain = true,
            },
        }
    }
    if refused && !uncertain {
        ResourceLiveness::Dead
    } else {
        ResourceLiveness::Unknown
    }
}

fn local_addr(resource: &Resource) -> Option<(SocketAddr, Option<SocketAddr>)> {
    let endpoint = resource.endpoint.as_deref().unwrap_or("localhost");
    let (host, parsed_port) = crate::federation::resource_host_port(endpoint, resource.port);
    let port = resource.port.or(parsed_port).filter(|&port| port != 0)?;
    if host.eq_ignore_ascii_case("localhost") {
        return Some((
            SocketAddr::new(Ipv4Addr::LOCALHOST.into(), port),
            Some(SocketAddr::new(Ipv6Addr::LOCALHOST.into(), port)),
        ));
    }
    let ip = match host.parse::<IpAddr>().ok()? {
        IpAddr::V4(ip) if ip.is_unspecified() => Ipv4Addr::LOCALHOST.into(),
        IpAddr::V6(ip) if ip.is_unspecified() => Ipv6Addr::LOCALHOST.into(),
        ip => ip,
    };
    ip.is_loopback()
        .then_some((SocketAddr::new(ip, port), None))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{LeaseMode, ResourceKind};

    #[test]
    fn ipv6_listener_is_found_even_if_ipv4_times_out() {
        let primary = SocketAddr::from((Ipv4Addr::LOCALHOST, 8080));
        let fallback = SocketAddr::from((Ipv6Addr::LOCALHOST, 8080));
        let deadline = Instant::now() + Duration::from_millis(250);
        let result = probe_addresses(primary, Some(fallback), deadline, |addr, timeout| {
            if addr.is_ipv4() {
                std::thread::sleep(timeout);
                Err(ErrorKind::TimedOut.into())
            } else {
                Ok(())
            }
        });
        assert_eq!(result, ResourceLiveness::Alive);
    }

    #[test]
    fn ipv4_listener_is_found_even_if_ipv6_times_out() {
        let primary = SocketAddr::from((Ipv4Addr::LOCALHOST, 8080));
        let fallback = SocketAddr::from((Ipv6Addr::LOCALHOST, 8080));
        let deadline = Instant::now() + Duration::from_millis(250);
        let result = probe_addresses(primary, Some(fallback), deadline, |addr, timeout| {
            if addr.is_ipv6() {
                std::thread::sleep(timeout);
                Err(ErrorKind::TimedOut.into())
            } else {
                Ok(())
            }
        });
        assert_eq!(result, ResourceLiveness::Alive);
    }

    #[test]
    fn dual_loopback_timeout_cannot_be_treated_as_dead() {
        let primary = SocketAddr::from((Ipv4Addr::LOCALHOST, 8080));
        let fallback = SocketAddr::from((Ipv6Addr::LOCALHOST, 8080));
        let deadline = Instant::now() + Duration::from_millis(250);
        let result = probe_addresses(primary, Some(fallback), deadline, |addr, _| {
            Err(if addr.is_ipv4() {
                ErrorKind::ConnectionRefused
            } else {
                ErrorKind::TimedOut
            }
            .into())
        });
        assert_eq!(result, ResourceLiveness::Unknown);

        let deadline = Instant::now() + Duration::from_millis(250);
        let result = probe_addresses(primary, Some(fallback), deadline, |_, _| {
            Err(ErrorKind::ConnectionRefused.into())
        });
        assert_eq!(result, ResourceLiveness::Dead);
    }

    #[test]
    fn local_tcp_probe_has_no_target_for_non_loopback_endpoints() {
        let mut resource = Resource {
            resource_id: String::new(),
            node_id: String::new(),
            kind: ResourceKind::DevServer,
            name: String::new(),
            endpoint: None,
            port: Some(8080),
            pid: None,
            pid_unverified: false,
            project: None,
            purpose: None,
            mode: LeaseMode::Shared,
            owner: None,
            leases: Vec::new(),
            refcount: 0,
            status: "lapsed".into(),
            lapsed_since: None,
            metadata: serde_json::Value::Null,
            created_at: String::new(),
            node: None,
            reachable: None,
            liveness: None,
        };
        for endpoint in [
            "http://192.0.2.1:8080",
            "http://[2001:db8::1]:8080",
            "http://[::ffff:192.0.2.1]:8080",
            "http://server.example:8080",
        ] {
            resource.endpoint = Some(endpoint.into());
            assert!(
                local_addr(&resource).is_none(),
                "probe target for {endpoint}"
            );
        }
    }
}
