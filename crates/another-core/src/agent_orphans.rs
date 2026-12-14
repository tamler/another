use std::collections::HashMap;

use rusqlite::{params, Connection, OptionalExtension};

use crate::detectors::HostProbe;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::Result;
use crate::store::{Store, Tx};
use crate::time::fmt_opt;

pub(crate) const HELD_DETAIL_LIMIT: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HeldHoldDetail {
    pub hold_id: String,
    pub project: String,
    pub pattern: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct HeldLeaseDetail {
    pub lease_id: String,
    pub kind: String,
    pub name: String,
    pub expires_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentOrphanState {
    Orphaned,
    Unknown,
}

impl AgentOrphanState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Orphaned => "orphaned",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentHeldItem {
    pub kind: String,
    pub id: String,
    pub summary: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentOrphanFlag {
    pub agent_id: String,
    pub agent: String,
    pub state: AgentOrphanState,
    pub reason: String,
    pub node_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub host: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    /// The platform's opaque process-start token, rendered as text so JSON consumers do not
    /// lose precision on Windows.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub started: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_presence_at: Option<String>,
    pub held_items: Vec<AgentHeldItem>,
}

#[derive(Clone)]
struct AgentRow {
    agent_id: String,
    address: String,
    node_id: String,
    host: Option<String>,
    pid: Option<u32>,
    started: Option<u64>,
    last_presence_at: Option<i64>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProcessState {
    Live,
    Missing,
    Reused,
    Unknown,
}

struct Observation {
    row: AgentRow,
    process: ProcessState,
    reason: &'static str,
    held_items: Vec<AgentHeldItem>,
}

impl Observation {
    fn flag(&self) -> Option<AgentOrphanFlag> {
        if self.held_items.is_empty() {
            return None;
        }
        let state = match self.process {
            ProcessState::Missing | ProcessState::Reused => AgentOrphanState::Orphaned,
            ProcessState::Unknown => AgentOrphanState::Unknown,
            ProcessState::Live => return None,
        };
        Some(AgentOrphanFlag {
            agent_id: self.row.agent_id.clone(),
            agent: self.row.address.clone(),
            state,
            reason: self.reason.into(),
            node_id: self.row.node_id.clone(),
            host: self.row.host.clone(),
            pid: self.row.pid,
            started: self.row.started.map(|value| value.to_string()),
            last_presence_at: fmt_opt(self.row.last_presence_at),
            held_items: self.held_items.clone(),
        })
    }
}

impl Store {
    pub fn agent_orphan_flags(&self) -> Result<Vec<AgentOrphanFlag>> {
        self.read(|conn| current_flags(conn, self.node_id(), self.now()))
    }

    pub fn observe_agent_orphans(&self) -> Result<Vec<AgentOrphanFlag>> {
        self.write(|tx| observe_tx(tx, None))
    }
}

pub(crate) fn clear_if_returned_tx(tx: &Tx<'_>, actor_id: &str) -> Result<()> {
    if !matches!(
        last_event_state(tx, actor_id)?,
        Some(AgentOrphanState::Orphaned)
    ) {
        return Ok(());
    }
    let flags = observe_tx(tx, Some(actor_id))?;
    if flags.iter().any(|flag| flag.agent_id == actor_id) {
        return Ok(());
    }
    Ok(())
}

fn observe_tx(tx: &Tx<'_>, only_agent_id: Option<&str>) -> Result<Vec<AgentOrphanFlag>> {
    let observations = observations(tx, tx.node_id, tx.now, only_agent_id)?;
    let latest = last_event_states(tx, only_agent_id)?;
    for observation in &observations {
        let previous = latest.get(observation.row.agent_id.as_str()).copied();
        let holds = live_hold_details(tx, &observation.row.agent_id, tx.now)?;
        let leases = live_lease_details(tx, &observation.row.agent_id, tx.now)?;
        if let Some(flag) = observation.flag() {
            if flag.state == AgentOrphanState::Orphaned
                && previous != Some(AgentOrphanState::Orphaned)
            {
                tx.emit(
                    "system",
                    "agent.orphaned",
                    json!({
                        "agent_id": flag.agent_id,
                        "node_id": flag.node_id,
                        "hostname": flag.host,
                        "pid": flag.pid,
                        "started": observation.row.started,
                        "liveness": "orphaned",
                        "reason": flag.reason,
                        "held_items": flag.held_items,
                        "holds": bounded_holds(&holds),
                        "holds_more": holds.len().saturating_sub(HELD_DETAIL_LIMIT),
                        "leases": bounded_leases(&leases),
                        "leases_more": leases.len().saturating_sub(HELD_DETAIL_LIMIT),
                        "reported_at": tx.now,
                    }),
                )?;
            }
        } else if observation.process == ProcessState::Live
            && previous == Some(AgentOrphanState::Orphaned)
        {
            tx.emit(
                "system",
                "agent.orphan_cleared",
                json!({
                    "agent_id": observation.row.agent_id,
                    "node_id": observation.row.node_id,
                    "hostname": observation.row.host,
                    "pid": observation.row.pid,
                    "started": observation.row.started,
                    "liveness": "live",
                    "holds": bounded_holds(&holds),
                    "holds_more": holds.len().saturating_sub(HELD_DETAIL_LIMIT),
                    "leases": bounded_leases(&leases),
                    "leases_more": leases.len().saturating_sub(HELD_DETAIL_LIMIT),
                    "reported_at": tx.now,
                }),
            )?;
        }
    }
    Ok(observations
        .into_iter()
        .filter_map(|observation| observation.flag())
        .collect())
}

fn current_flags(conn: &Connection, node_id: &str, now: i64) -> Result<Vec<AgentOrphanFlag>> {
    Ok(observations(conn, node_id, now, None)?
        .into_iter()
        .filter_map(|observation| observation.flag())
        .collect())
}

fn observations(
    conn: &Connection,
    node_id: &str,
    now: i64,
    only_agent_id: Option<&str>,
) -> Result<Vec<Observation>> {
    let hostname = local_hostname();
    let processes = process_table();
    let rows = load_agents(conn, only_agent_id)?;
    rows.into_iter()
        .map(|row| {
            let held_items = held_items(conn, &row.agent_id, now)?;
            let (process, reason) = assess(&row, node_id, hostname.as_deref(), &processes);
            Ok(Observation {
                row,
                process,
                reason,
                held_items,
            })
        })
        .collect()
}

fn load_agents(conn: &Connection, only_agent_id: Option<&str>) -> Result<Vec<AgentRow>> {
    let sql = "SELECT agent_id, coalesce(address, name), node_id,
                      presence_host, presence_pid, presence_started, last_presence_at
         FROM agents
        WHERE (?1 IS NULL OR agent_id = ?1)";
    let mut stmt = conn.prepare(sql)?;
    let rows = stmt.query_map([only_agent_id], |row| {
        Ok(AgentRow {
            agent_id: row.get(0)?,
            address: row.get(1)?,
            node_id: row.get(2)?,
            host: row.get(3)?,
            pid: row.get(4)?,
            started: row.get::<_, Option<i64>>(5)?.map(|value| value as u64),
            last_presence_at: row.get(6)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn live_hold_details(
    conn: &Connection,
    agent_id: &str,
    now: i64,
) -> Result<Vec<HeldHoldDetail>> {
    let mut holds = conn.prepare(
        "SELECT h.hold_id, p.slug, h.pattern, h.expires_at
           FROM holds h
           JOIN projects p ON p.project_id = h.project_id
          WHERE h.agent_id = ?1
            AND h.released_at IS NULL
            AND h.expires_at > ?2
          ORDER BY h.created_at, h.hold_id",
    )?;
    let rows = holds.query_map(params![agent_id, now], |row| {
        Ok(HeldHoldDetail {
            hold_id: row.get(0)?,
            project: row.get(1)?,
            pattern: row.get(2)?,
            expires_at: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

pub(crate) fn live_lease_details(
    conn: &Connection,
    agent_id: &str,
    now: i64,
) -> Result<Vec<HeldLeaseDetail>> {
    let mut leases = conn.prepare(
        "SELECT l.lease_id, r.kind, r.name, l.expires_at
           FROM resource_leases l
           JOIN resources r ON r.resource_id = l.resource_id
          WHERE l.agent_id = ?1
            AND l.released_at IS NULL
            AND l.expires_at > ?2
            AND r.released_at IS NULL
          ORDER BY l.created_at, l.lease_id",
    )?;
    let rows = leases.query_map(params![agent_id, now], |row| {
        Ok(HeldLeaseDetail {
            lease_id: row.get(0)?,
            kind: row.get(1)?,
            name: row.get(2)?,
            expires_at: row.get(3)?,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn held_items(conn: &Connection, agent_id: &str, now: i64) -> Result<Vec<AgentHeldItem>> {
    let mut items = Vec::new();
    items.extend(
        live_hold_details(conn, agent_id, now)?
            .into_iter()
            .map(|hold| AgentHeldItem {
                kind: "hold".into(),
                id: hold.hold_id,
                summary: format!("{}:{}", hold.project, hold.pattern),
            }),
    );
    items.extend(
        live_lease_details(conn, agent_id, now)?
            .into_iter()
            .map(|lease| AgentHeldItem {
                kind: "resource_lease".into(),
                id: lease.lease_id,
                summary: format!("{}:{}", lease.kind, lease.name),
            }),
    );
    Ok(items)
}

fn bounded_holds(holds: &[HeldHoldDetail]) -> Vec<serde_json::Value> {
    holds
        .iter()
        .take(HELD_DETAIL_LIMIT)
        .map(|hold| {
            json!({
                "hold_id": hold.hold_id,
                "project": hold.project,
                "pattern": hold.pattern,
                "expires_at": hold.expires_at,
            })
        })
        .collect()
}

fn bounded_leases(leases: &[HeldLeaseDetail]) -> Vec<serde_json::Value> {
    leases
        .iter()
        .take(HELD_DETAIL_LIMIT)
        .map(|lease| {
            json!({
                "lease_id": lease.lease_id,
                "kind": lease.kind,
                "name": lease.name,
                "expires_at": lease.expires_at,
            })
        })
        .collect()
}

fn assess(
    row: &AgentRow,
    local_node_id: &str,
    local_hostname: Option<&str>,
    processes: &HashMap<u32, u64>,
) -> (ProcessState, &'static str) {
    if row.node_id != local_node_id {
        return (ProcessState::Unknown, "remote");
    }
    let Some(local_hostname) = local_hostname else {
        return (ProcessState::Unknown, "platform_unknown");
    };
    let Some(host) = row.host.as_deref() else {
        return (ProcessState::Unknown, "process_unknown");
    };
    if host != local_hostname {
        return (ProcessState::Unknown, "remote");
    }
    let (Some(pid), Some(started)) = (row.pid, row.started) else {
        return (ProcessState::Unknown, "process_unknown");
    };
    match processes.get(&pid) {
        Some(current) if *current == started => (ProcessState::Live, "live"),
        Some(_) => (ProcessState::Reused, "pid_reused"),
        None => (ProcessState::Missing, "pid_missing"),
    }
}

fn last_event_states(
    conn: &Connection,
    only_agent_id: Option<&str>,
) -> Result<HashMap<String, AgentOrphanState>> {
    let mut stmt = conn.prepare(
        "SELECT json_extract(e.payload, '$.agent_id') AS agent_id, e.kind
           FROM events e
           JOIN (
                SELECT max(seq) AS seq
                  FROM events
                 WHERE kind IN ('agent.orphaned', 'agent.orphan_cleared')
                   AND (?1 IS NULL OR json_extract(payload, '$.agent_id') = ?1)
                 GROUP BY json_extract(payload, '$.agent_id')
           ) latest ON latest.seq = e.seq",
    )?;
    let rows = stmt.query_map([only_agent_id], |row| {
        let agent_id: String = row.get(0)?;
        let kind: String = row.get(1)?;
        let state = if kind == "agent.orphaned" {
            AgentOrphanState::Orphaned
        } else {
            AgentOrphanState::Unknown
        };
        Ok((agent_id, state))
    })?;
    let mut map = HashMap::new();
    for row in rows {
        let (agent_id, state) = row?;
        if state == AgentOrphanState::Orphaned {
            map.insert(agent_id, state);
        } else {
            map.remove(&agent_id);
        }
    }
    Ok(map)
}

fn last_event_state(conn: &Connection, agent_id: &str) -> Result<Option<AgentOrphanState>> {
    let kind: Option<String> = conn
        .query_row(
            "SELECT kind
               FROM events
              WHERE kind IN ('agent.orphaned', 'agent.orphan_cleared')
                AND json_extract(payload, '$.agent_id') = ?1
              ORDER BY seq DESC
              LIMIT 1",
            [agent_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(match kind.as_deref() {
        Some("agent.orphaned") => Some(AgentOrphanState::Orphaned),
        Some(_) => Some(AgentOrphanState::Unknown),
        None => None,
    })
}

fn process_table() -> HashMap<u32, u64> {
    crate::detectors::SystemProbe
        .processes()
        .into_iter()
        .map(|sample| (sample.pid, sample.started))
        .collect()
}

fn local_hostname() -> Option<String> {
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
