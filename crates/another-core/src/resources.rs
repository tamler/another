//! Resource registry: model servers, dev servers, ports, GPUs, containers and long jobs,
//! each with an owner, a purpose, and leases (owner or borrower) that expire unless
//! renewed. "Find before start": agents borrow a running resource instead of spawning a
//! duplicate. A resource whose leases have all lapsed stays listed as an orphan candidate
//! until it is re-adopted, released as stopped, or reaped by a human.

use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::{Duration, Instant};

use crate::error::{Error, Result};
use crate::identity::{address, find_project, resolve_agent, AgentRef};
use crate::mail::touch;
use crate::store::{new_id, Store, Tx};
use crate::time::{fmt_opt, fmt_ts};

pub const DEFAULT_LEASE_TTL_SECONDS: i64 = crate::DEFAULT_TTL_SECONDS;
pub const MIN_LEASE_TTL_SECONDS: i64 = crate::MIN_TTL_SECONDS;
pub const MAX_LEASE_TTL_SECONDS: i64 = crate::MAX_TTL_SECONDS;
/// Most lease ids one `resource.renewed` or `resource.released` event of a heartbeat or a
/// session end lists.
const LEASE_IDS_PER_EVENT: usize = 10_000;
/// Longest resource endpoint accepted, in bytes: room for any real URL.
pub const MAX_RESOURCE_ENDPOINT_BYTES: usize = 2 * 1024;
/// Longest resource purpose accepted, in bytes: one line of prose.
pub const MAX_RESOURCE_PURPOSE_BYTES: usize = 1024;
/// Largest resource metadata accepted, measured as serialized JSON. Metadata is stored,
/// written into the `resource.registered` event and synced to peers, so it stays small.
pub const MAX_RESOURCE_METADATA_BYTES: usize = 64 * 1024;
/// Shared limit on local and foreign liveness checks in one listing.
const RESOURCE_PROBE_BUDGET: Duration = Duration::from_millis(500);
const RESOURCE_PROBE_LIMIT: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResourceKind {
    ModelServer,
    DevServer,
    Port,
    Gpu,
    Container,
    LongJob,
}

impl ResourceKind {
    pub const ALL: [ResourceKind; 6] = [
        ResourceKind::ModelServer,
        ResourceKind::DevServer,
        ResourceKind::Port,
        ResourceKind::Gpu,
        ResourceKind::Container,
        ResourceKind::LongJob,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ResourceKind::ModelServer => "model_server",
            ResourceKind::DevServer => "dev_server",
            ResourceKind::Port => "port",
            ResourceKind::Gpu => "gpu",
            ResourceKind::Container => "container",
            ResourceKind::LongJob => "long_job",
        }
    }
}

impl std::str::FromStr for ResourceKind {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        ResourceKind::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "unknown resource kind {s:?}; expected model_server, dev_server, port, gpu, container or long_job"
                ))
            })
    }
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum LeaseMode {
    /// Only the owner uses it; borrowing is refused.
    Exclusive,
    /// Others may borrow it (reference counted).
    #[default]
    Shared,
}

impl LeaseMode {
    pub fn as_str(self) -> &'static str {
        match self {
            LeaseMode::Exclusive => "exclusive",
            LeaseMode::Shared => "shared",
        }
    }
}

/// Input for [`Store::register_resource`].
#[derive(Debug, Clone)]
pub struct RegisterResource {
    pub agent: String,
    pub kind: ResourceKind,
    /// Identity on this node, e.g. `ollama@11434`, `vite@5173`, `tcp:127.0.0.1:5432`, `metal:0`.
    pub name: String,
    /// How to reach it, e.g. `http://127.0.0.1:11434`.
    pub endpoint: Option<String>,
    /// Listening port, if any (derived from name/endpoint when omitted).
    pub port: Option<u16>,
    /// Process id, if known (needed for orphan matching and reaping).
    pub pid: Option<u32>,
    /// Absolute project path or slug.
    pub project: Option<String>,
    pub purpose: Option<String>,
    pub mode: LeaseMode,
    pub ttl_seconds: Option<i64>,
    /// Free-form details: model, backend (`metal|mlx|cpu|cuda`), estimated_bytes, cmdline, ...
    /// At most 64 KiB as JSON.
    pub metadata: Option<Value>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Lease {
    pub lease_id: String,
    pub agent: String,
    /// `owner` or `borrower`.
    pub role: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ResourceLiveness {
    Alive,
    Dead,
    Unknown,
}

impl ResourceLiveness {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Alive => "alive",
            Self::Dead => "dead",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Resource {
    pub resource_id: String,
    pub node_id: String,
    pub kind: ResourceKind,
    pub name: String,
    pub endpoint: Option<String>,
    pub port: Option<u16>,
    pub pid: Option<u32>,
    #[doc(hidden)]
    #[serde(skip)]
    pub pid_unverified: bool,
    pub project: Option<String>,
    pub purpose: Option<String>,
    pub mode: LeaseMode,
    pub owner: Option<String>,
    /// Live leases (owner and borrowers).
    pub leases: Vec<Lease>,
    pub refcount: u32,
    /// `live` (has a live lease), `lapsed` (no live lease: orphan candidate) or `released`.
    pub status: String,
    /// When the last lease ended, for lapsed resources.
    pub lapsed_since: Option<String>,
    pub metadata: Value,
    pub created_at: String,
    /// Owning node's name, for resources on other nodes (federation).
    pub node: Option<String>,
    /// For resources on other nodes: whether this machine can connect to it.
    pub reachable: Option<bool>,
    /// Observed process or port state for a local live or lapsed resource.
    pub liveness: Option<ResourceLiveness>,
}

impl Resource {
    fn has_liveness_hint(&self) -> bool {
        self.pid.is_some() || self.port.is_some() || self.endpoint.is_some()
    }

    fn same_probe_target(&self, other: &Self) -> bool {
        self.resource_id == other.resource_id
            && self.node_id == other.node_id
            && self.pid == other.pid
            && self.pid_unverified == other.pid_unverified
            && self.port == other.port
            && self.endpoint == other.endpoint
    }
}

#[derive(Debug, Clone, Default)]
pub struct ResourceFilter {
    pub kind: Option<ResourceKind>,
    /// Case-insensitive substring of name, endpoint or purpose.
    pub query: Option<String>,
    pub project: Option<String>,
    /// Include released resources too.
    pub include_released: bool,
    /// Only resources owned by this node (default: include other nodes' resources).
    pub local_only: bool,
}

/// Which resource an operation targets: an id, or `kind` + `name`.
#[derive(Debug, Clone)]
pub enum ResourceRef {
    Id(String),
    Name(ResourceKind, String),
}

impl ResourceRef {
    /// Parse a resource id, or `kind:name` such as `model_server:ollama@11434`.
    pub fn parse(raw: &str) -> Result<ResourceRef> {
        match raw.split_once(':') {
            Some((kind, name)) if kind.parse::<ResourceKind>().is_ok() && !name.is_empty() => {
                Ok(ResourceRef::Name(kind.parse()?, name.to_string()))
            }
            _ => Ok(ResourceRef::Id(raw.to_string())),
        }
    }
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct LeaseOutcome {
    pub resource: Resource,
    /// The caller's lease after the operation (none after a release).
    pub lease: Option<Lease>,
    /// What happened: registered, adopted, borrowed, renewed, released, transferred, stopped.
    pub outcome: String,
}

fn clamp_ttl(ttl: Option<i64>) -> Result<i64> {
    crate::checkout_ttl(ttl)
}

/// The trailing port in `ollama@11434`, `tcp:0.0.0.0:5432` or `http://127.0.0.1:5173/x`.
pub fn derive_port(text: &str) -> Option<u16> {
    let host = text
        .split_once("://")
        .map_or(text, |(_, rest)| rest)
        .split('/')
        .next()
        .unwrap_or_default();
    if host.parse::<std::net::IpAddr>().is_ok() {
        return None;
    }
    host.rsplit([':', '@'])
        .next()
        .filter(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()))
        .and_then(|p| p.parse().ok())
        .filter(|p| *p > 0)
}

/// The resource name rule, for a local registration and for a peer's `resource.registered`
/// (see `federation::foreign_authority`).
pub(crate) fn validate_name(name: &str) -> Result<()> {
    if name.trim().is_empty() || name.len() > 200 {
        return Err(Error::Invalid(
            "resource name must be 1-200 printable characters".into(),
        ));
    }
    crate::queue::no_unsafe("a resource name", name, false)
}

/// A resource's endpoint and purpose are stored, written into `resource.registered` and
/// synced to peers, so both stay small. Shared by a local registration and a peer's event.
pub(crate) fn check_text_sizes(endpoint: Option<&str>, purpose: Option<&str>) -> Result<()> {
    for (field, value, max) in [
        ("endpoint", endpoint, MAX_RESOURCE_ENDPOINT_BYTES),
        ("purpose", purpose, MAX_RESOURCE_PURPOSE_BYTES),
    ] {
        if let Some(len) = value.map(str::len).filter(|len| *len > max) {
            return Err(Error::Invalid(format!(
                "resource {field} is {len} bytes; the limit is {max}"
            )));
        }
    }
    Ok(())
}

/// Resource metadata must be a JSON object of at most [`MAX_RESOURCE_METADATA_BYTES`] as
/// serialized JSON. Local registration and a peer's `resource.registered` both apply it.
pub(crate) fn check_metadata(metadata: &Value) -> Result<()> {
    if !metadata.is_object() {
        return Err(Error::Invalid("metadata must be a JSON object".into()));
    }
    let bytes = metadata.to_string().len();
    if bytes > MAX_RESOURCE_METADATA_BYTES {
        return Err(Error::Invalid(format!(
            "metadata is {bytes} bytes as JSON; the limit is {MAX_RESOURCE_METADATA_BYTES}"
        )));
    }
    Ok(())
}

const RESOURCE_COLUMNS: &str =
    "r.resource_id, r.node_id, r.kind, r.name, r.endpoint, r.port, r.pid,
    p.slug, r.purpose, r.mode, r.metadata, r.created_at, r.released_at, r.lapsed_at,
    (SELECT CASE WHEN n.is_local = 1 THEN NULL ELSE n.display_name END
     FROM nodes n WHERE n.node_id = r.node_id), r.pid_unverified";

struct Row0 {
    resource: Resource,
    released: bool,
    lapsed_at: Option<i64>,
}

fn resource_from_row(r: &Row<'_>) -> rusqlite::Result<Row0> {
    let kind: String = r.get(2)?;
    let mode: String = r.get(9)?;
    let metadata: String = r.get(10)?;
    let released_at: Option<i64> = r.get(12)?;
    let lapsed_at: Option<i64> = r.get(13)?;
    Ok(Row0 {
        resource: Resource {
            resource_id: r.get(0)?,
            node_id: r.get(1)?,
            kind: kind.parse().unwrap_or(ResourceKind::LongJob),
            name: r.get(3)?,
            endpoint: r.get(4)?,
            // A peer's event can carry any integer here (a local registration cannot). One
            // that does not fit is shown as absent instead of failing every listing.
            port: r
                .get::<_, Option<i64>>(5)?
                .and_then(|v| u16::try_from(v).ok()),
            pid: r
                .get::<_, Option<i64>>(6)?
                .and_then(|v| u32::try_from(v).ok()),
            pid_unverified: r.get(15)?,
            project: r.get(7)?,
            purpose: r.get(8)?,
            mode: if mode == "exclusive" {
                LeaseMode::Exclusive
            } else {
                LeaseMode::Shared
            },
            owner: None,
            leases: Vec::new(),
            refcount: 0,
            status: String::new(),
            lapsed_since: None,
            metadata: serde_json::from_str(&metadata).unwrap_or(Value::Null),
            created_at: fmt_ts(r.get(11)?),
            node: r.get(14)?,
            reachable: None,
            liveness: None,
        },
        released: released_at.is_some(),
        lapsed_at,
    })
}

fn live_leases(
    conn: &Connection,
    resource_id: &str,
    now: i64,
    observe_expiry: bool,
) -> Result<Vec<(String, String, String, Lease)>> {
    let mut stmt = conn.prepare(
        "SELECT l.lease_id, l.agent_id, a.address, NULL, l.role, l.expires_at
         FROM resource_leases l
         JOIN agents a ON a.agent_id = l.agent_id
         LEFT JOIN projects p ON p.project_id = a.project_id
         WHERE l.resource_id = ?1 AND l.released_at IS NULL
           AND (l.expires_at > ?2 OR (NOT ?3 AND
                l.node_id = (SELECT node_id FROM nodes WHERE is_local = 1)))
         ORDER BY CASE l.role WHEN 'owner' THEN 0 ELSE 1 END, l.created_at, l.rowid",
    )?;
    let rows = stmt.query_map(params![resource_id, now, observe_expiry], |r| {
        let lease_id: String = r.get(0)?;
        let agent_id: String = r.get(1)?;
        let addr = address(
            &r.get::<_, String>(2)?,
            r.get::<_, Option<String>>(3)?.as_deref(),
        );
        let role: String = r.get(4)?;
        Ok((
            lease_id.clone(),
            agent_id,
            role.clone(),
            Lease {
                lease_id,
                agent: addr,
                role,
                expires_at: fmt_ts(r.get(5)?),
            },
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

fn hydrate(conn: &Connection, row: Row0, now: i64, observe_expiry: bool) -> Result<Resource> {
    let mut res = row.resource;
    let mut leases = live_leases(conn, &res.resource_id, now, observe_expiry)?;
    // Show the same owner the local expiry sweep would promote.
    if let Some((_, _, role, lease)) = leases.first_mut() {
        if observe_expiry && res.node.is_none() && role != "owner" {
            *role = "owner".into();
            lease.role.clone_from(role);
        }
    }
    res.owner = leases
        .iter()
        .find(|(_, _, role, _)| role == "owner")
        .map(|(_, _, _, l)| l.agent.clone());
    res.refcount = leases.len() as u32;
    res.leases = leases.into_iter().map(|(_, _, _, l)| l).collect();
    res.status = if row.released {
        "released"
    } else if res.refcount > 0 {
        "live"
    } else {
        "lapsed"
    }
    .to_string();
    res.lapsed_since = if res.status == "lapsed" {
        let mut lapse = row.lapsed_at;
        if lapse.is_none() && observe_expiry && res.node.is_none() {
            lapse = latest_resource_lease_end(conn, &res.resource_id)?;
        }
        fmt_opt(lapse)
    } else {
        None
    };
    Ok(res)
}

// Once the last lease is gone, use its actual end to start the reap grace period.
// A projected row may only have been marked released when a later write noticed expiry.
fn latest_resource_lease_end(conn: &Connection, resource_id: &str) -> Result<Option<i64>> {
    Ok(conn.query_row(
        "SELECT max(min(coalesce(l.expires_at, r.expires_at),
                        coalesce(l.released_at, r.released_at, l.expires_at, r.expires_at)))
         FROM resource_leases r
         LEFT JOIN lease_projections p ON p.projection_id = r.lease_id
         LEFT JOIN right_leases l ON l.lease_id = p.lease_id
         WHERE r.resource_id = ?1",
        [resource_id],
        |r| r.get(0),
    )?)
}

fn load_resource(conn: &Connection, resource_id: &str) -> Result<Row0> {
    conn.query_row(
        &format!(
            "SELECT {RESOURCE_COLUMNS} FROM resources r
                 LEFT JOIN projects p ON p.project_id = r.project_id WHERE r.resource_id = ?1"
        ),
        [resource_id],
        resource_from_row,
    )
    .optional()?
    .ok_or_else(|| Error::NotFound(format!("unknown resource {resource_id:?}")))
}

fn get_resource(conn: &Connection, resource_id: &str, now: i64) -> Result<Resource> {
    hydrate(conn, load_resource(conn, resource_id)?, now, false)
}

/// Resolve a reference to a resource id that is not released.
fn resolve(conn: &Connection, node_id: &str, target: &ResourceRef) -> Result<String> {
    let found: Option<String> = match target {
        ResourceRef::Id(id) => conn
            .query_row(
                "SELECT resource_id FROM resources WHERE resource_id = ?1 AND released_at IS NULL",
                [id],
                |r| r.get(0),
            )
            .optional()?,
        ResourceRef::Name(kind, name) => conn
            .query_row(
                "SELECT resource_id FROM resources
                 WHERE node_id = ?1 AND kind = ?2 AND name = ?3 AND released_at IS NULL",
                params![node_id, kind.as_str(), name],
                |r| r.get(0),
            )
            .optional()?,
    };
    found.ok_or_else(|| {
        let what = match target {
            ResourceRef::Id(id) => id.clone(),
            ResourceRef::Name(k, n) => format!("{}:{n}", k.as_str()),
        };
        Error::NotFound(format!("no registered resource {what:?}"))
    })
}

fn add_lease(
    tx: &Tx<'_>,
    lease_id: &str,
    resource_id: &str,
    agent: &AgentRef,
    role: &str,
    ttl: i64,
) -> Result<()> {
    let key = if role == "owner" {
        format!("owner:{resource_id}")
    } else {
        format!("borrow:{resource_id}:{}", agent.id)
    };
    crate::actor_leases::projection_checkout(
        tx,
        &agent.id,
        crate::SubjectKind::Resource,
        &key,
        ttl,
        lease_id,
    )?;
    tx.execute(
        "INSERT INTO resource_leases (lease_id, resource_id, node_id, agent_id, role, ttl_seconds,
           created_at, renewed_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7, ?8)",
        params![
            lease_id,
            resource_id,
            tx.node_id,
            agent.id,
            role,
            ttl,
            tx.now,
            tx.now + ttl * 1000
        ],
    )?;
    tx.execute(
        "UPDATE resources SET lapsed_at = NULL WHERE resource_id = ?1",
        [resource_id],
    )?;
    Ok(())
}

fn resource_node(tx: &Tx<'_>, resource_id: &str) -> Result<String> {
    Ok(tx.query_row(
        "SELECT node_id FROM resources WHERE resource_id = ?1",
        [resource_id],
        |r| r.get(0),
    )?)
}

/// Other nodes owning the resources behind these leases (so they hear about renewals).
fn foreign_nodes_for(tx: &Tx<'_>, lease_ids: &[&String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    for id in lease_ids {
        let node: Option<String> = tx
            .query_row(
                "SELECT r.node_id FROM resource_leases l
                 JOIN resources r ON r.resource_id = l.resource_id WHERE l.lease_id = ?1",
                [id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(n) = node.filter(|n| n != tx.node_id) {
            if !out.contains(&n) {
                out.push(n);
            }
        }
    }
    Ok(out)
}

/// After leases end: promote the oldest borrower if the owner is gone, and stamp
/// `lapsed_at` when nothing is left.
fn settle(tx: &Tx<'_>, resource_id: &str, actor: &str) -> Result<Option<String>> {
    if resource_node(tx, resource_id)? != tx.node_id {
        // Ownership of another node's resource is decided there.
        return Ok(None);
    }
    let leases = live_leases(tx, resource_id, tx.now, false)?;
    if leases.is_empty() {
        let when = latest_resource_lease_end(tx, resource_id)?.unwrap_or(tx.now);
        tx.execute(
            "UPDATE resources SET lapsed_at = coalesce(lapsed_at, ?2) WHERE resource_id = ?1",
            params![resource_id, when],
        )?;
        return Ok(None);
    }
    if leases.iter().any(|(_, _, role, _)| role == "owner") {
        return Ok(None);
    }
    let (lease_id, agent_id, _, lease) = &leases[0];
    tx.emit(
        actor,
        "resource.transferred",
        json!({ "resource_id": resource_id, "lease_id": lease_id, "owner_id": agent_id }),
    )?;
    tx.execute(
        "UPDATE resource_leases SET role = 'owner' WHERE lease_id = ?1",
        [lease_id],
    )?;
    Ok(Some(lease.agent.clone()))
}

/// Settle resources with an ended projected lease. A lapsed resource is skipped: settle
/// would find no live lease and change nothing, and a new lease clears `lapsed_at`, so
/// the work is bounded by resources still in use, not by ended history.
pub(crate) fn settle_contract_projections(tx: &Tx<'_>) -> Result<()> {
    let mut stmt = tx.prepare("SELECT DISTINCT res.resource_id FROM resources res JOIN resource_leases r ON r.resource_id = res.resource_id JOIN lease_projections p ON p.projection_id = r.lease_id JOIN right_leases l ON l.lease_id = p.lease_id WHERE res.lapsed_at IS NULL AND (l.released_at IS NOT NULL OR l.expires_at <= ?1)")?;
    let ids = stmt
        .query_map([tx.now], |r| r.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        settle(tx, &id, "system")?;
    }
    Ok(())
}

fn my_lease(tx: &Tx<'_>, resource_id: &str, agent_id: &str) -> Result<Option<(String, String)>> {
    Ok(tx
        .query_row(
            "SELECT lease_id, role FROM resource_leases
             WHERE resource_id = ?1 AND agent_id = ?2 AND released_at IS NULL",
            params![resource_id, agent_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?)
}

fn outcome(tx: &Tx<'_>, resource_id: &str, agent_id: &str, what: &str) -> Result<LeaseOutcome> {
    let resource = get_resource(tx, resource_id, tx.now)?;
    let lease = match my_lease(tx, resource_id, agent_id)? {
        Some((lease_id, _)) => resource
            .leases
            .iter()
            .find(|l| l.lease_id == lease_id)
            .cloned(),
        None => None,
    };
    Ok(LeaseOutcome {
        resource,
        lease,
        outcome: what.to_string(),
    })
}

/// Expire lapsed leases: this node's own, and other nodes' leases on this node's resources.
/// Returns how many expired.
///
/// A foreign lease on a local resource was bounded by this node's clock when it arrived, but
/// the borrow event is relayed unchanged, and a node that receives it later bounds it by its
/// own, later clock. Publishing the expiry decided here, as the resource's owner, ends the
/// lease on every node that replays the history, whenever it does. The lease's node is
/// named in `resource_nodes` so it receives the event even without `read_feed`.
pub(crate) fn expire_leases_tx(tx: &Tx<'_>) -> Result<usize> {
    let mut stmt = tx.prepare(
        "SELECT l.lease_id, l.resource_id, l.agent_id, l.node_id
         FROM resource_leases l
         WHERE l.released_at IS NULL AND l.expires_at <= ?2
           AND (l.node_id = ?1 OR EXISTS (SELECT 1 FROM resources r
                WHERE r.resource_id = l.resource_id AND r.node_id = ?1))",
    )?;
    let expired = stmt
        .query_map(params![tx.node_id, tx.now], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (lease_id, resource_id, agent_id, lease_node) in &expired {
        let mut payload =
            json!({ "lease_id": lease_id, "resource_id": resource_id, "agent_id": agent_id });
        if *lease_node != tx.node_id {
            payload["resource_nodes"] = json!([lease_node]);
        }
        tx.emit("system", "resource.lease_expired", payload)?;
        tx.execute(
            "UPDATE resource_leases SET released_at = expires_at, release_reason = 'expired'
             WHERE lease_id = ?1",
            [lease_id],
        )?;
        settle(tx, resource_id, "system")?;
    }
    Ok(expired.len())
}

/// End every live lease `node` holds on this node's own resources, and settle each
/// resource. Used when a peer is revoked: it can no longer end its leases here, and
/// `settle` would otherwise promote one of them to owner. This node owns the resources, so
/// other nodes accept its `resource.released` for those leases. Returns how many ended.
pub(crate) fn release_node_leases_tx(tx: &Tx<'_>, node: &str, reason: &str) -> Result<usize> {
    let mut stmt = tx.prepare(
        "SELECT l.lease_id, l.resource_id FROM resource_leases l
         JOIN resources r ON r.resource_id = l.resource_id
         WHERE l.node_id = ?1 AND r.node_id = ?2 AND l.released_at IS NULL",
    )?;
    let leases = stmt
        .query_map(params![node, tx.node_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if leases.is_empty() {
        return Ok(0);
    }
    let ids: Vec<&String> = leases.iter().map(|(id, _)| id).collect();
    tx.emit(
        "system",
        "resource.released",
        json!({ "lease_ids": ids, "reason": reason, "lease_node": node }),
    )?;
    for (lease_id, resource_id) in &leases {
        tx.execute(
            "UPDATE resource_leases SET released_at = ?2, release_reason = ?3 WHERE lease_id = ?1",
            params![lease_id, tx.now, reason],
        )?;
        settle(tx, resource_id, "system")?;
    }
    Ok(leases.len())
}

/// Renew (or release, at session end) every live lease an agent holds.
pub(crate) fn session_leases_tx(
    tx: &Tx<'_>,
    agent: &AgentRef,
    release: bool,
    scope: Option<&crate::tokens::TokenScope>,
) -> Result<u32> {
    let mut stmt = tx.prepare(
        "SELECT l.lease_id, l.resource_id, l.ttl_seconds, r.project_id
         FROM resource_leases l JOIN resources r ON r.resource_id = l.resource_id
         WHERE l.agent_id = ?1 AND l.released_at IS NULL",
    )?;
    let all = stmt
        .query_map([&agent.id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, Option<String>>(3)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    // A remote caller touches only leases on resources in its projects; a resource with no
    // project is reachable by any token (as `resource_borrow` already allows).
    let mut leases = Vec::new();
    for (lease_id, rid, ttl, project) in all {
        let ok = match (scope, &project) {
            (Some(s), Some(p)) => crate::tokens::scope_allows_project(tx, s, p)?,
            _ => true,
        };
        if ok {
            leases.push((lease_id, rid, ttl));
        }
    }
    if leases.is_empty() {
        return Ok(0);
    }
    // One event lists at most `LEASE_IDS_PER_EVENT` leases, so a heartbeat or a session end
    // cannot meet the size limit for one event (D99); readers take the ids event by event.
    for chunk in leases.chunks(LEASE_IDS_PER_EVENT) {
        let ids: Vec<&String> = chunk.iter().map(|(id, _, _)| id).collect();
        let nodes = foreign_nodes_for(tx, &ids)?;
        let payload = if release {
            json!({ "lease_ids": ids, "reason": "session_end", "resource_nodes": nodes })
        } else {
            json!({ "lease_ids": ids, "resource_nodes": nodes })
        };
        let kind = if release {
            "resource.released"
        } else {
            "resource.renewed"
        };
        tx.emit(&agent.address, kind, payload)?;
    }
    if release {
        for (lease_id, resource_id, _) in &leases {
            tx.execute(
                "UPDATE resource_leases SET released_at = ?2, release_reason = 'session_end'
                 WHERE lease_id = ?1",
                params![lease_id, tx.now],
            )?;
            settle(tx, resource_id, &agent.address)?;
        }
    } else {
        for (lease_id, _, ttl) in &leases {
            tx.execute(
                "UPDATE resource_leases SET renewed_at = ?2, expires_at = ?2 + ?3 * 1000
                 WHERE lease_id = ?1",
                params![lease_id, tx.now, ttl],
            )?;
        }
    }
    Ok(leases.len() as u32)
}

fn probe_resources(
    resources: &mut [Resource],
    mut local_probe: impl FnMut(&Resource, Instant) -> ResourceLiveness,
    mut foreign_probe: impl FnMut(Option<&str>, Option<u16>, Duration) -> bool,
) {
    let deadline = Instant::now() + RESOURCE_PROBE_BUDGET;
    let mut probed = 0;
    for resource in resources {
        if resource.status == "released" {
            continue;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        let can_probe = probed < RESOURCE_PROBE_LIMIT && !remaining.is_zero();
        if resource.node.is_none() {
            resource.liveness = Some(
                if can_probe && crate::resource_liveness::can_probe(resource) {
                    probed += 1;
                    local_probe(resource, deadline)
                } else {
                    ResourceLiveness::Unknown
                },
            );
        } else if resource.status == "live" {
            let has_target = can_probe
                && resource.endpoint.as_deref().is_some_and(|endpoint| {
                    crate::federation::resource_socket_addr(endpoint, resource.port)
                        .is_some_and(|addr| addr.port() != 0)
                });
            resource.reachable = Some(if has_target {
                probed += 1;
                foreign_probe(
                    resource.endpoint.as_deref(),
                    resource.port,
                    remaining.min(crate::resource_liveness::PROBE_TIMEOUT),
                )
            } else {
                false
            });
        }
    }
}

fn check_adoption(candidate: Option<&Resource>, current: &Resource) -> Result<ResourceLiveness> {
    use ResourceLiveness::{Alive, Dead, Unknown};

    let Some(liveness) = candidate
        .filter(|candidate| candidate.same_probe_target(current))
        .and_then(|candidate| candidate.liveness)
    else {
        return Err(Error::Conflict(
            "resource changed while checking liveness; try again".into(),
        ));
    };
    match liveness {
        Alive => Ok(Alive),
        Unknown if !current.has_liveness_hint() => Ok(Unknown),
        Dead => Err(Error::Conflict(
            "the server is not running; start a new one and register it".into(),
        )),
        Unknown => Err(Error::Conflict(
            "could not tell if the server is running; start a new one and register it".into(),
        )),
    }
}

impl Store {
    /// Register a running resource and take the owner lease. If a resource with the same
    /// kind and name is already registered, this fails with `conflict` while it has live
    /// leases. A lapsed name can be reused with a supplied location or when the existing
    /// record passes the adoption check.
    pub fn register_resource(&self, input: RegisterResource) -> Result<LeaseOutcome> {
        validate_name(&input.name)?;
        check_text_sizes(input.endpoint.as_deref(), input.purpose.as_deref())?;
        for (what, text) in [
            ("a resource endpoint", &input.endpoint),
            ("a resource purpose", &input.purpose),
        ] {
            if let Some(text) = text {
                crate::queue::no_unsafe(what, text, false)?;
            }
        }
        let ttl = clamp_ttl(input.ttl_seconds)?;
        let metadata = input
            .metadata
            .clone()
            .unwrap_or(Value::Object(Default::default()));
        check_metadata(&metadata)?;
        let target = ResourceRef::Name(input.kind, input.name.clone());
        let supplies_location =
            input.pid.is_some() || input.port.is_some() || input.endpoint.is_some();
        // A registration with fresh coordinates is the caller's declaration that it
        // started a replacement. A bare registration would reuse the old coordinates.
        let candidate = if supplies_location {
            None
        } else {
            let mut candidate = self.read(|conn| match resolve(conn, self.node_id(), &target) {
                Ok(id) => {
                    let now = self.now();
                    let resource = hydrate(conn, load_resource(conn, &id)?, now, true)?;
                    let mut has_live_lease = resource.refcount > 0;
                    // Guarded admission discards legacy leases, so only an actor lease
                    // can rule out adoption for that caller.
                    if has_live_lease && matches!(self.caller(), crate::store::Caller::Actor(_)) {
                        has_live_lease = conn.query_row(
                            "SELECT EXISTS(SELECT 1 FROM resource_leases l
                             JOIN contract_actors a ON a.actor_id = l.agent_id
                             WHERE l.resource_id = ?1 AND l.released_at IS NULL
                               AND l.expires_at > ?2)",
                            params![id, now],
                            |row| row.get(0),
                        )?;
                    }
                    Ok((!has_live_lease).then_some(resource))
                }
                Err(Error::NotFound(_)) => Ok(None),
                Err(err) => Err(err),
            })?;
            if let Some(resource) = candidate.as_mut() {
                resource.liveness = Some(crate::resource_liveness::probe(
                    resource,
                    Instant::now() + crate::resource_liveness::PROBE_TIMEOUT,
                ));
            }
            candidate
        };
        self.write(|tx| {
            crate::holds::sweep_tx(tx)?;
            let me = crate::identity::resolve_acting_agent(tx, tx.node_id, &input.agent)?;
            let project_id = match &input.project {
                Some(p) => Some(find_project(tx, tx.node_id, p)?.project_id),
                None => None,
            };
            let port = input
                .port
                .or_else(|| input.endpoint.as_deref().and_then(derive_port))
                .or_else(|| derive_port(&input.name));
            let lease_id = new_id();
            if let Ok(existing) = resolve(tx, tx.node_id, &target) {
                crate::actor_leases::prepare_business_subject(tx, &me.id, crate::SubjectKind::Resource, &existing)?;
                let current = get_resource(tx, &existing, tx.now)?;
                if current.refcount > 0 {
                    return Err(Error::Conflict(format!(
                        "{}:{} is already registered (resource {}, owner {}); borrow it instead",
                        input.kind.as_str(),
                        input.name,
                        existing,
                        current.owner.as_deref().unwrap_or("none")
                    )));
                }
                let liveness = if supplies_location {
                    None
                } else {
                    Some(check_adoption(candidate.as_ref(), &current)?)
                };
                tx.emit(
                    &me.address,
                    "resource.adopted",
                    json!({
                        "resource_id": existing,
                        "kind": input.kind.as_str(),
                        "name": input.name,
                        "lease_id": lease_id,
                        "agent_id": me.id,
                        "ttl_seconds": ttl,
                    }),
                )?;
                tx.execute(
                    "UPDATE resources SET endpoint = coalesce(?2, endpoint), port = coalesce(?3, port),
                       pid = coalesce(?4, pid),
                       pid_unverified = CASE WHEN ?4 IS NULL THEN pid_unverified ELSE 0 END,
                       purpose = coalesce(?5, purpose), mode = ?6,
                       project_id = coalesce(?7, project_id)
                     WHERE resource_id = ?1",
                    params![
                        existing,
                        input.endpoint,
                        port,
                        input.pid,
                        input.purpose,
                        input.mode.as_str(),
                        project_id
                    ],
                )?;
                add_lease(tx, &lease_id, &existing, &me, "owner", ttl)?;
                touch(tx, &me.id)?;
                let mut adopted = outcome(tx, &existing, &me.id, "adopted")?;
                adopted.resource.liveness = liveness;
                return Ok(adopted);
            }
            let resource_id = new_id();
            let event_id = tx.emit(
                &me.address,
                "resource.registered",
                json!({
                    "resource_id": resource_id,
                    "kind": input.kind.as_str(),
                    "name": input.name,
                    "endpoint": input.endpoint,
                    "port": port,
                    "pid": input.pid,
                    "project_id": project_id,
                    "purpose": input.purpose,
                    "mode": input.mode.as_str(),
                    "ttl_seconds": ttl,
                    "metadata": metadata,
                    "lease_id": lease_id,
                    "owner_id": me.id,
                }),
            )?;
            tx.execute(
                "INSERT INTO resources (resource_id, node_id, kind, name, endpoint, port, pid,
                   project_id, purpose, mode, metadata, created_at, event_id)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
                params![
                    resource_id,
                    tx.node_id,
                    input.kind.as_str(),
                    input.name,
                    input.endpoint,
                    port,
                    input.pid,
                    project_id,
                    input.purpose,
                    input.mode.as_str(),
                    metadata.to_string(),
                    tx.now,
                    event_id
                ],
            )?;
            add_lease(tx, &lease_id, &resource_id, &me, "owner", ttl)?;
            touch(tx, &me.id)?;
            outcome(tx, &resource_id, &me.id, "registered")
        })
    }

    /// Find registered resources (live and lapsed by default), newest first.
    /// List resources and observe expiry and liveness without updating the registry.
    pub fn find_resources(&self, filter: ResourceFilter) -> Result<Vec<Resource>> {
        self.list_resources(filter, true)
    }

    /// The last recorded lease state, with no network probes, for `another doctor`.
    /// This node's lease that ran
    /// out by the clock still counts until a sweep expires it, so its resource reads as
    /// `live` here; another node's counts only until its expiry, and a resource it leaves
    /// with no lease reads as `lapsed` with no `lapsed_since` until a sweep records that.
    pub fn resources_unswept(&self, filter: ResourceFilter) -> Result<Vec<Resource>> {
        self.list_resources(filter, false)
    }

    fn list_resources(&self, filter: ResourceFilter, probe: bool) -> Result<Vec<Resource>> {
        let now = self.now();
        let mut resources: Vec<Resource> = self.read(|conn| {
            let project_id = match &filter.project {
                Some(p) => Some(find_project(conn, self.node_id(), p)?.project_id),
                None => None,
            };
            let mut stmt = conn.prepare(&format!(
                "SELECT {RESOURCE_COLUMNS} FROM resources r
                 LEFT JOIN projects p ON p.project_id = r.project_id
                 WHERE (r.node_id = ?1 OR NOT ?6) AND (?2 IS NULL OR r.kind = ?2)
                   AND (?3 IS NULL OR r.project_id = ?3)
                   AND (?4 OR r.released_at IS NULL)
                   AND (?5 IS NULL OR instr(lower(r.name || ' ' || ifnull(r.endpoint, '') || ' ' ||
                        ifnull(r.purpose, '')), lower(?5)) > 0)
                 ORDER BY r.created_at DESC, r.resource_id DESC"
            ))?;
            let rows = stmt
                .query_map(
                    params![
                        self.node_id(),
                        filter.kind.map(|k| k.as_str()),
                        project_id,
                        filter.include_released,
                        filter.query,
                        filter.local_only
                    ],
                    resource_from_row,
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .map(|r| hydrate(conn, r, now, probe))
                .collect()
        })?;
        if probe {
            probe_resources(
                &mut resources,
                crate::resource_liveness::probe,
                crate::federation::reachable_with_timeout,
            );
        }
        Ok(resources)
    }

    pub fn resource(&self, target: &ResourceRef) -> Result<Resource> {
        let now = self.now();
        self.read(|conn| {
            let id = match target {
                ResourceRef::Id(id) => id.clone(),
                other => resolve(conn, self.node_id(), other)?,
            };
            hydrate(conn, load_resource(conn, &id)?, now, true)
        })
    }

    /// Take a shared-use lease. Exclusive resources refuse other agents. Borrowing a lapsed
    /// local resource adopts it when it is alive or no PID or endpoint is recorded.
    /// Borrowing again renews an unguarded lease.
    pub fn borrow_resource(
        &self,
        agent: &str,
        target: &ResourceRef,
        ttl_seconds: Option<i64>,
    ) -> Result<LeaseOutcome> {
        self.borrow_resource_with_probe(agent, target, ttl_seconds, crate::federation::reachable)
    }

    fn borrow_resource_with_probe(
        &self,
        agent: &str,
        target: &ResourceRef,
        ttl_seconds: Option<i64>,
        probe: impl FnOnce(Option<&str>, Option<u16>) -> bool,
    ) -> Result<LeaseOutcome> {
        let ttl = clamp_ttl(ttl_seconds)?;
        // Reachability is external I/O. Read the candidate first, probe without the
        // SQLite write transaction/connection mutex, then revalidate its endpoint and
        // ownership inside the transaction before committing the lease.
        let mut candidate = self.read(|conn| {
            // An actor handle is authenticated inside the write below; a name lookup
            // here would refuse it and is not authority anyway.
            if !matches!(self.caller(), crate::store::Caller::Actor(_)) {
                resolve_agent(conn, self.node_id(), agent)?;
            }
            let rid = resolve(conn, self.node_id(), target)?;
            hydrate(conn, load_resource(conn, &rid)?, self.now(), true)
        })?;
        let candidate_node = candidate.node_id.clone();
        let candidate_endpoint = candidate.endpoint.clone();
        let candidate_port = candidate.port;
        let reachable = (candidate_node != self.node_id())
            .then(|| probe(candidate_endpoint.as_deref(), candidate_port));
        // The sweep or guarded actor admission may end the last lease in the write
        // below, even when the stored status still reports an owner.
        if candidate_node == self.node_id()
            && (candidate.refcount == 0 || matches!(self.caller(), crate::store::Caller::Actor(_)))
        {
            candidate.liveness = Some(crate::resource_liveness::probe(
                &candidate,
                Instant::now() + crate::resource_liveness::PROBE_TIMEOUT,
            ));
        }
        self.write(|tx| {
            crate::holds::sweep_tx(tx)?;
            let me = crate::identity::resolve_acting_agent(tx, tx.node_id, agent)?;
            let rid = resolve(tx, tx.node_id, target)?;
            crate::actor_leases::prepare_business_subject(tx, &me.id, crate::SubjectKind::Resource, &rid)?;
            let owner_node = resource_node(tx, &rid)?;
            let foreign = owner_node != tx.node_id;
            let node_field = foreign.then(|| owner_node.clone());
            let current = get_resource(tx, &rid, tx.now)?;
            if foreign
                && (candidate_node != owner_node
                    || candidate_endpoint != current.endpoint
                    || candidate_port != current.port)
            {
                return Err(Error::Conflict(
                    "resource endpoint changed while checking reachability; try borrowing again"
                        .into(),
                ));
            }
            if let Some((lease_id, _)) = my_lease(tx, &rid, &me.id)? {
                if tx.query_row("SELECT 1 FROM contract_actors WHERE actor_id = ?1", [&me.id], |_| Ok(())).optional()?.is_some() {
                    return outcome(tx, &rid, &me.id, "unchanged");
                }
                tx.emit(
                    &me.address,
                    "resource.renewed",
                    json!({
                        "resource_id": rid,
                        "lease_ids": [lease_id],
                        "ttl_seconds": ttl,
                        "resource_node": node_field,
                    }),
                )?;
                tx.execute(
                    "UPDATE resource_leases SET ttl_seconds = ?2, renewed_at = ?3,
                       expires_at = ?3 + ?2 * 1000 WHERE lease_id = ?1",
                    params![lease_id, ttl, tx.now],
                )?;
                touch(tx, &me.id)?;
                return outcome(tx, &rid, &me.id, "renewed");
            }
            if foreign {
                crate::federation::allowed_towards(
                    tx,
                    &owner_node,
                    crate::federation::Perm::BorrowResource,
                )?;
                let node = current.node.clone().unwrap_or_else(|| owner_node.clone());
                if current.refcount == 0 {
                    return Err(Error::Conflict(format!(
                        "{} {} on node {node} has no live owner; it can only be adopted there",
                        current.kind.as_str(),
                        current.name
                    )));
                }
                if !reachable.unwrap_or(false) {
                    return Err(Error::Conflict(format!(
                        "{} {} on node {node} is not reachable from this machine",
                        current.kind.as_str(),
                        current.name
                    )));
                }
            } else if current.refcount == 0 {
                let liveness = check_adoption(Some(&candidate), &current)?;
                let lease_id = new_id();
                tx.emit(
                    &me.address,
                    "resource.adopted",
                    json!({ "resource_id": rid, "lease_id": lease_id, "agent_id": me.id, "ttl_seconds": ttl }),
                )?;
                add_lease(tx, &lease_id, &rid, &me, "owner", ttl)?;
                touch(tx, &me.id)?;
                let mut adopted = outcome(tx, &rid, &me.id, "adopted")?;
                adopted.resource.liveness = Some(liveness);
                return Ok(adopted);
            }
            if current.mode == LeaseMode::Exclusive {
                return Err(Error::Conflict(format!(
                    "{} {} is exclusive to {}",
                    current.kind.as_str(),
                    current.name,
                    current.owner.as_deref().unwrap_or("its owner")
                )));
            }
            let lease_id = new_id();
            tx.emit(
                &me.address,
                "resource.borrowed",
                json!({
                    "resource_id": rid,
                    "lease_id": lease_id,
                    "agent_id": me.id,
                    "ttl_seconds": ttl,
                    "resource_node": node_field,
                }),
            )?;
            add_lease(tx, &lease_id, &rid, &me, "borrower", ttl)?;
            touch(tx, &me.id)?;
            outcome(tx, &rid, &me.id, "borrowed")
        })
    }

    /// Drop the caller's lease. If the owner leaves while others borrow, the oldest borrower
    /// becomes owner. With `stopped`, the owner declares the resource gone: it is marked
    /// released and every lease ends.
    pub fn release_resource(
        &self,
        agent: &str,
        target: &ResourceRef,
        stopped: bool,
    ) -> Result<LeaseOutcome> {
        self.release_resource_with_lease(agent, target, stopped, None)
    }

    pub fn release_resource_with_lease(
        &self,
        agent: &str,
        target: &ResourceRef,
        stopped: bool,
        expected: Option<&crate::LeaseRef>,
    ) -> Result<LeaseOutcome> {
        self.write(|tx| {
            crate::holds::sweep_tx(tx)?;
            let me = crate::identity::resolve_acting_agent(tx, tx.node_id, agent)?;
            let rid = resolve(tx, tx.node_id, target)?;
            let mine = my_lease(tx, &rid, &me.id)?;
            if let Some((lease, _)) = &mine {
                crate::actor_leases::validate_projection(tx, &me.id, lease, expected)?;
            }
            let current = get_resource(tx, &rid, tx.now)?;
            let owner_node = resource_node(tx, &rid)?;
            let node_field = (owner_node != tx.node_id).then(|| owner_node.clone());
            if stopped && node_field.is_some() {
                return Err(Error::Forbidden(format!(
                    "{} belongs to node {}; only that node can mark it stopped",
                    current.name,
                    current.node.as_deref().unwrap_or(&owner_node)
                )));
            }
            if stopped {
                let owner_ok =
                    mine.as_ref().is_some_and(|(_, role)| role == "owner") || current.refcount == 0;
                if !owner_ok {
                    return Err(Error::Forbidden(format!(
                        "only the owner ({}) can mark {} stopped",
                        current.owner.as_deref().unwrap_or("none"),
                        current.name
                    )));
                }
                tx.emit(
                    &me.address,
                    "resource.stopped",
                    json!({ "resource_id": rid }),
                )?;
                tx.execute(
                    "UPDATE resource_leases SET released_at = ?2, release_reason = 'stopped'
                     WHERE resource_id = ?1 AND released_at IS NULL",
                    params![rid, tx.now],
                )?;
                tx.execute(
                    "UPDATE resources SET released_at = ?2, release_reason = 'stopped'
                     WHERE resource_id = ?1",
                    params![rid, tx.now],
                )?;
                touch(tx, &me.id)?;
                return outcome(tx, &rid, &me.id, "stopped");
            }
            let Some((lease_id, _)) = mine else {
                return Err(Error::NotFound(format!(
                    "{} has no lease on {}",
                    me.address, current.name
                )));
            };
            crate::actor_leases::projection_release(tx, &lease_id, "explicit")?;
            tx.emit(
                &me.address,
                "resource.released",
                json!({
                    "resource_id": rid,
                    "lease_ids": [lease_id],
                    "reason": "released",
                    "resource_node": node_field,
                }),
            )?;
            tx.execute(
                "UPDATE resource_leases SET released_at = ?2, release_reason = 'released'
                 WHERE lease_id = ?1",
                params![lease_id, tx.now],
            )?;
            let promoted = settle(tx, &rid, &me.address)?;
            touch(tx, &me.id)?;
            let what = if promoted.is_some() {
                "transferred"
            } else {
                "released"
            };
            outcome(tx, &rid, &me.id, what)
        })
    }

    /// Renew the caller's leases (all, or only the listed resources).
    pub fn heartbeat_resources(
        &self,
        agent: &str,
        targets: &[ResourceRef],
    ) -> Result<Vec<Resource>> {
        self.write(|tx| {
            crate::holds::sweep_tx(tx)?;
            let me = crate::identity::resolve_acting_agent(tx, tx.node_id, agent)?;
            if tx
                .query_row(
                    "SELECT 1 FROM contract_actors WHERE actor_id = ?1",
                    [&me.id],
                    |_| Ok(()),
                )
                .optional()?
                .is_some()
            {
                return Err(Error::Forbidden(
                    "NO_CALL_CONTEXT: renew an exact common lease reference instead".into(),
                ));
            }
            let mut stmt = tx.prepare(
                "SELECT lease_id, resource_id, ttl_seconds FROM resource_leases
                 WHERE agent_id = ?1 AND released_at IS NULL",
            )?;
            let mine = stmt
                .query_map([&me.id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let wanted: Vec<String> = targets
                .iter()
                .map(|t| resolve(tx, tx.node_id, t))
                .collect::<Result<_>>()?;
            let selected: Vec<_> = mine
                .into_iter()
                .filter(|(_, rid, _)| wanted.is_empty() || wanted.contains(rid))
                .collect();
            if let Some(missing) = wanted
                .iter()
                .find(|w| !selected.iter().any(|(_, rid, _)| rid == *w))
            {
                return Err(Error::NotFound(format!(
                    "{} has no live lease on resource {missing}",
                    me.address
                )));
            }
            if !selected.is_empty() {
                let ids: Vec<&String> = selected.iter().map(|(l, _, _)| l).collect();
                let nodes = foreign_nodes_for(tx, &ids)?;
                tx.emit(
                    &me.address,
                    "resource.renewed",
                    json!({ "lease_ids": ids, "resource_nodes": nodes }),
                )?;
            }
            for (lease_id, _, ttl) in &selected {
                crate::actor_leases::projection_renew(tx, lease_id)?;
                tx.execute(
                    "UPDATE resource_leases SET renewed_at = ?2, expires_at = ?2 + ?3 * 1000
                     WHERE lease_id = ?1",
                    params![lease_id, tx.now, ttl],
                )?;
            }
            touch(tx, &me.id)?;
            selected
                .iter()
                .map(|(_, rid, _)| get_resource(tx, rid, tx.now))
                .collect()
        })
    }

    /// Registered resources with no live lease (orphan candidates), oldest lapse first.
    pub fn lapsed_resources(&self) -> Result<Vec<Resource>> {
        let mut all = self.find_resources(ResourceFilter {
            local_only: true,
            ..Default::default()
        })?;
        all.retain(|r| r.status == "lapsed");
        all.sort_by(|a, b| a.lapsed_since.cmp(&b.lapsed_since));
        Ok(all)
    }

    /// Milliseconds since the resource lapsed, or `None` if it is live or released.
    pub fn lapsed_for_ms(&self, resource_id: &str) -> Result<Option<i64>> {
        let now = self.now();
        self.read(|conn| {
            let row: Option<(Option<i64>, Option<i64>)> = conn
                .query_row(
                    "SELECT lapsed_at, released_at FROM resources WHERE resource_id = ?1",
                    [resource_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match row {
                None => Err(Error::NotFound(format!("unknown resource {resource_id:?}"))),
                Some((_, Some(_))) | Some((None, None)) => Ok(None),
                Some((Some(at), None)) => Ok(Some(now - at)),
            }
        })
    }

    /// True when the resource's pid was recorded before the v20 upgrade and no adoption has
    /// supplied one since: nothing ties it to the process that holds that number now, so
    /// reap refuses to stop it.
    pub fn resource_pid_unverified(&self, resource_id: &str) -> Result<bool> {
        self.read(|conn| {
            conn.query_row(
                "SELECT pid_unverified FROM resources WHERE resource_id = ?1",
                [resource_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| Error::NotFound(format!("unknown resource {resource_id:?}")))
        })
    }

    /// Log that an agent asked for a reap (it is never executed from MCP).
    pub fn note_reap_request(&self, agent: &str, target: &str, reason: &str) -> Result<()> {
        self.write(|tx| {
            let me = crate::identity::resolve_acting_agent(tx, tx.node_id, agent)?;
            tx.emit(
                &me.address,
                "resource.reap_requested",
                json!({ "target": target, "reason": reason }),
            )?;
            Ok(())
        })
    }

    /// Record a reap a human confirmed. Marks a registered resource released.
    pub fn record_reap(
        &self,
        actor: &str,
        resource_id: Option<&str>,
        pid: Option<u32>,
        detail: &str,
    ) -> Result<()> {
        self.write(|tx| {
            crate::holds::sweep_tx(tx)?;
            if let Some(rid) = resource_id {
                let resource = get_resource(tx, rid, tx.now)?;
                if resource_node(tx, rid)? != tx.node_id
                    || resource.status != "lapsed"
                    || resource.pid != pid
                {
                    return Err(Error::Conflict(
                        "resource is no longer the lapsed process that was checked".into(),
                    ));
                }
            }
            tx.emit(
                actor,
                "resource.reaped",
                json!({ "resource_id": resource_id, "pid": pid, "detail": detail }),
            )?;
            if let Some(rid) = resource_id {
                tx.execute(
                    "UPDATE resource_leases SET released_at = ?2, release_reason = 'reaped'
                     WHERE resource_id = ?1 AND released_at IS NULL",
                    params![rid, tx.now],
                )?;
                tx.execute(
                    "UPDATE resources SET released_at = ?2, release_reason = 'reaped'
                     WHERE resource_id = ?1",
                    params![rid, tx.now],
                )?;
            }
            Ok(())
        })
    }

    /// Recheck the local resource and every same-PID alias under the writer lock, then
    /// perform the stop while that lock is retained. The callback must not call Store.
    /// A crash or failed commit after the callback can leave the external outcome unknown;
    /// this method does not provide a durable recovery fence against that condition.
    pub fn guarded_reap(
        &self,
        resource_id: Option<&str>,
        pid: u32,
        grace_seconds: i64,
        detail: &str,
        stop: impl FnOnce() -> Result<bool>,
    ) -> Result<bool> {
        if grace_seconds < 0 {
            return Err(Error::Invalid("grace must not be negative".into()));
        }
        let stop_started = std::cell::Cell::new(false);
        let result = self.write(|tx| {
            crate::holds::sweep_tx(tx)?;
            let aliases: i64 = tx.query_row(
                "SELECT count(*) FROM resources WHERE node_id=?1 AND pid=?2 AND released_at IS NULL AND (?3 IS NULL OR resource_id != ?3)",
                params![tx.node_id, pid, resource_id], |row| row.get(0),
            )?;
            if aliases != 0 { return Err(Error::Conflict("another registered resource uses this pid".into())); }
            if let Some(rid) = resource_id {
                let resource = get_resource(tx, rid, tx.now)?;
                let (lapsed_at, pid_unverified): (Option<i64>, bool) = tx.query_row("SELECT lapsed_at, pid_unverified FROM resources WHERE resource_id=?1", [rid], |row| Ok((row.get(0)?, row.get(1)?)))?;
                let grace_ms = grace_seconds.checked_mul(1000).ok_or_else(|| Error::Invalid("grace is too large".into()))?;
                if resource_node(tx, rid)? != tx.node_id || resource.status != "lapsed" || resource.pid != Some(pid) || pid_unverified
                    || lapsed_at.and_then(|at| tx.now.checked_sub(at)).is_none_or(|elapsed| elapsed < grace_ms) {
                    return Err(Error::Conflict("resource is no longer the eligible lapsed process".into()));
                }
            }
            stop_started.set(true);
            if !stop()? { return Ok(false); }
            tx.emit("human (another reap --confirm)", "resource.reaped", json!({ "resource_id": resource_id, "pid": pid, "detail": detail }))?;
            if let Some(rid) = resource_id {
                tx.execute("UPDATE resource_leases SET released_at=?2, release_reason='reaped' WHERE resource_id=?1 AND released_at IS NULL", params![rid, tx.now])?;
                tx.execute("UPDATE resources SET released_at=?2, release_reason='reaped' WHERE resource_id=?1", params![rid, tx.now])?;
            }
            Ok(true)
        });
        result.map_err(|error| {
            if stop_started.get() {
                Error::Invalid(format!(
                    "reap outcome may be unknown after the stop began: {error}"
                ))
            } else {
                error
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_ports() {
        assert_eq!(derive_port("ollama@11434"), Some(11434));
        assert_eq!(derive_port("tcp:0.0.0.0:5432"), Some(5432));
        assert_eq!(derive_port("http://127.0.0.1:5173/app"), Some(5173));
        assert_eq!(derive_port("http://[::1]:3000"), Some(3000));
        assert_eq!(derive_port("::1"), None);
        assert_eq!(derive_port("metal:0"), None);
        assert_eq!(derive_port("train-job"), None);
    }

    fn foreign_resource(i: usize) -> Resource {
        Resource {
            resource_id: format!("foreign-{i}"),
            node_id: "peer".into(),
            kind: ResourceKind::Port,
            name: format!("port-{i}"),
            endpoint: Some("http://192.0.2.1:80".into()),
            port: Some(80),
            pid: None,
            project: None,
            purpose: None,
            mode: LeaseMode::Shared,
            owner: Some("owner".into()),
            leases: Vec::new(),
            refcount: 1,
            status: "live".into(),
            lapsed_since: None,
            metadata: Value::Null,
            created_at: String::new(),
            node: Some("peer".into()),
            reachable: None,
            liveness: None,
            pid_unverified: false,
        }
    }

    #[test]
    fn resource_listing_shares_probe_cap_between_local_and_foreign_resources() {
        let mut resources = (0..RESOURCE_PROBE_LIMIT + 3)
            .map(foreign_resource)
            .collect::<Vec<_>>();
        for resource in resources.iter_mut().step_by(2) {
            resource.node = None;
            resource.endpoint = Some("http://127.0.0.1:80".into());
        }
        let mut local_calls = 0;
        let mut foreign_calls = 0;
        probe_resources(
            &mut resources,
            |_, _| {
                local_calls += 1;
                ResourceLiveness::Alive
            },
            |_, _, _| {
                foreign_calls += 1;
                true
            },
        );
        assert!(local_calls > 0 && foreign_calls > 0);
        assert_eq!(local_calls + foreign_calls, RESOURCE_PROBE_LIMIT);
        assert!(resources[..RESOURCE_PROBE_LIMIT]
            .iter()
            .all(|resource| resource.reachable == Some(true)
                || resource.liveness == Some(ResourceLiveness::Alive)));
        assert!(resources[RESOURCE_PROBE_LIMIT..]
            .iter()
            .all(|resource| resource.reachable == Some(false)
                || resource.liveness == Some(ResourceLiveness::Unknown)));
    }

    #[test]
    fn unprobeable_locations_do_not_use_listing_slots() {
        let mut resources = (0..RESOURCE_PROBE_LIMIT + 1)
            .map(foreign_resource)
            .collect::<Vec<_>>();
        for resource in &mut resources[..RESOURCE_PROBE_LIMIT] {
            resource.node = None;
            resource.pid = Some(std::process::id());
            resource.pid_unverified = true;
        }
        let mut foreign_calls = 0;
        probe_resources(
            &mut resources,
            |_, _| ResourceLiveness::Alive,
            |_, _, _| {
                foreign_calls += 1;
                true
            },
        );
        assert_eq!(foreign_calls, 1);
        assert!(resources[..RESOURCE_PROBE_LIMIT]
            .iter()
            .all(|resource| resource.liveness == Some(ResourceLiveness::Unknown)));
    }

    #[test]
    fn projected_resource_expiry_sets_reap_grace_at_the_lease_deadline() {
        use std::sync::atomic::Ordering;

        let start = 1_800_000_000_000;
        let (clock, time) = crate::Clock::manual(start);
        let store = Store::open_in_memory(clock).unwrap();
        let participant = store.enroll_participant().unwrap();
        let actor = store
            .register_actor(&participant, "owner", "owner", None)
            .unwrap();
        let pid = std::process::id();
        let resource = store
            .with_actor(&actor.proof)
            .register_resource(RegisterResource {
                agent: actor.actor.actor_id,
                kind: ResourceKind::DevServer,
                name: "projected-server".into(),
                endpoint: None,
                port: None,
                pid: Some(pid),
                project: None,
                purpose: None,
                mode: LeaseMode::Shared,
                ttl_seconds: Some(60),
                metadata: None,
            })
            .unwrap()
            .resource;
        time.store(start + 661_000, Ordering::SeqCst);
        assert!(store
            .lapsed_for_ms(&resource.resource_id)
            .unwrap()
            .is_none());
        assert!(store
            .guarded_reap(Some(&resource.resource_id), pid, 600, "test", || Ok(true))
            .unwrap());
    }

    #[test]
    fn parses_refs() {
        assert!(matches!(
            ResourceRef::parse("model_server:ollama@11434").unwrap(),
            ResourceRef::Name(ResourceKind::ModelServer, n) if n == "ollama@11434"
        ));
        assert!(matches!(
            ResourceRef::parse("01J0000000000000000000000A").unwrap(),
            ResourceRef::Id(_)
        ));
    }

    fn borrow_fixture() -> (Store, ResourceRef) {
        let store = Store::open_in_memory(crate::Clock::manual(1_800_000_000_000).0)
            .unwrap()
            .unguarded_repair();
        for name in ["alice", "bob"] {
            store
                .register_agent(crate::RegisterAgent {
                    name: name.into(),
                    program: crate::Program::Codex,
                    project: None,
                    model: None,
                    description: None,
                })
                .unwrap();
        }
        let registered = store
            .register_resource(RegisterResource {
                agent: "alice".into(),
                kind: ResourceKind::Port,
                name: "foreign-port".into(),
                endpoint: Some("http://192.0.2.1:80".into()),
                port: Some(80),
                pid: None,
                project: None,
                purpose: None,
                mode: LeaseMode::Shared,
                ttl_seconds: None,
                metadata: None,
            })
            .unwrap();
        store
            .write(|tx| {
                tx.execute(
                    "INSERT INTO nodes (node_id, display_name, role, is_local, created_at)
                     VALUES ('peer', 'peer', 'peer', 0, ?1)",
                    [tx.now],
                )?;
                tx.execute(
                    "INSERT INTO peers (node_id, role, perms, paired_at)
                     VALUES ('peer', 'spoke', '[\"borrow_resource\"]', ?1)",
                    [tx.now],
                )?;
                tx.execute(
                    "UPDATE resources SET node_id = 'peer' WHERE resource_id = ?1",
                    [&registered.resource.resource_id],
                )?;
                Ok(())
            })
            .unwrap();
        (store, ResourceRef::Id(registered.resource.resource_id))
    }

    #[test]
    fn borrow_reachability_probe_runs_without_store_write_lock() {
        let (store, target) = borrow_fixture();
        let probe_store = store.clone();
        let borrowed = store
            .borrow_resource_with_probe("bob", &target, None, move |_, _| {
                // This write would block on the store connection mutex if the probe ran
                // inside borrow_resource's transaction.
                probe_store
                    .register_agent(crate::RegisterAgent {
                        name: "probe-writer".into(),
                        program: crate::Program::Codex,
                        project: None,
                        model: None,
                        description: None,
                    })
                    .unwrap();
                true
            })
            .unwrap();
        assert_eq!(borrowed.outcome, "borrowed");
    }

    #[test]
    fn borrow_refuses_if_endpoint_changes_during_probe() {
        let (store, target) = borrow_fixture();
        let changed = store.clone();
        let resource_id = match &target {
            ResourceRef::Id(id) => id.clone(),
            ResourceRef::Name(_, _) => unreachable!(),
        };
        let result = store.borrow_resource_with_probe("bob", &target, None, move |_, _| {
            changed
                .write(|tx| {
                    tx.execute(
                        "UPDATE resources SET endpoint = 'http://192.0.2.2:80'
                         WHERE resource_id = ?1",
                        [&resource_id],
                    )?;
                    Ok(())
                })
                .unwrap();
            true
        });
        assert!(result.unwrap_err().to_string().contains("endpoint changed"));
        assert_eq!(store.resource(&target).unwrap().refcount, 1);
    }
}
