//! Alert detectors (public beta, part 2): conditions Another notices itself and reports
//! through the same subscriptions and outbox as every other alert. See docs/ALERTS.md.
//!
//! - `agent.stale`: an agent has been silent past a limit. A dedicated joined actor uses
//!   its own away threshold, the same one `another needs` reads. Every other agent uses
//!   the node-wide `stale_minutes` rule. Liveness for a joined actor is its authenticated
//!   activity clock. For any other agent it is that clock, the directory's last-seen time
//!   and the agent's own events in the log. No pane, transport session or receipt file
//!   is read.
//! - `agent.hung`: a dedicated joined actor still inside its away threshold whose declared
//!   work has not progressed. Same evidence and the same once-per-episode webhook path as
//!   away.
//! - `process.runaway`: one process over a memory (RSS) or CPU limit for a sustained time.
//! - `process.duplicate`: the same job command running more than once in one directory.
//! - `host.pressure`: load average, memory or swap over a limit for a sustained time.
//!
//! Every detector reports one `raised` alert when its limit is crossed and held, and one
//! `cleared` alert when the value has stayed below a lower clear limit for a hold time
//! (or `ended` / `gone` when the agent ended or the process exited). Nothing repeats while
//! a condition holds. Detectors only read; they never kill, signal or renice anything.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::alerts::{AlertEvent, ALERTS_DIR};
use crate::crypto::sha256_hex;
use crate::error::{Error, Result};
use crate::store::Store;

/// The alert types detectors raise.
pub const DETECTOR_TYPES: &[&str] = &[
    "agent.stale",
    "agent.hung",
    "process.runaway",
    "process.duplicate",
    "host.pressure",
];
/// The optional detector settings file, in [`ALERTS_DIR`].
pub const DETECTORS_FILE: &str = "detectors.json";

/// One limit with hysteresis. A value at or over `raise_at` for `raise_after_s` seconds
/// raises; once raised, a value under `clear_below` for `clear_after_s` seconds clears.
/// `clear_below` is lower than `raise_at`, so a value hovering at the limit does not
/// flap.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Rule {
    pub raise_at: f64,
    pub clear_below: f64,
    pub raise_after_s: u64,
    pub clear_after_s: u64,
}

impl Rule {
    const fn new(raise_at: f64, clear_below: f64, raise_after_s: u64, clear_after_s: u64) -> Rule {
        Rule {
            raise_at,
            clear_below,
            raise_after_s,
            clear_after_s,
        }
    }

    fn check(&self, name: &str) -> Result<()> {
        let ok = self.raise_at.is_finite()
            && self.clear_below.is_finite()
            && self.clear_below >= 0.0
            && self.clear_below < self.raise_at
            && self.raise_after_s <= 7 * 24 * 3600
            && self.clear_after_s <= 7 * 24 * 3600;
        if ok {
            Ok(())
        } else {
            Err(Error::Invalid(format!(
                "{DETECTORS_FILE}: {name} needs 0 <= clear_below < raise_at and hold times of at most a week"
            )))
        }
    }

    /// Advance `track` by one sample. Returns the crossing, if this sample made one.
    pub fn step(&self, track: &mut Track, value: f64, now: i64) -> Option<Crossing> {
        if !track.raised {
            if value >= self.raise_at {
                let since = *track.since.get_or_insert(now);
                if now - since >= secs_ms(self.raise_after_s) {
                    track.raised = true;
                    track.raised_at = now;
                    track.since = None;
                    return Some(Crossing::Raised);
                }
            } else {
                track.since = None;
            }
        } else if value < self.clear_below {
            let since = *track.since.get_or_insert(now);
            if now - since >= secs_ms(self.clear_after_s) {
                track.raised = false;
                track.since = None;
                return Some(Crossing::Cleared);
            }
        } else {
            track.since = None;
        }
        None
    }
}

fn secs_ms(s: u64) -> i64 {
    i64::try_from(s).unwrap_or(i64::MAX / 1000) * 1000
}

/// Where one subject stands against its rule.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Track {
    pub raised: bool,
    /// When the value first went past the limit it is waiting on (over `raise_at` while
    /// clear, under `clear_below` while raised).
    pub since: Option<i64>,
    /// When the current episode was raised.
    pub raised_at: i64,
}

/// A threshold crossing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Crossing {
    Raised,
    Cleared,
}

/// Detector settings, from `alerts/detectors.json`. Every field is optional; a missing
/// file is all defaults. A detector runs only while an active subscription asks for its
/// alert type.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct DetectorConfig {
    /// Seconds between samples. The daemon's alert pass runs every few seconds; the
    /// detectors look at most this often.
    pub sample_every_s: u64,
    /// Minutes an agent has been silent.
    pub stale_minutes: Rule,
    /// One process's resident memory, in GiB.
    pub process_rss_gib: Rule,
    /// One process's CPU use, in percent of one core.
    pub process_cpu_percent: Rule,
    /// Copies of one job command in one directory.
    pub duplicate_runs: Rule,
    /// Executable names whose runs are jobs for the duplicate detector.
    pub duplicate_jobs: Vec<String>,
    /// One-minute load average divided by the number of cores.
    pub host_load_per_core: Rule,
    /// Memory in use, in percent (total minus available).
    pub host_memory_percent: Rule,
    /// Swap in use, in percent.
    pub host_swap_percent: Rule,
}

impl Default for DetectorConfig {
    fn default() -> Self {
        DetectorConfig {
            sample_every_s: 30,
            stale_minutes: Rule::new(15.0, 5.0, 0, 0),
            process_rss_gib: Rule::new(3.0, 2.5, 15 * 60, 5 * 60),
            process_cpu_percent: Rule::new(90.0, 70.0, 15 * 60, 5 * 60),
            // Two or more runs raise; back to one run (under 1.5) clears.
            duplicate_runs: Rule::new(2.0, 1.5, 5 * 60, 2 * 60),
            duplicate_jobs: [
                "cargo", "pytest", "npm", "pnpm", "yarn", "bun", "go", "make",
            ]
            .map(String::from)
            .to_vec(),
            host_load_per_core: Rule::new(3.0, 2.0, 5 * 60, 5 * 60),
            host_memory_percent: Rule::new(90.0, 80.0, 5 * 60, 5 * 60),
            host_swap_percent: Rule::new(80.0, 60.0, 5 * 60, 5 * 60),
        }
    }
}

impl DetectorConfig {
    fn check(&self) -> Result<()> {
        if self.sample_every_s == 0 || self.sample_every_s > 3600 {
            return Err(Error::Invalid(format!(
                "{DETECTORS_FILE}: sample_every_s must be 1 to 3600"
            )));
        }
        self.stale_minutes.check("stale_minutes")?;
        self.process_rss_gib.check("process_rss_gib")?;
        self.process_cpu_percent.check("process_cpu_percent")?;
        self.duplicate_runs.check("duplicate_runs")?;
        self.host_load_per_core.check("host_load_per_core")?;
        self.host_memory_percent.check("host_memory_percent")?;
        self.host_swap_percent.check("host_swap_percent")?;
        if self.duplicate_jobs.len() > 100
            || self
                .duplicate_jobs
                .iter()
                .any(|j| j.is_empty() || j.len() > 64 || j.contains('/'))
        {
            return Err(Error::Invalid(format!(
                "{DETECTORS_FILE}: duplicate_jobs holds executable names (no paths), at most 100"
            )));
        }
        Ok(())
    }
}

/// The detector settings of `home`: defaults when the file is missing, an error naming
/// the file when it does not parse or holds an invalid limit.
pub fn load_config(home: &Path) -> Result<DetectorConfig> {
    let path = home.join(ALERTS_DIR).join(DETECTORS_FILE);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(DetectorConfig::default()),
        Err(e) => {
            return Err(Error::Invalid(format!(
                "cannot read {}: {}",
                path.display(),
                e.kind()
            )))
        }
    };
    let config: DetectorConfig = serde_json::from_str(&text).map_err(|e| {
        Error::Invalid(format!(
            "{} does not parse at line {}, column {}",
            path.display(),
            e.line(),
            e.column()
        ))
    })?;
    config.check()?;
    Ok(config)
}

// ---------------------------------------------------------------------------------------
// What the host looks like
// ---------------------------------------------------------------------------------------

/// One sample of the host.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct HostSample {
    pub load1: f64,
    pub cores: u32,
    pub memory_percent: f64,
    /// `None` when the host has no swap.
    pub swap_percent: Option<f64>,
}

/// One process owned by the user Another runs as.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ProcSample {
    pub pid: u32,
    pub ppid: u32,
    /// The kernel's start time of the process, so a reused pid is a new subject.
    pub started: u64,
    /// The executable's file name (from the first argument), never the whole command.
    pub exe: String,
    /// The first argument after the executable when it is a plain word (`test` in
    /// `cargo test`), for the summary.
    pub verb: Option<String>,
    /// A hash of the whole command line, to tell identical runs apart from others. The
    /// command line itself is never stored or sent: it can carry tokens. Empty when the
    /// command line could not be read: such a process is never counted as a duplicate.
    pub command_hash: String,
    pub cwd: Option<PathBuf>,
    pub rss_bytes: u64,
    /// CPU time used so far, user plus system.
    pub cpu_seconds: f64,
}

/// Where the detectors read the host from. The system one reads Linux `/proc`, macOS
/// libproc and sysctl, or the Windows process and performance APIs; on other systems it
/// reports nothing, and the process and host detectors stay quiet.
pub trait HostProbe {
    fn host(&self) -> Option<HostSample>;
    fn processes(&self) -> Vec<ProcSample>;
}

/// The probe of the machine Another runs on.
pub struct SystemProbe;

impl HostProbe for SystemProbe {
    fn host(&self) -> Option<HostSample> {
        os::host()
    }

    fn processes(&self) -> Vec<ProcSample> {
        os::processes()
    }
}

/// A probe that sees nothing: for passes that must not look at the host.
pub struct NoProbe;

impl HostProbe for NoProbe {
    fn host(&self) -> Option<HostSample> {
        None
    }

    fn processes(&self) -> Vec<ProcSample> {
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::{HostSample, ProcSample};
    use crate::crypto::sha256_hex;

    /// Clock ticks per second of `/proc/<pid>/stat` times. Linux reports them in USER_HZ,
    /// which is 100 on every mainstream architecture.
    const TICKS: f64 = 100.0;

    pub fn host() -> Option<HostSample> {
        let load1: f64 = std::fs::read_to_string("/proc/loadavg")
            .ok()?
            .split_whitespace()
            .next()?
            .parse()
            .ok()?;
        let stat = std::fs::read_to_string("/proc/stat").ok()?;
        let cores = stat
            .lines()
            .filter(|l| {
                l.strip_prefix("cpu")
                    .is_some_and(|r| r.starts_with(|c: char| c.is_ascii_digit()))
            })
            .count()
            .max(1);
        let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
        let kb = |key: &str| -> Option<f64> {
            meminfo
                .lines()
                .find_map(|l| l.strip_prefix(key)?.strip_prefix(':'))?
                .split_whitespace()
                .next()?
                .parse()
                .ok()
        };
        let total = kb("MemTotal")?;
        let available = kb("MemAvailable")?;
        let swap_total = kb("SwapTotal").unwrap_or(0.0);
        let swap_free = kb("SwapFree").unwrap_or(0.0);
        Some(HostSample {
            load1,
            cores: u32::try_from(cores).unwrap_or(u32::MAX),
            memory_percent: if total > 0.0 {
                (total - available) / total * 100.0
            } else {
                0.0
            },
            swap_percent: (swap_total > 0.0).then(|| (swap_total - swap_free) / swap_total * 100.0),
        })
    }

    pub fn processes() -> Vec<ProcSample> {
        use std::os::unix::fs::MetadataExt;
        let Ok(me) = std::fs::metadata("/proc/self") else {
            return Vec::new();
        };
        let Ok(dir) = std::fs::read_dir("/proc") else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for entry in dir.flatten() {
            let Some(pid) = entry
                .file_name()
                .to_str()
                .and_then(|n| n.parse::<u32>().ok())
            else {
                continue;
            };
            let path = entry.path();
            // Only the user's own processes: the same user Another runs as.
            if !std::fs::metadata(&path).is_ok_and(|m| m.uid() == me.uid()) {
                continue;
            }
            if let Some(p) = one(pid, &path) {
                out.push(p);
            }
        }
        out
    }

    fn one(pid: u32, path: &std::path::Path) -> Option<ProcSample> {
        let stat = std::fs::read_to_string(path.join("stat")).ok()?;
        // The command name in parentheses can hold spaces and parentheses: fields are
        // counted after the last one.
        let rest = &stat[stat.rfind(')')? + 1..];
        let f: Vec<&str> = rest.split_whitespace().collect();
        // rest starts at field 3 (state): ppid is field 4, utime 14, stime 15, start 22.
        let ppid = f.get(1)?.parse().ok()?;
        let utime: f64 = f.get(11)?.parse().ok()?;
        let stime: f64 = f.get(12)?.parse().ok()?;
        let started = f.get(19)?.parse().ok()?;
        let status = std::fs::read_to_string(path.join("status")).ok()?;
        let rss_kb: u64 = status
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))
            .and_then(|v| v.split_whitespace().next()?.parse().ok())
            .unwrap_or(0);
        let cmdline = std::fs::read(path.join("cmdline")).unwrap_or_default();
        let args: Vec<String> = cmdline
            .split(|b| *b == 0)
            .filter(|a| !a.is_empty())
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        let exe = args
            .first()
            .map(|a| a.rsplit('/').next().unwrap_or(a).to_string())
            .unwrap_or_default();
        let verb = args
            .get(1)
            .filter(|a| {
                a.len() <= 32
                    && a.chars()
                        .all(|c| c.is_ascii_lowercase() || c == '-' || c == '_')
            })
            .cloned();
        Some(ProcSample {
            pid,
            ppid,
            started,
            exe,
            verb,
            command_hash: sha256_hex(&cmdline),
            cwd: std::fs::read_link(path.join("cwd")).ok(),
            rss_bytes: rss_kb * 1024,
            cpu_seconds: (utime + stime) / TICKS,
        })
    }
}

#[cfg(any(target_os = "macos", windows))]
mod command;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

#[cfg(target_os = "linux")]
use linux as os;
#[cfg(target_os = "macos")]
use macos as os;
#[cfg(windows)]
use windows as os;

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
mod os {
    use super::{HostSample, ProcSample};

    pub fn host() -> Option<HostSample> {
        None
    }

    pub fn processes() -> Vec<ProcSample> {
        Vec::new()
    }
}

// ---------------------------------------------------------------------------------------
// Detection
// ---------------------------------------------------------------------------------------

/// One subject's reading in one sample.
struct Reading {
    key: String,
    ty: &'static str,
    value: f64,
    rule: Rule,
    agent: Option<String>,
    project: Option<String>,
    path: Option<String>,
    /// The subject, for example `pid 4242 cargo` or `host`.
    subject: String,
    /// The one-line summary for a raise and for a clear.
    raised: String,
    cleared: String,
}

/// A joined agent and when it was last seen alive.
struct Agent {
    address: String,
    project: Option<String>,
    project_path: Option<String>,
    alive_at: i64,
    ended: bool,
    /// Dedicated local join (`another join` or stdio). Its away and hung alerts follow
    /// the per-actor view, not [`DetectorConfig::stale_minutes`].
    joined: bool,
}

fn agents(store: &Store, alerts: &Connection) -> Result<Vec<Agent>> {
    let rows = store.read(|conn| {
        let mut stmt = conn.prepare(
            "SELECT a.agent_id, a.name, p.slug, a.address, a.status, a.created_at,
                    a.last_seen_at, p.abs_path, c.name, c.last_actor_activity_at,
                    s.closed_at, c.retired_at, c.native_key, c.parent_actor_id
             FROM agents a
             LEFT JOIN projects p ON p.project_id = a.project_id
             LEFT JOIN contract_actors c ON c.actor_id = a.agent_id
             LEFT JOIN session_scopes s ON s.scope_id = c.session_scope_id
             WHERE a.node_id = ?1",
        )?;
        let rows = stmt
            .query_map([store.node_id()], |r| {
                let name: String = r.get(1)?;
                let slug: Option<String> = r.get(2)?;
                let stored: Option<String> = r.get(3)?;
                let actor_name: Option<String> = r.get(8)?;
                let address = actor_name
                    .or(stored)
                    .unwrap_or_else(|| crate::identity::address(&name, slug.as_deref()));
                let status: String = r.get(4)?;
                let created: i64 = r.get(5)?;
                let seen: Option<i64> = r.get(6)?;
                let activity: Option<i64> = r.get(9)?;
                let closed: Option<i64> = r.get(10)?;
                let retired: Option<i64> = r.get(11)?;
                let native_key: Option<String> = r.get(12)?;
                let parent: Option<String> = r.get(13)?;
                Ok(Agent {
                    address,
                    project: slug,
                    project_path: r.get(7)?,
                    alive_at: created.max(seen.unwrap_or(0)).max(activity.unwrap_or(0)),
                    ended: status == "offline" || closed.is_some() || retired.is_some(),
                    joined: parent.is_none()
                        && native_key.as_deref() == Some(crate::actor_leases::JOIN_NATIVE_KEY),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    })?;
    // The agent's own events in the log (mail, holds, queue actions, status), as the
    // dispatcher read them.
    let mut seen = alerts.prepare("SELECT at FROM actor_seen WHERE actor = ?1")?;
    let mut out = Vec::with_capacity(rows.len());
    for mut a in rows {
        if let Some(at) = seen
            .query_row([&a.address], |r| r.get::<_, i64>(0))
            .optional()?
        {
            a.alive_at = a.alive_at.max(at);
        }
        out.push(a);
    }
    Ok(out)
}

/// Record the latest event time of each actor in `rows` (actor, ts), for the stale
/// detector.
pub(crate) fn note_actors(tx: &Connection, rows: &[(String, i64)]) -> Result<()> {
    let mut latest: BTreeMap<&str, i64> = BTreeMap::new();
    for (actor, ts) in rows {
        let at = latest.entry(actor.as_str()).or_insert(*ts);
        *at = (*at).max(*ts);
    }
    for (actor, at) in latest {
        tx.execute(
            "INSERT INTO actor_seen (actor, at) VALUES (?1, ?2)
             ON CONFLICT(actor) DO UPDATE SET at = max(at, excluded.at)",
            params![actor, at],
        )?;
    }
    Ok(())
}

fn minutes(ms: i64) -> String {
    format!("{} min", ms.max(0) / 60_000)
}

fn stale_readings(
    store: &Store,
    tx: &Connection,
    cfg: &DetectorConfig,
    now: i64,
) -> Result<Vec<Reading>> {
    let rule = cfg.stale_minutes;
    let mut out = Vec::new();
    for a in agents(store, tx)? {
        // Dedicated joined actors are read with their own away threshold below.
        if a.ended || a.joined {
            continue;
        }
        let silent = now - a.alive_at;
        out.push(Reading {
            key: format!("stale:{}", a.address),
            ty: "agent.stale",
            value: silent as f64 / 60_000.0,
            rule,
            agent: Some(a.address.clone()),
            project: a.project.clone(),
            path: None,
            subject: a.address.clone(),
            raised: format!(
                "{} has been silent for {} (limit {} min)",
                a.address,
                minutes(silent),
                rule.raise_at
            ),
            cleared: format!("{} is active again", a.address),
        });
    }
    Ok(out)
}

/// Joined away and hung are the boolean `another needs` already shows. A value of 1
/// raises on this sample and a value of 0 clears on this sample, so the webhook cannot
/// lag the list by the node-wide silence band.
fn presence_rule() -> Rule {
    Rule::new(1.0, 0.5, 0, 0)
}

fn limit_seconds(ms: i64) -> String {
    format!("{} s", ms.max(0) / 1000)
}

fn joined_presence_readings(
    store: &Store,
    tx: &Connection,
    wanted: &BTreeSet<&str>,
    now: i64,
) -> Result<Vec<Reading>> {
    let want_stale = wanted.contains("agent.stale");
    let want_hung = wanted.contains("agent.hung");
    if !want_stale && !want_hung {
        return Ok(Vec::new());
    }
    let known = agents(store, tx)?;
    let rule = presence_rule();
    let mut out = Vec::new();
    for actor in store.joined_actors()? {
        let project = known
            .iter()
            .find(|agent| agent.address == actor.name)
            .and_then(|agent| agent.project.clone());
        if want_stale {
            let silent = now.saturating_sub(actor.last_actor_activity_at);
            let away_ms = actor
                .stale_since
                .map(|at| at.saturating_sub(actor.last_actor_activity_at))
                .unwrap_or(0);
            out.push(Reading {
                key: format!("stale:{}", actor.name),
                ty: "agent.stale",
                value: if actor.stale { 1.0 } else { 0.0 },
                rule,
                agent: Some(actor.name.clone()),
                project: project.clone(),
                path: None,
                subject: actor.name.clone(),
                raised: format!(
                    "{} has been silent for {} (limit {})",
                    actor.name,
                    minutes(silent),
                    limit_seconds(away_ms)
                ),
                cleared: format!("{} is active again", actor.name),
            });
        }
        if want_hung {
            let stalled = actor
                .last_progress_at
                .map(|at| now.saturating_sub(at))
                .unwrap_or(0);
            let hung_ms = match (actor.hung_since, actor.last_progress_at) {
                (Some(at), Some(progress)) => at.saturating_sub(progress),
                _ => 0,
            };
            let work = actor
                .work
                .clone()
                .unwrap_or_else(|| "declared work".to_string());
            out.push(Reading {
                key: format!("hung:{}", actor.name),
                ty: "agent.hung",
                value: if actor.hung { 1.0 } else { 0.0 },
                rule,
                agent: Some(actor.name.clone()),
                project,
                path: None,
                subject: actor.name.clone(),
                raised: format!(
                    "{} has not progressed on {work} for {} (limit {})",
                    actor.name,
                    minutes(stalled),
                    limit_seconds(hung_ms)
                ),
                cleared: format!("{} is no longer hung", actor.name),
            });
        }
    }
    Ok(out)
}

/// The agent a directory belongs to: the one live agent registered in the deepest project
/// that holds it. With none or several, only the project is named.
fn owner_of(agents: &[Agent], dir: Option<&Path>) -> (Option<String>, Option<String>) {
    let Some(dir) = dir else {
        return (None, None);
    };
    let deepest = agents
        .iter()
        .filter_map(|a| Some((a, Path::new(a.project_path.as_deref()?))))
        .filter(|(_, p)| dir.starts_with(p))
        .map(|(_, p)| p.components().count())
        .max();
    let Some(depth) = deepest else {
        return (None, None);
    };
    let here: Vec<&Agent> = agents
        .iter()
        .filter(|a| {
            a.project_path
                .as_deref()
                .is_some_and(|p| dir.starts_with(p) && Path::new(p).components().count() == depth)
        })
        .collect();
    let project = here.first().and_then(|a| a.project.clone());
    let live: Vec<&&Agent> = here.iter().filter(|a| !a.ended).collect();
    match live.as_slice() {
        [one] => (Some(one.address.clone()), project),
        _ => (None, project),
    }
}

fn gib(bytes: f64) -> String {
    format!("{:.1} GiB", bytes / (1024.0 * 1024.0 * 1024.0))
}

fn job_name(p: &ProcSample) -> String {
    match &p.verb {
        Some(v) => format!("{} {v}", p.exe),
        None => p.exe.clone(),
    }
}

fn process_readings(
    tx: &Connection,
    cfg: &DetectorConfig,
    procs: &[ProcSample],
    agents: &[Agent],
    now: i64,
) -> Result<Vec<Reading>> {
    let mut out = Vec::new();
    for p in procs {
        let id = format!("{}:{}", p.pid, p.started);
        let subject = format!("pid {} {}", p.pid, p.exe);
        let (agent, project) = owner_of(agents, p.cwd.as_deref());
        let path = p.cwd.as_ref().map(|c| c.display().to_string());
        let rss = cfg.process_rss_gib;
        out.push(Reading {
            key: format!("rss:{id}"),
            ty: "process.runaway",
            value: p.rss_bytes as f64 / (1024.0 * 1024.0 * 1024.0),
            rule: rss,
            agent: agent.clone(),
            project: project.clone(),
            path: path.clone(),
            subject: subject.clone(),
            raised: format!(
                "{subject}: memory {} over {:.1} GiB for {}",
                gib(p.rss_bytes as f64),
                rss.raise_at,
                minutes(secs_ms(rss.raise_after_s))
            ),
            cleared: format!(
                "{subject}: memory {}, under {:.1} GiB",
                gib(p.rss_bytes as f64),
                rss.clear_below
            ),
        });
        // CPU use is the CPU time gained since the last sample of this process.
        let key = format!("cpu:{id}");
        let prev: Option<(f64, i64)> = tx
            .query_row(
                "SELECT prev, prev_at FROM detector_state WHERE key = ?1 AND prev IS NOT NULL",
                [&key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        tx.execute(
            "INSERT INTO detector_state (key, prev, prev_at, seen_at) VALUES (?1, ?2, ?3, ?3)
             ON CONFLICT(key) DO UPDATE SET prev = excluded.prev, prev_at = excluded.prev_at",
            params![key, p.cpu_seconds, now],
        )?;
        let Some((cpu_before, at_before)) = prev else {
            continue;
        };
        if now <= at_before {
            continue;
        }
        let percent =
            (p.cpu_seconds - cpu_before).max(0.0) / ((now - at_before) as f64 / 1000.0) * 100.0;
        let cpu = cfg.process_cpu_percent;
        out.push(Reading {
            key,
            ty: "process.runaway",
            value: percent,
            rule: cpu,
            agent,
            project,
            path,
            subject: subject.clone(),
            raised: format!(
                "{subject}: CPU {percent:.0}% of a core, over {:.0}% for {}",
                cpu.raise_at,
                minutes(secs_ms(cpu.raise_after_s))
            ),
            cleared: format!(
                "{subject}: CPU {percent:.0}% of a core, under {:.0}%",
                cpu.clear_below
            ),
        });
    }
    Ok(out)
}

fn duplicate_readings(
    cfg: &DetectorConfig,
    procs: &[ProcSample],
    agents: &[Agent],
) -> Vec<Reading> {
    // Runs of one job command in one directory. A process started by another copy of the
    // same command is part of that run, not a second one.
    let mut groups: BTreeMap<(String, PathBuf), Vec<&ProcSample>> = BTreeMap::new();
    for p in procs {
        let Some(cwd) = &p.cwd else { continue };
        // An unread command line is unknown, not a match for every other unread one.
        if p.command_hash.is_empty() {
            continue;
        }
        if cfg.duplicate_jobs.iter().any(|j| j == &p.exe) {
            groups
                .entry((p.command_hash.clone(), cwd.clone()))
                .or_default()
                .push(p);
        }
    }
    let rule = cfg.duplicate_runs;
    let mut out = Vec::new();
    for ((hash, cwd), members) in groups {
        let pids: BTreeSet<u32> = members.iter().map(|p| p.pid).collect();
        let runs: Vec<&&ProcSample> = members.iter().filter(|p| !pids.contains(&p.ppid)).collect();
        let Some(first) = runs.first() else { continue };
        let job = job_name(first);
        let (agent, project) = owner_of(agents, Some(&cwd));
        let dir = cwd.display().to_string();
        out.push(Reading {
            key: format!(
                "dup:{}",
                &sha256_hex(format!("{hash}\n{dir}").as_bytes())[..32]
            ),
            ty: "process.duplicate",
            value: runs.len() as f64,
            rule,
            agent,
            project,
            path: Some(dir.clone()),
            subject: format!("{job} in {dir}"),
            raised: format!(
                "{} runs of {job} in {dir} (pids {}), for {}",
                runs.len(),
                runs.iter()
                    .map(|p| p.pid.to_string())
                    .collect::<Vec<_>>()
                    .join(", "),
                minutes(secs_ms(rule.raise_after_s))
            ),
            cleared: format!("{} run of {job} left in {dir}", runs.len()),
        });
    }
    out
}

fn host_readings(cfg: &DetectorConfig, host: &HostSample) -> Vec<Reading> {
    let mut out = Vec::new();
    let per_core = host.load1 / f64::from(host.cores.max(1));
    let load = cfg.host_load_per_core;
    out.push(Reading {
        key: "host:load".into(),
        ty: "host.pressure",
        value: per_core,
        rule: load,
        agent: None,
        project: None,
        path: None,
        subject: "host load".into(),
        raised: format!(
            "host load {:.1} over {:.1} ({} x {} cores) for {}",
            host.load1,
            load.raise_at * f64::from(host.cores),
            load.raise_at,
            host.cores,
            minutes(secs_ms(load.raise_after_s))
        ),
        cleared: format!(
            "host load {:.1}, under {:.1}",
            host.load1,
            load.clear_below * f64::from(host.cores)
        ),
    });
    let mem = cfg.host_memory_percent;
    out.push(Reading {
        key: "host:memory".into(),
        ty: "host.pressure",
        value: host.memory_percent,
        rule: mem,
        agent: None,
        project: None,
        path: None,
        subject: "host memory".into(),
        raised: format!(
            "host memory {:.0}% in use, over {:.0}% for {}",
            host.memory_percent,
            mem.raise_at,
            minutes(secs_ms(mem.raise_after_s))
        ),
        cleared: format!(
            "host memory {:.0}% in use, under {:.0}%",
            host.memory_percent, mem.clear_below
        ),
    });
    if let Some(swap) = host.swap_percent {
        let rule = cfg.host_swap_percent;
        out.push(Reading {
            key: "host:swap".into(),
            ty: "host.pressure",
            value: swap,
            rule,
            agent: None,
            project: None,
            path: None,
            subject: "host swap".into(),
            raised: format!(
                "host swap {swap:.0}% in use, over {:.0}% for {}",
                rule.raise_at,
                minutes(secs_ms(rule.raise_after_s))
            ),
            cleared: format!(
                "host swap {swap:.0}% in use, under {:.0}%",
                rule.clear_below
            ),
        });
    }
    out
}

/// No subscription asks for a detector type: drop every detector's state, so subscribing
/// later starts fresh.
pub(crate) fn forget(tx: &Connection) -> Result<()> {
    tx.execute("DELETE FROM detector_state", [])?;
    tx.execute("DELETE FROM meta WHERE key LIKE 'detect_%'", [])?;
    Ok(())
}

/// The alerts of one detector sample, written in `tx` (the fan-out transaction of the
/// alerts database) with the state that keeps them from repeating. `wanted` are the
/// detector types an active subscription asks for; the others are not looked at and
/// their state is dropped, so subscribing later starts fresh.
pub(crate) fn sample(
    store: &Store,
    tx: &Connection,
    cfg: &DetectorConfig,
    probe: &dyn HostProbe,
    wanted: &BTreeSet<&str>,
    now: i64,
) -> Result<Vec<AlertEvent>> {
    for ty in DETECTOR_TYPES {
        if !wanted.contains(ty) {
            tx.execute("DELETE FROM detector_state WHERE kind = ?1", [ty])?;
            tx.execute(
                "DELETE FROM meta WHERE key = ?1",
                [format!("detect_started:{ty}")],
            )?;
        }
    }
    let last: Option<i64> = tx
        .query_row("SELECT value FROM meta WHERE key = 'detect_at'", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
        .and_then(|v| v.parse().ok());
    if last.is_some_and(|at| now - at < secs_ms(cfg.sample_every_s)) {
        return Ok(Vec::new());
    }
    tx.execute(
        "INSERT INTO meta (key, value) VALUES ('detect_at', ?1)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        [now.to_string()],
    )?;
    let mut readings = Vec::new();
    if wanted.contains("agent.stale") || wanted.contains("agent.hung") {
        readings.extend(joined_presence_readings(store, tx, wanted, now)?);
    }
    if wanted.contains("agent.stale") {
        readings.extend(stale_readings(store, tx, cfg, now)?);
    }
    let want_runaway = wanted.contains("process.runaway");
    let want_duplicate = wanted.contains("process.duplicate");
    if want_runaway || want_duplicate {
        let procs = probe.processes();
        let known = agents(store, tx)?;
        if want_runaway {
            readings.extend(process_readings(tx, cfg, &procs, &known, now)?);
        }
        if want_duplicate {
            readings.extend(duplicate_readings(cfg, &procs, &known));
        }
    }
    if wanted.contains("host.pressure") {
        if let Some(host) = probe.host() {
            readings.extend(host_readings(cfg, &host));
        }
    }
    settle(tx, readings, wanted, now)
}

// A stale baseline uses the raised state for hysteresis without announcing an episode.
const UNANNOUNCED_BASELINE: i64 = i64::MIN;

/// Step every reading against its stored state, and close the episodes of subjects that
/// are gone (an agent that ended, a process that exited, a run that finished).
fn settle(
    tx: &Connection,
    readings: Vec<Reading>,
    wanted: &BTreeSet<&str>,
    now: i64,
) -> Result<Vec<AlertEvent>> {
    let mut out = Vec::new();
    let mut present = BTreeSet::new();
    for ty in wanted {
        // The first sample of `agent.stale` or `agent.hung` takes actors already in
        // that state as they are: turning the detector on does not report every agent
        // that went quiet, or whose work had already stalled, long ago.
        let started: bool = tx
            .query_row(
                "SELECT 1 FROM meta WHERE key = ?1",
                [format!("detect_started:{ty}")],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        let baseline = matches!(*ty, "agent.stale" | "agent.hung") && !started;
        for r in readings.iter().filter(|r| r.ty == *ty) {
            present.insert(r.key.clone());
            let stored: Option<(bool, Option<i64>, i64)> = tx
                .query_row(
                    "SELECT raised, since, raised_at FROM detector_state WHERE key = ?1 AND kind IS NOT NULL",
                    [&r.key],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )
                .optional()?;
            let mut track = stored
                .map(|(raised, since, raised_at)| Track {
                    raised,
                    since,
                    raised_at,
                })
                .unwrap_or_default();
            let crossing = if baseline && r.value >= r.rule.raise_at {
                track = Track {
                    raised: true,
                    since: None,
                    raised_at: UNANNOUNCED_BASELINE,
                };
                None
            } else {
                r.rule.step(&mut track, r.value, now)
            };
            tx.execute(
                "INSERT INTO detector_state (key, kind, raised, since, raised_at, seen_at, subject, agent, project, path)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                 ON CONFLICT(key) DO UPDATE SET kind = excluded.kind, raised = excluded.raised,
                   since = excluded.since, raised_at = excluded.raised_at, seen_at = excluded.seen_at,
                   subject = excluded.subject, agent = excluded.agent, project = excluded.project,
                   path = excluded.path",
                params![
                    r.key, r.ty, track.raised, track.since, track.raised_at, now, r.subject,
                    r.agent, r.project, r.path
                ],
            )?;
            if let Some(c) = crossing.filter(|_| track.raised_at != UNANNOUNCED_BASELINE) {
                let (status, summary) = match c {
                    Crossing::Raised => ("raised", &r.raised),
                    Crossing::Cleared => ("cleared", &r.cleared),
                };
                out.push(event(
                    r.ty,
                    &r.key,
                    track.raised_at,
                    status,
                    summary,
                    r,
                    now,
                ));
            }
        }
        if !started {
            tx.execute(
                "INSERT OR IGNORE INTO meta (key, value) VALUES (?1, ?2)",
                params![format!("detect_started:{ty}"), now.to_string()],
            )?;
        }
    }
    // Subjects not seen in this sample.
    struct Gone {
        key: String,
        kind: Option<String>,
        raised: bool,
        raised_at: i64,
        subject: Option<String>,
        agent: Option<String>,
        project: Option<String>,
        path: Option<String>,
    }
    let gone: Vec<Gone> = {
        let mut stmt = tx.prepare(
            "SELECT key, kind, raised, raised_at, subject, agent, project, path FROM detector_state WHERE seen_at < ?1",
        )?;
        let rows = stmt
            .query_map([now], |r| {
                Ok(Gone {
                    key: r.get(0)?,
                    kind: r.get(1)?,
                    raised: r.get::<_, Option<bool>>(2)?.unwrap_or(false),
                    raised_at: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                    subject: r.get(4)?,
                    agent: r.get(5)?,
                    project: r.get(6)?,
                    path: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows
    };
    for Gone {
        key,
        kind,
        raised,
        raised_at,
        subject,
        agent,
        project,
        path,
    } in gone
    {
        if present.contains(&key) {
            continue;
        }
        tx.execute("DELETE FROM detector_state WHERE key = ?1", [&key])?;
        let Some(ty) = kind
            .as_deref()
            .and_then(|k| DETECTOR_TYPES.iter().find(|t| **t == k))
        else {
            continue;
        };
        if !raised || raised_at == UNANNOUNCED_BASELINE || !wanted.contains(ty) {
            continue;
        }
        let subject = subject.unwrap_or_default();
        let (status, summary) = if *ty == "agent.stale" || *ty == "agent.hung" {
            ("ended", format!("{subject} ended its session"))
        } else if *ty == "process.duplicate" {
            ("cleared", format!("{subject}: the runs finished"))
        } else {
            ("gone", format!("{subject} exited"))
        };
        let r = Reading {
            key: key.clone(),
            ty,
            value: 0.0,
            rule: Rule::new(1.0, 0.0, 0, 0),
            agent,
            project,
            path,
            subject,
            raised: String::new(),
            cleared: String::new(),
        };
        out.push(event(ty, &key, raised_at, status, &summary, &r, now));
    }
    Ok(out)
}

fn event(
    ty: &str,
    key: &str,
    raised_at: i64,
    status: &str,
    summary: &str,
    r: &Reading,
    now: i64,
) -> AlertEvent {
    // Stable for one episode and one crossing, so a repeated sample cannot queue it twice.
    let phase = if status == "raised" {
        "raised"
    } else {
        "cleared"
    };
    let id = sha256_hex(format!("{ty}\n{key}\n{raised_at}\n{phase}").as_bytes());
    AlertEvent {
        event: ty.to_string(),
        event_id: format!("det_{}", &id[..26]),
        ts_ms: now,
        status: Some(status.to_string()),
        agent: r.agent.clone(),
        project: r.project.clone(),
        subject: Some(r.subject.clone()),
        summary: Some(summary.chars().take(300).collect()),
        path: r.path.clone(),
        source: "another".into(),
        ..Default::default()
    }
}
