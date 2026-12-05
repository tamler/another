//! The system probe behind the process and host detectors, on the machine the tests run
//! on (Linux, macOS and Windows). Children of this test binary stand in for jobs: they
//! are started in a temporary directory and measured through `SystemProbe`.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use another_core::detectors::{HostProbe, ProcSample, SystemProbe};

const CHILD_ENV: &str = "ANOTHER_PROBE_CHILD";
/// The test name a child runs as; it is also the child's second argument, the verb.
const CHILD_TEST: &str = "probe_child";
const ALLOC_MIB: usize = 96;

/// Runs only inside a child started by the tests below: it holds memory, spins or idles
/// until it is stopped.
#[test]
fn probe_child() {
    let Ok(mode) = std::env::var(CHILD_ENV) else {
        return;
    };
    let mut held = vec![0u8; ALLOC_MIB * 1024 * 1024];
    // Touch every page so it is resident.
    for i in (0..held.len()).step_by(4096) {
        held[i] = 1;
    }
    let end = Instant::now() + Duration::from_secs(60);
    let mut x = 0u64;
    while Instant::now() < end {
        if mode == "spin" {
            for i in 0..1_000_000u64 {
                x = std::hint::black_box(x.wrapping_add(i));
            }
        } else {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    std::hint::black_box((x, &held));
}

struct Kid(Child);

impl Drop for Kid {
    fn drop(&mut self) {
        // The test's own child: stop it and reap it.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn spawn(dir: &Path, mode: &str) -> Kid {
    let exe = std::env::current_exe().unwrap();
    Kid(Command::new(exe)
        .args([CHILD_TEST, "--exact", "--nocapture", "--test-threads=1"])
        .env(CHILD_ENV, mode)
        .current_dir(dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap())
}

/// The sample of `pid` once it shows up with memory resident.
fn sample_of(pid: u32) -> ProcSample {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        if let Some(p) = SystemProbe.processes().into_iter().find(|p| p.pid == pid) {
            if p.rss_bytes >= (ALLOC_MIB as u64) * 1024 * 1024 {
                return p;
            }
        }
        assert!(
            Instant::now() < deadline,
            "pid {pid} never showed up with its memory"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn same_dir(a: &Path, b: &Path) -> bool {
    std::fs::canonicalize(a).unwrap() == std::fs::canonicalize(b).unwrap()
}

fn expected_exe() -> String {
    let exe = std::env::current_exe().unwrap();
    let name = if cfg!(windows) {
        exe.file_stem()
    } else {
        exe.file_name()
    };
    name.unwrap().to_string_lossy().into_owned()
}

#[test]
fn host_sample_is_sane() {
    let h = SystemProbe
        .host()
        .expect("the host probe reads this system");
    assert!(h.cores >= 1);
    assert!(h.load1.is_finite() && h.load1 >= 0.0, "load {}", h.load1);
    assert!(
        h.memory_percent > 0.0 && h.memory_percent <= 100.0,
        "memory {}",
        h.memory_percent
    );
    if let Some(swap) = h.swap_percent {
        assert!((0.0..=100.0).contains(&swap), "swap {swap}");
    }
    // A second sample works too (Windows keeps CPU times between samples).
    let again = SystemProbe.host().unwrap();
    assert!(again.load1.is_finite() && again.load1 >= 0.0);
}

#[test]
fn a_child_is_measured_with_its_directory_command_and_memory() {
    let dir = tempfile::tempdir().unwrap();
    let kid = spawn(dir.path(), "idle");
    let p = sample_of(kid.0.id());
    assert_eq!(p.ppid, std::process::id());
    assert_eq!(p.exe, expected_exe());
    assert_eq!(p.verb.as_deref(), Some(CHILD_TEST));
    let cwd: PathBuf = p.cwd.clone().expect("the child's directory");
    assert!(
        same_dir(&cwd, dir.path()),
        "{} vs {}",
        cwd.display(),
        dir.path().display()
    );
    assert!(p.started > 0);
    assert_eq!(p.command_hash.len(), 64);
    // Under 4 GiB: the probe reports bytes, not pages or kilobytes.
    assert!(p.rss_bytes < 4 * 1024 * 1024 * 1024, "rss {}", p.rss_bytes);
    // This test process is listed too: the user's own processes are.
    assert!(SystemProbe
        .processes()
        .iter()
        .any(|q| q.pid == std::process::id()));
    // The start time names one process: it does not move between samples.
    let again = sample_of(kid.0.id());
    assert_eq!(again.started, p.started);
}

#[test]
fn two_runs_of_one_command_in_one_directory_match() {
    let dir = tempfile::tempdir().unwrap();
    let a = spawn(dir.path(), "idle");
    let b = spawn(dir.path(), "idle");
    let (pa, pb) = (sample_of(a.0.id()), sample_of(b.0.id()));
    assert_eq!(pa.command_hash, pb.command_hash);
    assert!(same_dir(pa.cwd.as_ref().unwrap(), pb.cwd.as_ref().unwrap()));
    assert_ne!((pa.pid, pa.started), (pb.pid, pb.started));
    // Another directory is another run.
    let other = tempfile::tempdir().unwrap();
    let c = spawn(other.path(), "idle");
    let pc = sample_of(c.0.id());
    assert!(!same_dir(
        pc.cwd.as_ref().unwrap(),
        pa.cwd.as_ref().unwrap()
    ));
}

#[test]
fn cpu_time_is_in_seconds() {
    let dir = tempfile::tempdir().unwrap();
    let kid = spawn(dir.path(), "spin");
    let first = sample_of(kid.0.id());
    let at = Instant::now();
    std::thread::sleep(Duration::from_secs(2));
    let second = sample_of(kid.0.id());
    let wall = at.elapsed().as_secs_f64();
    let used = second.cpu_seconds - first.cpu_seconds;
    // One spinning thread uses about one core; a unit error (ticks, 100 ns intervals,
    // Mach time units) is off by far more than this range.
    assert!(
        used > 0.2 * wall && used < 1.5 * wall + 0.2,
        "{used:.3} s of CPU in {wall:.3} s"
    );
}
