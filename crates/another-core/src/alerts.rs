//! External subagent alerting (public beta): subscriptions to Another's events, delivered
//! to signed HTTP webhooks and local channels, so an agent waiting on another is told without
//! polling. See docs/ALERTS.md.
//!
//! Nothing here runs inside the command that caused an event. The dispatcher reads the
//! event log after the fact (the daemon runs it, or `another subscribe flush`), so a
//! delivery can never block or fail the originating command; a delivery that gives up is
//! recorded as an `alert.delivery_failed` event.
//!
//! State lives under the home, beside the database and outside its schema:
//! `alerts/subscriptions.json` is the subscription list (owner-editable) and
//! `alerts/alerts.db` holds the outbox, the delivery log, the dispatcher's cursor, the
//! attention it has already reported and the hashes of emitter keys.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::crypto::{hmac_sha256_hex, random_hex, secrets_eq, sha256_hex};
use crate::error::{Error, Result};
use crate::store::Store;
use crate::time::fmt_ts;

/// Folder in the home that holds alerting state.
pub const ALERTS_DIR: &str = "alerts";
/// The subscription list, in [`ALERTS_DIR`].
pub const SUBSCRIPTIONS_FILE: &str = "subscriptions.json";
/// Outbox, delivery log and cursor, in [`ALERTS_DIR`].
pub const ALERTS_DB: &str = "alerts.db";

/// Prefix of the event kinds `another event emit` writes. Only these kinds carry
/// facts from outside Another, and only the types in [`EMIT_TYPES`] follow it.
pub const EXTERNAL_PREFIX: &str = "external.";
/// Kind of the event recorded when a delivery gives up.
pub const DELIVERY_FAILED_KIND: &str = "alert.delivery_failed";

/// Every alert type a subscription may name, with what it means. Stable names.
pub const ALERT_TYPES: &[(&str, &str)] = &[
    ("agent.done", "an agent's session ended"),
    (
        "agent.blocked",
        "an agent's session is blocked waiting for input (another needs: blocked)",
    ),
    (
        "agent.needs_owner",
        "an agent's session needs the owner: stuck, gone, unknown, no answer or undelivered (another needs)",
    ),
    ("queue.proposed", "a queue item was proposed"),
    ("queue.admitted", "a queue item was admitted and is ready"),
    ("queue.claimed", "a queue item was claimed"),
    (
        "queue.done",
        "a queue item was closed; status is completed or rejected",
    ),
    (
        "queue.released",
        "a claim was given back or handed off; status is released or handoff",
    ),
    ("lane.done", "emitted: a lane finished"),
    ("lane.blocked", "emitted: a lane is blocked"),
    ("lane.needs_input", "emitted: a lane needs input"),
    ("review.verdict", "emitted: a review verdict was written"),
    ("pr.ci_changed", "emitted: a pull request's CI state changed"),
    ("pr.mergeable", "emitted: a pull request's mergeable state"),
    (
        "health.down",
        "emitted: a watched service or server is down (status down), or back (cleared)",
    ),
    (
        "publish.failed",
        "emitted: a publishing job failed (status failed), or later went through (cleared)",
    ),
    ("plugin.note", "plugin-posted informational note"),
    ("plugin.summary", "plugin-posted informational summary"),
    ("plugin.report", "plugin-posted informational report"),
    (
        "alert.test",
        "sent only by `another subscribe test`, to the one subscription",
    ),
    (
        "agent.stale",
        "detector: an agent has been silent past its limit (status raised), or is back (cleared) or ended. A dedicated joined actor uses its own away threshold",
    ),
    (
        "agent.hung",
        "detector: a joined actor's declared work has not progressed while the actor is still calling (status raised), or that episode recovered (cleared) or the actor ended",
    ),
    (
        "process.runaway",
        "detector: one process over the memory or CPU limit for the hold time (raised), back under (cleared) or exited (gone)",
    ),
    (
        "process.duplicate",
        "detector: the same job command running more than once in one directory (raised), or back to one run (cleared)",
    ),
    (
        "host.pressure",
        "detector: host load, memory or swap over the limit for the hold time (raised), or back under (cleared)",
    ),
];

/// The types `another event emit` may write. Every other type is Another's own and cannot
/// be emitted.
pub const EMIT_TYPES: &[&str] = &[
    "lane.done",
    "lane.blocked",
    "lane.needs_input",
    "review.verdict",
    "pr.ci_changed",
    "pr.mergeable",
    "health.down",
    "publish.failed",
];

/// Emitted types that name a problem and its end: each needs `--subject` (what is down or
/// failing) and one of these statuses, the problem or `cleared`.
pub const EMIT_STATUSES: &[(&str, &[&str])] = &[
    ("health.down", &["down", "cleared"]),
    ("publish.failed", &["failed", "cleared"]),
];

/// Most subscriptions one home keeps.
pub const MAX_SUBSCRIPTIONS: usize = 200;
/// Largest emitted payload, in bytes of compact JSON.
pub const MAX_EMIT_BYTES: usize = 4 * 1024;
/// Largest secret file read, in bytes.
pub const MAX_SECRET_BYTES: u64 = 4 * 1024;
/// Shortest secret accepted, in bytes.
pub const MIN_SECRET_BYTES: usize = 16;
/// Deliveries per subscription per minute; more wait for the next minute.
pub const RATE_PER_SUBSCRIPTION: u32 = 30;
/// Deliveries per minute across every subscription.
pub const RATE_GLOBAL: u32 = 120;
/// A subscription failing for this long shows in `another needs`.
pub const NEEDS_FAILING_MS: i64 = 60 * 60 * 1000;
/// A pending delivery older than this is stalled for `another doctor`.
pub const STALLED_MS: i64 = 15 * 60 * 1000;
/// Outbox rows waiting beyond this count are a backlog for `another doctor`.
pub const BACKLOG_ROWS: i64 = 100;
/// Delivered and failed rows and log lines are kept this long.
pub const KEEP_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Events read from the log in one pass.
const EVENTS_PER_PASS: u32 = 500;
/// Deliveries attempted in one pass.
const DELIVERIES_PER_PASS: usize = 50;

fn invalid(text: impl Into<String>) -> Error {
    Error::Invalid(text.into())
}

/// Whether `name` is a known alert type.
pub fn is_alert_type(name: &str) -> bool {
    ALERT_TYPES.iter().any(|(t, _)| *t == name)
}

// ---------------------------------------------------------------------------------------
// Scopes
// ---------------------------------------------------------------------------------------

/// What a subscription covers. A subscription matches an event when any of its scopes do.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum AlertScope {
    /// Every event. The owner's alone.
    All,
    /// One agent: `name@project` exactly, or `name` in any project. Emitted events match
    /// on their `lane` too.
    Agent(String),
    /// Every event of one project (by slug).
    Project(String),
    /// Queue items with this scope id (for example `M7`).
    Queue(String),
    /// One pull request: `owner/repo#N`, or `#N` for that number in any repository.
    Pr(String),
    /// Plugin-posted events from one plugin identity.
    Plugin(String),
}

impl AlertScope {
    pub fn parse(raw: &str) -> Result<AlertScope> {
        let raw = raw.trim();
        if raw == "all" {
            return Ok(AlertScope::All);
        }
        let (kind, value) = raw.split_once(':').ok_or_else(|| {
            invalid(format!(
                "invalid scope {raw:?}: use all, agent:NAME, project:SLUG, queue:SCOPE_ID, pr:OWNER/REPO#N or plugin:NAME"
            ))
        })?;
        let value = value.trim();
        if value.is_empty() || value.len() > 200 || value.chars().any(char::is_control) {
            return Err(invalid(format!("invalid scope {raw:?}: empty or too long")));
        }
        match kind {
            "agent" => Ok(AlertScope::Agent(value.to_string())),
            "project" => Ok(AlertScope::Project(value.to_string())),
            "queue" => Ok(AlertScope::Queue(value.to_string())),
            "pr" => Ok(AlertScope::Pr(normalize_pr(value)?)),
            "plugin" => Ok(AlertScope::Plugin(value.to_string())),
            _ => Err(invalid(format!(
                "invalid scope {raw:?}: the kind must be agent, project, queue, pr or plugin"
            ))),
        }
    }

    pub fn as_string(&self) -> String {
        match self {
            AlertScope::All => "all".into(),
            AlertScope::Agent(v) => format!("agent:{v}"),
            AlertScope::Project(v) => format!("project:{v}"),
            AlertScope::Queue(v) => format!("queue:{v}"),
            AlertScope::Pr(v) => format!("pr:{v}"),
            AlertScope::Plugin(v) => format!("plugin:{v}"),
        }
    }

    fn matches(&self, ev: &AlertEvent) -> bool {
        match self {
            AlertScope::All => true,
            AlertScope::Agent(a) => [ev.agent.as_deref(), ev.lane.as_deref()]
                .into_iter()
                .flatten()
                .any(|who| agent_matches(a, who)),
            AlertScope::Project(p) => ev.project.as_deref() == Some(p.as_str()),
            AlertScope::Queue(s) => ev.scope.as_deref() == Some(s.as_str()),
            AlertScope::Pr(p) => ev.pr.as_deref().is_some_and(|pr| pr_matches(p, pr)),
            AlertScope::Plugin(name) => ev.plugin.as_deref() == Some(name.as_str()),
        }
    }
}

/// `want` names `who`: the same address, or a bare name equal to the address's name part.
fn agent_matches(want: &str, who: &str) -> bool {
    if let Some(bare) = want.strip_suffix('@') {
        return bare.eq_ignore_ascii_case(who);
    }
    if want.eq_ignore_ascii_case(who) {
        return true;
    }
    !want.contains('@')
        && who
            .split('@')
            .next()
            .is_some_and(|name| name.eq_ignore_ascii_case(want))
}

/// `owner/repo#N`, `#N` or `N`, as `owner/repo#N` or `#N`.
fn normalize_pr(raw: &str) -> Result<String> {
    let bad = || {
        invalid(format!(
            "invalid pull request {raw:?}: use OWNER/REPO#N, #N or N"
        ))
    };
    let (repo, number) = match raw.rsplit_once('#') {
        Some((repo, number)) => (repo, number),
        None => ("", raw),
    };
    if number.is_empty() || number.len() > 10 || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    if !repo.is_empty() {
        let ok = repo.split_once('/').is_some_and(|(o, r)| {
            let part = |s: &str| {
                !s.is_empty()
                    && s.len() <= 100
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            };
            part(o) && part(r)
        });
        if !ok {
            return Err(bad());
        }
    }
    Ok(format!("{}#{}", repo.to_ascii_lowercase(), number))
}

fn pr_matches(want: &str, pr: &str) -> bool {
    if want == pr {
        return true;
    }
    // `#N` in a scope matches that number in any repository.
    want.starts_with('#') && pr.ends_with(want)
}

// ---------------------------------------------------------------------------------------
// Subscriptions
// ---------------------------------------------------------------------------------------

/// Where a subscription's alerts go.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum AlertChannel {
    /// POST the alert as JSON, signed with HMAC-SHA256 of the body under the secret in
    /// `secret_file` (`X-Hub-Signature-256: sha256=<hex>`).
    Webhook {
        url: String,
        secret_file: PathBuf,
    },
    Inbox,
    Hook,
    Wake,
    Mcp,
}

impl AlertChannel {
    pub fn name(&self) -> &'static str {
        match self {
            AlertChannel::Webhook { .. } => "webhook",
            AlertChannel::Inbox => "inbox",
            AlertChannel::Hook => "hook",
            AlertChannel::Wake => "wake",
            AlertChannel::Mcp => "mcp",
        }
    }
}

/// One subscription, as stored in `subscriptions.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Subscription {
    pub id: String,
    /// Short unique name, used with the id to select it.
    pub label: String,
    /// Who the alerts are for (a label; not an authority).
    pub subscriber: String,
    /// `owner`, the agent that subscribed itself, or `config` for a hand-written entry.
    #[serde(default = "config_author")]
    pub created_by: String,
    /// RFC 3339.
    #[serde(default)]
    pub created_at: Option<String>,
    /// Alert types (see [`ALERT_TYPES`]).
    pub events: Vec<String>,
    /// `all`, `agent:NAME`, `project:SLUG`, `queue:SCOPE_ID` or `pr:OWNER/REPO#N`.
    pub scopes: Vec<String>,
    pub channels: Vec<AlertChannel>,
    #[serde(default)]
    pub paused: bool,
}

fn config_author() -> String {
    "config".into()
}

impl Subscription {
    fn created_ms(&self) -> i64 {
        self.created_at
            .as_deref()
            .and_then(crate::time::parse_ts)
            .unwrap_or(i64::MIN)
    }

    fn parsed_scopes(&self) -> Result<Vec<AlertScope>> {
        self.scopes.iter().map(|s| AlertScope::parse(s)).collect()
    }

    /// Whether this subscription wants `ev`. `alert.test` goes only where it is sent.
    pub fn wants(&self, ev: &AlertEvent) -> bool {
        if self.paused || ev.event == "alert.test" {
            return false;
        }
        if !self.events.iter().any(|e| e == &ev.event) {
            return false;
        }
        if ev.ts_ms < self.created_ms() {
            return false;
        }
        self.parsed_scopes()
            .map(|scopes| scopes.iter().any(|s| s.matches(ev)))
            .unwrap_or(false)
    }

    /// The whole entry is well formed. Secret files and URLs are checked too, so a
    /// subscription is never saved that could not deliver.
    pub fn validate(&self) -> Result<()> {
        valid_label(&self.label)?;
        valid_text("subscriber", &self.subscriber, 200)?;
        if self.id.is_empty()
            || self.id.len() > 64
            || !self
                .id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
        {
            return Err(invalid(format!("invalid subscription id {:?}", self.id)));
        }
        if self.events.is_empty() {
            return Err(invalid("a subscription needs at least one event type"));
        }
        for e in &self.events {
            if !is_alert_type(e) || e == "alert.test" {
                return Err(invalid(format!(
                    "unknown event type {e:?}; see `another subscribe types`"
                )));
            }
        }
        if self.scopes.is_empty() {
            return Err(invalid("a subscription needs at least one scope"));
        }
        self.parsed_scopes()?;
        if self.channels.is_empty() {
            return Err(invalid("a subscription needs a delivery channel"));
        }
        for c in &self.channels {
            if let AlertChannel::Webhook { url, secret_file } = c {
                check_webhook_url(url)?;
                read_secret(secret_file)?;
            }
        }
        Ok(())
    }
}

fn valid_label(label: &str) -> Result<()> {
    let ok = !label.is_empty()
        && label.len() <= 64
        && label
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b));
    if ok {
        Ok(())
    } else {
        Err(invalid(format!(
            "invalid label {label:?}: 1 to 64 letters, digits, '-', '_' or '.'"
        )))
    }
}

fn valid_text(what: &str, text: &str, max: usize) -> Result<()> {
    if text.is_empty() || text.len() > max || text.chars().any(crate::mail::is_unsafe_text_char) {
        return Err(invalid(format!(
            "invalid {what}: 1 to {max} bytes on one line, without control characters"
        )));
    }
    Ok(())
}

/// The URL a webhook may use: `https://`, or `http://` to a loopback host only. No user
/// name or password in it (it would be printed by `list`), no fragment.
pub fn check_webhook_url(url: &str) -> Result<()> {
    // Errors never quote the URL: it may carry a token or a password.
    let uri: http::Uri = url
        .parse()
        .map_err(|_| invalid("invalid webhook URL: it does not parse as an absolute URL"))?;
    let host = uri.host().unwrap_or_default();
    if host.is_empty() {
        return Err(invalid("a webhook URL needs a host"));
    }
    if uri.authority().is_some_and(|a| a.as_str().contains('@')) {
        return Err(invalid(
            "a webhook URL may not carry a user name or password; the secret goes in --secret-file",
        ));
    }
    if url.contains('#') {
        return Err(invalid("a webhook URL may not have a fragment"));
    }
    match uri.scheme_str() {
        Some("https") => Ok(()),
        Some("http") if is_loopback_host(host) => Ok(()),
        Some("http") => Err(invalid(
            "a webhook URL must use https; plain http is allowed only to a loopback host (127.0.0.1, ::1, localhost)",
        )),
        _ => Err(invalid("a webhook URL must start with https://")),
    }
}

/// A webhook URL as printed: scheme, host and port only, then `/...` when there is a
/// path or query. A user name, password, path or query can each carry a token, so none
/// of them is shown.
pub fn display_url(url: &str) -> String {
    let Ok(u) = url.parse::<http::Uri>() else {
        return "(invalid URL)".into();
    };
    let (Some(scheme), Some(host)) = (u.scheme_str(), u.host()) else {
        return "(invalid URL)".into();
    };
    let port = u.port_u16().map(|p| format!(":{p}")).unwrap_or_default();
    let rest = if u.path() == "/" && u.query().is_none() {
        "/"
    } else {
        "/..."
    };
    format!("{scheme}://{host}{port}{rest}")
}

fn is_loopback_host(host: &str) -> bool {
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.eq_ignore_ascii_case("localhost")
        || host
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

/// Read a webhook secret. The file must be a regular file of 16 bytes to 4 KiB, and on
/// Unix readable by its owner only (no group or other bits). One trailing line break is
/// not part of the secret. Errors never quote the contents.
pub fn read_secret(path: &Path) -> Result<Vec<u8>> {
    let shown = path.display();
    if !path.is_absolute() {
        return Err(invalid(format!(
            "the secret file {shown} must be given as an absolute path"
        )));
    }
    let meta = std::fs::metadata(path)
        .map_err(|e| invalid(format!("cannot read the secret file {shown}: {}", e.kind())))?;
    if !meta.is_file() {
        return Err(invalid(format!(
            "the secret file {shown} is not a regular file"
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            return Err(Error::Forbidden(format!(
                "the secret file {shown} is readable by group or others (mode {mode:o}); run chmod 600 on it"
            )));
        }
    }
    if meta.len() > MAX_SECRET_BYTES {
        return Err(invalid(format!(
            "the secret file {shown} is larger than {MAX_SECRET_BYTES} bytes"
        )));
    }
    let mut bytes = std::fs::read(path)
        .map_err(|e| invalid(format!("cannot read the secret file {shown}: {}", e.kind())))?;
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
        if bytes.last() == Some(&b'\r') {
            bytes.pop();
        }
    }
    if bytes.len() < MIN_SECRET_BYTES {
        return Err(invalid(format!(
            "the secret in {shown} is shorter than {MIN_SECRET_BYTES} bytes"
        )));
    }
    Ok(bytes)
}

/// `sha256=<hex>`: the `X-Hub-Signature-256` value for `body` under `secret`.
pub fn signature_header(secret: &[u8], body: &[u8]) -> String {
    format!("sha256={}", hmac_sha256_hex(secret, body))
}

/// Who is changing subscriptions.
pub enum SubscribeCaller<'a> {
    /// The owner at a terminal: may subscribe anything.
    Owner,
    /// An agent selected in explicit operator repair.
    Agent(String),
    /// A private, current local actor credential.
    Actor(&'a crate::ActorProof),
}

fn subscription_agent(store: &Store, caller: &SubscribeCaller<'_>) -> Result<Option<crate::Agent>> {
    store.read(|conn| {
        let actor = match caller {
            SubscribeCaller::Owner => return Ok(None),
            SubscribeCaller::Agent(name) => {
                crate::identity::resolve_delivery_agent(conn, store.node_id(), name)?
            }
            SubscribeCaller::Actor(proof) => {
                crate::actor_leases::acting_agent(conn, store.now(), store.node_id(), proof)?
            }
        };
        Ok(Some(crate::identity::get_agent(conn, &actor.id)?))
    })
}

fn authorize_scopes(me: &crate::Agent, scopes: &[AlertScope]) -> Result<()> {
    for scope in scopes {
        let allowed = match scope {
            AlertScope::All => false,
            AlertScope::Agent(a) => {
                a.eq_ignore_ascii_case(&me.address)
                    || (me.project.is_none()
                        && a.strip_suffix('@')
                            .is_some_and(|name| name.eq_ignore_ascii_case(&me.name)))
            }
            AlertScope::Project(p) => me.project.as_deref() == Some(p.as_str()),
            AlertScope::Queue(_) | AlertScope::Pr(_) => true,
            AlertScope::Plugin(_) => false,
        };
        if !allowed {
            return Err(Error::Forbidden(format!(
                "{} may not subscribe to {}: an agent may subscribe to itself (agent:{}), its own project, queue scopes and pull requests; the owner subscribes anything else with --owner",
                me.address,
                scope.as_string(),
                me.address
            )));
        }
    }
    Ok(())
}

fn agent_subscription_author(address: &str) -> String {
    if ["owner", "config"]
        .iter()
        .any(|name| name.eq_ignore_ascii_case(address))
    {
        format!("agent:{address}")
    } else {
        address.into()
    }
}

/// The subscription list file of `home`.
pub fn subscriptions_path(home: &Path) -> PathBuf {
    home.join(ALERTS_DIR).join(SUBSCRIPTIONS_FILE)
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubscriptionsFile {
    #[serde(default)]
    subscriptions: Vec<Subscription>,
}

/// Read the subscription list. A missing file is an empty list. A file that does not
/// parse, or holds an invalid entry, is an error naming the entry; nothing is delivered
/// from it until it is fixed (doctor shows it).
pub fn load_subscriptions(home: &Path) -> Result<Vec<Subscription>> {
    Ok(read_subscriptions(home)?.unwrap_or_default())
}

/// The problem of a subscription file that is missing while deliveries wait. Removing a
/// subscription rewrites the file, so a missing one was moved or is being replaced.
fn missing_file_problem(home: &Path) -> String {
    format!(
        "{} is missing while deliveries wait; restore it, or remove the subscriptions with `another subscribe remove`",
        subscriptions_path(home).display()
    )
}

/// [`load_subscriptions`], with `None` for a missing file, from the same read.
fn read_subscriptions(home: &Path) -> Result<Option<Vec<Subscription>>> {
    let path = subscriptions_path(home);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(invalid(format!(
                "cannot read {}: {}",
                path.display(),
                e.kind()
            )))
        }
    };
    let file: SubscriptionsFile = serde_json::from_str(&text).map_err(|e| {
        invalid(format!(
            "{} does not parse at line {}, column {}",
            path.display(),
            e.line(),
            e.column()
        ))
    })?;
    let mut ids = BTreeSet::new();
    let mut labels = BTreeSet::new();
    for s in &file.subscriptions {
        if !ids.insert(s.id.clone()) || !labels.insert(s.label.to_ascii_lowercase()) {
            return Err(invalid(format!(
                "{} lists subscription {} twice (same id or label)",
                path.display(),
                s.label
            )));
        }
        // The file is checked for shape here; secret files and URLs are checked at
        // delivery, so a loose secret shows as a failure and a doctor row.
        valid_label(&s.label)?;
        if s.events.iter().any(|e| !is_alert_type(e)) || s.parsed_scopes().is_err() {
            return Err(invalid(format!(
                "{}: subscription {} has an unknown event type or an invalid scope",
                path.display(),
                s.label
            )));
        }
    }
    if file.subscriptions.len() > MAX_SUBSCRIPTIONS {
        return Err(invalid(format!(
            "{} lists more than {MAX_SUBSCRIPTIONS} subscriptions",
            path.display()
        )));
    }
    Ok(Some(file.subscriptions))
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| invalid("no folder for the file"))?;
    let tmp = dir.join(format!(".{}.tmp", crate::store::new_id()));
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut f = options.open(&tmp)?;
        std::io::Write::write_all(&mut f, bytes)?;
        f.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

fn ensure_dir(home: &Path) -> Result<PathBuf> {
    let dir = home.join(ALERTS_DIR);
    if !dir.is_dir() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
    }
    Ok(dir)
}

/// What `another subscribe add` asks for.
#[derive(Debug, Clone, Default)]
pub struct NewSubscription {
    pub label: String,
    /// Defaults to the caller: `owner` or the agent's address.
    pub subscriber: Option<String>,
    pub events: Vec<String>,
    /// Defaults to the agent itself for an agent; required for the owner.
    pub scopes: Vec<String>,
    pub channels: Vec<AlertChannel>,
}

/// A subscription change, applied under the alerts database's write lock so two
/// commands never lose each other's edit.
fn edit_subscriptions<T>(
    home: &Path,
    f: impl FnOnce(&mut Vec<Subscription>) -> Result<T>,
) -> Result<T> {
    let alerts = AlertStore::open(home)?;
    let conn = alerts.conn.lock().unwrap_or_else(|p| p.into_inner());
    conn.execute_batch("BEGIN IMMEDIATE")?;
    let result = (|| {
        let mut subs = load_subscriptions(home)?;
        let out = f(&mut subs)?;
        let text = serde_json::to_string_pretty(&SubscriptionsFile {
            subscriptions: subs,
        })?;
        write_private(&subscriptions_path(home), format!("{text}\n").as_bytes())?;
        Ok(out)
    })();
    let _ = conn.execute_batch(if result.is_ok() { "COMMIT" } else { "ROLLBACK" });
    result
}

impl Store {
    /// Resolve the current actor through its private connection proof.
    fn alert_actor(&self, proof: &crate::ActorProof) -> Result<String> {
        self.read(|conn| {
            let actor = crate::actor_leases::acting_agent(conn, self.now(), self.node_id(), proof)?;
            Ok(actor.address)
        })
    }

    /// Consume one batch from a local actor's hook or MCP channel.
    pub fn take_actor_alerts(
        &self,
        home: &Path,
        proof: &crate::ActorProof,
        channel: &AlertChannel,
    ) -> Result<Vec<Value>> {
        if !matches!(channel, AlertChannel::Hook | AlertChannel::Mcp) {
            return Err(invalid("only hook and MCP alerts can be read here"));
        }
        let actor = self.alert_actor(proof)?;
        let ids: Vec<String> = load_subscriptions(home)?
            .into_iter()
            .filter(|s| !s.paused && s.subscriber == actor && s.channels.contains(channel))
            .map(|s| s.id)
            .collect();
        if ids.is_empty() || !home.join(ALERTS_DIR).join(ALERTS_DB).is_file() {
            return Ok(Vec::new());
        }
        let alerts = AlertStore::open(home)?;
        let mut conn = alerts.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let rows = {
            let mut stmt = tx.prepare(
                "WITH readable AS (
                    SELECT o.id, o.body, (
                        SELECT value FROM json_each(NULLIF(CAST(o.body AS TEXT), ''), '$._subscriptions')
                        WHERE value IN (SELECT value FROM json_each(?2))
                        ORDER BY key LIMIT 1
                    ) AS route_id
                    FROM outbox o
                    WHERE o.state = 'delivered' AND o.channel = ?1
                      AND json_extract(NULLIF(CAST(o.body AS TEXT), ''), '$._recipient') = ?3
                 )
                 SELECT id, body, route_id FROM readable WHERE route_id IS NOT NULL
                 ORDER BY id LIMIT 20",
            )?;
            let ids = json!(ids).to_string();
            let rows = stmt.query_map(params![channel.name(), ids, actor], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        let mut batch = Vec::with_capacity(rows.len());
        for (id, body, route) in rows {
            let mut alert: Value = serde_json::from_slice(&body)?;
            let fields = alert
                .as_object_mut()
                .ok_or_else(|| invalid("invalid alert body"))?;
            fields.remove("_recipient");
            fields.remove("_subscriptions");
            fields.insert("subscription".into(), json!(route));
            tx.execute(
                "INSERT INTO delivery_log (at, sub_id, event_id, event, channel, attempt, outcome)
                 SELECT ?2, ?3, event_id, event, channel, attempts, 'read' FROM outbox WHERE id = ?1",
                params![id, self.now(), route],
            )?;
            // A consumed delivery keeps its outbox identity for dedupe.
            tx.execute("UPDATE outbox SET body = X'' WHERE id = ?1", [id])?;
            batch.push(alert);
        }
        tx.commit()?;
        Ok(batch)
    }

    /// Add a subscription for `caller`. Scopes are checked against what the caller may
    /// read, the URL and secret file are checked, and the entry is saved.
    pub fn subscribe(
        &self,
        home: &Path,
        caller: &SubscribeCaller<'_>,
        input: NewSubscription,
    ) -> Result<Subscription> {
        let agent = subscription_agent(self, caller)?;
        let me = agent.as_ref().map(|agent| agent.address.as_str());
        let mut parsed = if input.scopes.is_empty() {
            vec![AlertScope::Agent(
                me.ok_or_else(|| invalid("name at least one --scope"))?
                    .into(),
            )]
        } else {
            input
                .scopes
                .iter()
                .map(|s| AlertScope::parse(s))
                .collect::<Result<Vec<_>>>()?
        };
        if let Some(agent) = &agent {
            authorize_scopes(agent, &parsed)?;
        }
        if let Some(me) = me.filter(|me| !me.contains('@')) {
            for scope in &mut parsed {
                if let AlertScope::Agent(address) = scope {
                    *address = format!("{me}@");
                }
            }
        }
        let mut subscriber = input
            .subscriber
            .unwrap_or_else(|| me.unwrap_or("owner").into());
        if input
            .channels
            .iter()
            .any(|channel| !matches!(channel, AlertChannel::Webhook { .. }))
        {
            let agent = self.agent(&subscriber)?;
            if agent.node_id != self.node_id() || me.is_some_and(|me| me != agent.address) {
                return Err(Error::Forbidden(
                    "native alerts must target the caller or an owner-selected local agent".into(),
                ));
            }
            subscriber = agent.address;
        }
        let mut seen = BTreeSet::new();
        let channels = input
            .channels
            .into_iter()
            .filter(|channel| {
                matches!(channel, AlertChannel::Webhook { .. }) || seen.insert(channel.name())
            })
            .collect();
        let created_by = me.map_or_else(|| "owner".into(), agent_subscription_author);
        let sub = Subscription {
            id: format!("sub_{}", crate::store::new_id().to_ascii_lowercase()),
            label: input.label,
            subscriber,
            created_by,
            created_at: Some(fmt_ts(self.now())),
            events: dedup(input.events),
            scopes: dedup(parsed.iter().map(AlertScope::as_string).collect()),
            channels,
            paused: false,
        };
        sub.validate()?;
        let saved = edit_subscriptions(home, |subs| {
            if subs.len() >= MAX_SUBSCRIPTIONS {
                return Err(invalid(format!(
                    "this home already has {MAX_SUBSCRIPTIONS} subscriptions"
                )));
            }
            if subs
                .iter()
                .any(|s| s.label.eq_ignore_ascii_case(&sub.label))
            {
                return Err(Error::Conflict(format!(
                    "a subscription labelled {} exists; pick another --label",
                    sub.label
                )));
            }
            subs.push(sub.clone());
            Ok(sub)
        })?;
        self.emit_alert_record(
            &saved.created_by,
            "alert.subscribed",
            json!({"subscription": saved.id, "label": saved.label, "events": saved.events, "scopes": saved.scopes}),
        )?;
        Ok(saved)
    }

    /// Remove, pause or resume a subscription. The owner may change any; an agent only one
    /// it created.
    pub fn change_subscription(
        &self,
        home: &Path,
        caller: &SubscribeCaller<'_>,
        which: &str,
        change: SubscriptionChange,
    ) -> Result<Subscription> {
        let me = subscription_agent(self, caller)?.map(|agent| agent.address);
        let changed = edit_subscriptions(home, |subs| {
            let at = find_index(subs, which)?;
            if let Some(me) = &me {
                if !subs[at]
                    .created_by
                    .eq_ignore_ascii_case(&agent_subscription_author(me))
                {
                    return Err(Error::Forbidden(format!(
                        "{me} did not create subscription {}; the owner changes it with --owner",
                        subs[at].label
                    )));
                }
            }
            Ok(match change {
                SubscriptionChange::Remove => subs.remove(at),
                SubscriptionChange::Pause | SubscriptionChange::Resume => {
                    subs[at].paused = change == SubscriptionChange::Pause;
                    subs[at].clone()
                }
            })
        })?;
        let actor = me.unwrap_or_else(|| "owner".into());
        self.emit_alert_record(
            &actor,
            "alert.subscription_changed",
            json!({"subscription": changed.id, "label": changed.label, "change": change.as_str()}),
        )?;
        Ok(changed)
    }

    /// Append one of alerting's own records to the event log (local only, never shared).
    fn emit_alert_record(&self, actor: &str, kind: &str, payload: Value) -> Result<String> {
        self.write(|tx| tx.emit(actor, kind, payload))
    }
}

fn dedup(items: Vec<String>) -> Vec<String> {
    let mut seen = BTreeSet::new();
    items
        .into_iter()
        .filter(|i| seen.insert(i.clone()))
        .collect()
}

/// What [`Store::change_subscription`] does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubscriptionChange {
    Remove,
    Pause,
    Resume,
}

impl SubscriptionChange {
    pub fn as_str(self) -> &'static str {
        match self {
            SubscriptionChange::Remove => "removed",
            SubscriptionChange::Pause => "paused",
            SubscriptionChange::Resume => "resumed",
        }
    }
}

fn find_index(subs: &[Subscription], which: &str) -> Result<usize> {
    subs.iter()
        .position(|s| s.id == which || s.label.eq_ignore_ascii_case(which))
        .ok_or_else(|| {
            Error::NotFound(format!(
                "no subscription {which:?}; see another subscribe list"
            ))
        })
}

/// The subscription named by id or label.
pub fn find_subscription(home: &Path, which: &str) -> Result<Subscription> {
    let subs = load_subscriptions(home)?;
    let at = find_index(&subs, which)?;
    Ok(subs[at].clone())
}

// ---------------------------------------------------------------------------------------
// Alert events
// ---------------------------------------------------------------------------------------

/// One alert, built from an event in the log (or from session attention), before it is
/// addressed to a subscription. Fields that do not apply are `None` and sent as null.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct AlertEvent {
    /// The alert type.
    pub event: String,
    /// The event id in the log, or a stable id for an attention change.
    pub event_id: String,
    #[serde(skip)]
    pub ts_ms: i64,
    pub lane: Option<String>,
    pub pane: Option<String>,
    pub pr: Option<String>,
    pub head_sha: Option<String>,
    pub status: Option<String>,
    pub receipt_path: Option<String>,
    pub agent: Option<String>,
    pub project: Option<String>,
    /// A queue item's label, for example `Q12`.
    pub item: Option<String>,
    /// A queue item's scope id.
    pub scope: Option<String>,
    /// `another`, or `external` for a fact emitted from outside.
    pub source: String,
    /// Who emitted an external fact: `owner`, `emitter:NAME` or `plugin:NAME`.
    pub emitted_by: Option<String>,
    /// Which plugin posted this informational event.
    #[serde(default)]
    pub plugin: Option<String>,
    /// What a detector alert is about: an agent, `pid N exe`, a job in a directory, or a
    /// host measure. For an emitted fact, what the emitter named (a service, a job).
    #[serde(default)]
    pub subject: Option<String>,
    /// One line: a detector's measured value and limit, or an emitter's or plugin's line.
    #[serde(default)]
    pub summary: Option<String>,
    /// A directory the alert points at, when there is one. Detector alerts only.
    #[serde(default)]
    pub path: Option<String>,
}

/// The webhook body. Field order is fixed so the bytes are predictable.
#[derive(Serialize)]
struct WebhookBody<'a> {
    event: &'a str,
    lane: &'a Option<String>,
    pane: &'a Option<String>,
    pr: &'a Option<String>,
    head_sha: &'a Option<String>,
    status: &'a Option<String>,
    receipt_path: &'a Option<String>,
    ts: String,
    subscription: &'a str,
    event_id: &'a str,
    agent: &'a Option<String>,
    project: &'a Option<String>,
    item: &'a Option<String>,
    scope: &'a Option<String>,
    source: &'a str,
    emitted_by: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugin: &'a Option<String>,
    // Detector alerts and emitted facts that carry them only, and left out of every other
    // body, so those bytes are as before.
    #[serde(skip_serializing_if = "Option::is_none")]
    subject: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: &'a Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    path: &'a Option<String>,
}

/// The exact JSON bytes posted for `ev` to subscription `sub_id`.
pub fn webhook_body(sub_id: &str, ev: &AlertEvent) -> Vec<u8> {
    let body = WebhookBody {
        event: &ev.event,
        lane: &ev.lane,
        pane: &ev.pane,
        pr: &ev.pr,
        head_sha: &ev.head_sha,
        status: &ev.status,
        receipt_path: &ev.receipt_path,
        ts: fmt_ts(ev.ts_ms),
        subscription: sub_id,
        event_id: &ev.event_id,
        agent: &ev.agent,
        project: &ev.project,
        item: &ev.item,
        scope: &ev.scope,
        source: &ev.source,
        emitted_by: &ev.emitted_by,
        plugin: &ev.plugin,
        subject: &ev.subject,
        summary: &ev.summary,
        path: &ev.path,
    };
    serde_json::to_vec(&body).unwrap_or_default()
}

fn project_of(address: &str) -> Option<String> {
    let mut parts = address.split('@');
    parts.next()?;
    parts.next().filter(|p| !p.is_empty()).map(str::to_string)
}

fn s(p: &Value, key: &str) -> Option<String> {
    p.get(key).and_then(Value::as_str).map(str::to_string)
}

/// The alert an event in the log stands for, if any. `conn` is the main database, read for
/// a queue item's label and scope.
fn alert_of(conn: &Connection, row: &LogRow) -> Option<AlertEvent> {
    let p: Value = serde_json::from_str(&row.payload).unwrap_or(Value::Null);
    let mut ev = AlertEvent {
        event_id: row.event_id.clone(),
        ts_ms: row.ts,
        source: "another".into(),
        ..Default::default()
    };
    if let Some(ty) = row.kind.strip_prefix(EXTERNAL_PREFIX) {
        // Only the types `another event emit` may write; any other `external.*` kind,
        // from a changed build or a forged row, is ignored.
        // An emitted fact counts only on the node it was emitted on: it is local-only, so
        // one that arrives from a peer is not this node's emitter's.
        if !EMIT_TYPES.contains(&ty) || !row.local {
            return None;
        }
        ev.event = ty.to_string();
        ev.source = "external".into();
        ev.emitted_by = Some(row.actor.clone());
        ev.lane = s(&p, "lane");
        ev.pane = s(&p, "pane");
        ev.pr = s(&p, "pr");
        ev.head_sha = s(&p, "head_sha");
        ev.status = s(&p, "status");
        ev.receipt_path = s(&p, "receipt_path");
        ev.subject = s(&p, "subject");
        ev.summary = s(&p, "summary");
        ev.agent = s(&p, "lane").filter(|l| l.contains('@'));
        ev.project = s(&p, "project").or_else(|| ev.agent.as_deref().and_then(project_of));
        return Some(ev);
    }
    if row.kind == "plugin.posted" {
        if !row.local {
            return None;
        }
        let name = row
            .actor
            .strip_prefix("plugin:")
            .unwrap_or(&row.actor)
            .to_string();
        let event = s(&p, "event")?;
        if !crate::plugins::POSTABLE_EVENTS.contains(&event.as_str()) || !is_alert_type(&event) {
            return None;
        }
        ev.event = event;
        ev.source = "plugin".into();
        ev.emitted_by = Some(row.actor.clone());
        ev.plugin = Some(name);
        ev.project = s(&p, "project");
        ev.scope = s(&p, "scope");
        ev.lane = s(&p, "lane");
        ev.pr = s(&p, "pr");
        ev.head_sha = s(&p, "head_sha");
        ev.status = s(&p, "status");
        ev.receipt_path = s(&p, "receipt_path");
        ev.summary = s(&p, "summary");
        return Some(ev);
    }
    let (event, status) = match row.kind.as_str() {
        "session.ended" => ("agent.done", None),
        "queue.proposed" => ("queue.proposed", None),
        "queue.admitted" => ("queue.admitted", None),
        "queue.claimed" => ("queue.claimed", None),
        "queue.completed" => ("queue.done", Some("completed")),
        "queue.rejected" => ("queue.done", Some("rejected")),
        "queue.released" => ("queue.released", Some("released")),
        "queue.handoff" => ("queue.released", Some("handoff")),
        _ => return None,
    };
    ev.event = event.into();
    ev.status = status.map(str::to_string);
    if row.actor != "owner" && row.actor != "system" {
        ev.agent = Some(row.actor.clone());
        ev.project = project_of(&row.actor);
    }
    if event.starts_with("queue.") {
        let item_id = s(&p, "item_id")?;
        let found: Option<(i64, Option<String>)> = conn
            .query_row(
                "SELECT seq, scope FROM queue_items WHERE item_id = ?1",
                [&item_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .ok()
            .flatten();
        let (seq, scope) =
            found.unwrap_or((p.get("seq").and_then(Value::as_i64).unwrap_or(0), None));
        ev.item = Some(format!("Q{seq}"));
        ev.scope = scope.or_else(|| s(&p, "scope"));
    }
    Some(ev)
}

struct LogRow {
    seq: i64,
    event_id: String,
    /// The event was written on this node.
    local: bool,
    ts: i64,
    actor: String,
    kind: String,
    payload: String,
}

// ---------------------------------------------------------------------------------------
// Emitting external facts
// ---------------------------------------------------------------------------------------

/// A fact from outside Another: a lane receipt, a review verdict, a pull request's CI, a
/// service's health or a publishing job.
#[derive(Debug, Clone, Default, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ExternalFact {
    pub lane: Option<String>,
    pub pane: Option<String>,
    pub pr: Option<String>,
    pub head_sha: Option<String>,
    pub status: Option<String>,
    pub receipt_path: Option<String>,
    /// What the fact is about, for example a service or a publishing job.
    pub subject: Option<String>,
    /// One line for people.
    pub summary: Option<String>,
}

/// Who emits: the owner at a terminal, or an emitter by key.
#[derive(Debug, Clone)]
pub enum EmitCaller {
    Owner,
    /// The key from `$ANOTHER_EMIT_KEY`.
    Key(String),
}

impl ExternalFact {
    fn validate(&mut self, ty: &str) -> Result<()> {
        let line = |what: &str, v: &Option<String>, max: usize| -> Result<()> {
            if let Some(v) = v {
                valid_text(what, v, max)?;
            }
            Ok(())
        };
        line("lane", &self.lane, 200)?;
        line("pane", &self.pane, 200)?;
        line("receipt path", &self.receipt_path, 1024)?;
        line("subject", &self.subject, 200)?;
        line("summary", &self.summary, 300)?;
        if let Some(pr) = &self.pr {
            self.pr = Some(normalize_pr(pr)?);
        }
        if let Some(sha) = &self.head_sha {
            if !(7..=64).contains(&sha.len()) || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
                return Err(invalid("--head-sha must be 7 to 64 hex digits"));
            }
            self.head_sha = Some(sha.to_ascii_lowercase());
        }
        if let Some(status) = &self.status {
            if status.is_empty()
                || status.len() > 32
                || !status
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
            {
                return Err(invalid(
                    "--status must be 1 to 32 lowercase letters, digits, '_' or '-'",
                ));
            }
        }
        if ty.starts_with("pr.") && self.pr.is_none() {
            return Err(invalid(format!("{ty} needs --pr")));
        }
        if ty.starts_with("lane.") && self.lane.is_none() {
            return Err(invalid(format!("{ty} needs --lane")));
        }
        if ty == "review.verdict" && self.status.is_none() {
            return Err(invalid(
                "review.verdict needs --status (for example approve or request_changes)",
            ));
        }
        if let Some((_, statuses)) = EMIT_STATUSES.iter().find(|(t, _)| *t == ty) {
            if self.subject.is_none() {
                return Err(invalid(format!("{ty} needs --subject")));
            }
            if !self
                .status
                .as_deref()
                .is_some_and(|status| statuses.contains(&status))
            {
                return Err(invalid(format!(
                    "{ty} needs --status {}",
                    statuses.join(" or ")
                )));
            }
        }
        Ok(())
    }
}

/// A new emitter key, returned once.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct EmitterKey {
    pub name: String,
    /// Shown once; only its hash is kept.
    pub key: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn alert_of_ignores_remote_and_unpostable_plugin_rows() {
        let conn = Connection::open_in_memory().unwrap();

        let remote = LogRow {
            seq: 1,
            event_id: "evt_remote".into(),
            local: false,
            ts: 0,
            actor: "plugin:lane-watch".into(),
            kind: "plugin.posted".into(),
            payload: json!({"event": "plugin.report", "summary": "x"}).to_string(),
        };
        assert!(alert_of(&conn, &remote).is_none());

        let unpostable = LogRow {
            seq: 1,
            event_id: "evt_bad".into(),
            local: true,
            ts: 0,
            actor: "plugin:lane-watch".into(),
            kind: "plugin.posted".into(),
            payload: json!({"event": "queue.admitted", "summary": "x"}).to_string(),
        };
        assert!(alert_of(&conn, &unpostable).is_none());

        let ok = LogRow {
            seq: 1,
            event_id: "evt_ok".into(),
            local: true,
            ts: 0,
            actor: "plugin:lane-watch".into(),
            kind: "plugin.posted".into(),
            payload: json!({"event": "plugin.report", "summary": "x"}).to_string(),
        };
        let event = alert_of(&conn, &ok).unwrap();
        assert_eq!(event.event, "plugin.report");
        assert_eq!(event.source, "plugin");
        assert_eq!(event.plugin.as_deref(), Some("lane-watch"));
    }
}

impl Store {
    /// Record an external fact as `external.<type>`. Only the types in [`EMIT_TYPES`]
    /// may be emitted, so no caller can write one of Another's own event kinds; the
    /// payload is checked and limited to [`MAX_EMIT_BYTES`].
    pub fn emit_external(
        &self,
        home: &Path,
        caller: &EmitCaller,
        ty: &str,
        mut fact: ExternalFact,
    ) -> Result<String> {
        if !EMIT_TYPES.contains(&ty) {
            return Err(Error::Forbidden(format!(
                "{ty:?} cannot be emitted: Another records its own events itself; emit one of {}",
                EMIT_TYPES.join(", ")
            )));
        }
        let actor = match caller {
            EmitCaller::Owner => "owner".to_string(),
            EmitCaller::Key(key) => {
                let alerts = AlertStore::open(home)?;
                format!("emitter:{}", alerts.emitter_for(key)?)
            }
        };
        fact.validate(ty)?;
        let payload = serde_json::to_value(&fact)?;
        let bytes = payload.to_string().len();
        if bytes > MAX_EMIT_BYTES {
            return Err(invalid(format!(
                "the fact is {bytes} bytes; the limit is {MAX_EMIT_BYTES}"
            )));
        }
        self.write(|tx| tx.emit(&actor, &format!("{EXTERNAL_PREFIX}{ty}"), payload))
    }
}

// ---------------------------------------------------------------------------------------
// The alerts database
// ---------------------------------------------------------------------------------------

const ALERTS_SCHEMA: i64 = 3;
const ALERTS_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS meta (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS outbox (
    id           INTEGER PRIMARY KEY AUTOINCREMENT,
    sub_id       TEXT NOT NULL,
    event_id     TEXT NOT NULL,
    event        TEXT NOT NULL,
    channel      TEXT NOT NULL,
    body         BLOB NOT NULL,
    state        TEXT NOT NULL CHECK (state IN ('pending','delivered','failed')),
    attempts     INTEGER NOT NULL DEFAULT 0,
    next_at      INTEGER NOT NULL,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    last_status  INTEGER,
    last_error   TEXT,
    claim_token  TEXT,
    claimed_until INTEGER,
    UNIQUE (sub_id, event_id, channel)
);
CREATE INDEX IF NOT EXISTS outbox_due ON outbox(state, next_at);
CREATE TABLE IF NOT EXISTS delivery_log (
    seq         INTEGER PRIMARY KEY AUTOINCREMENT,
    at          INTEGER NOT NULL,
    sub_id      TEXT NOT NULL,
    event_id    TEXT NOT NULL,
    event       TEXT NOT NULL,
    channel     TEXT NOT NULL,
    attempt     INTEGER NOT NULL,
    outcome     TEXT NOT NULL,
    http_status INTEGER
);
CREATE INDEX IF NOT EXISTS delivery_log_by_sub ON delivery_log(sub_id, seq);
CREATE TABLE IF NOT EXISTS attention_seen (
    agent_id   TEXT NOT NULL,
    session_id TEXT NOT NULL,
    reason     TEXT,
    since      INTEGER,
    PRIMARY KEY (agent_id, session_id)
);
CREATE TABLE IF NOT EXISTS emitters (
    name       TEXT PRIMARY KEY,
    key_hash   TEXT NOT NULL UNIQUE,
    created_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS detector_state (
    key       TEXT PRIMARY KEY,
    kind      TEXT,
    raised    INTEGER,
    since     INTEGER,
    raised_at INTEGER,
    seen_at   INTEGER NOT NULL,
    subject   TEXT,
    agent     TEXT,
    project   TEXT,
    path      TEXT,
    prev      REAL,
    prev_at   INTEGER
);
CREATE INDEX IF NOT EXISTS detector_state_kind ON detector_state(kind);
CREATE TABLE IF NOT EXISTS actor_seen (
    actor TEXT PRIMARY KEY,
    at    INTEGER NOT NULL
);
"#;

/// The outbox, delivery log and dispatcher state of one home.
pub struct AlertStore {
    conn: std::sync::Mutex<Connection>,
}

/// One outbox row.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct OutboxRow {
    pub id: i64,
    pub sub_id: String,
    pub event_id: String,
    pub event: String,
    pub channel: String,
    pub state: String,
    pub attempts: i64,
    pub next_at: String,
    pub created_at: String,
    pub last_status: Option<i64>,
    pub last_error: Option<String>,
    #[serde(skip)]
    body: Vec<u8>,
}

/// One line of the delivery log: never a body, URL or secret.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct LogLine {
    pub at: String,
    pub subscription: String,
    pub event_id: String,
    pub event: String,
    pub channel: String,
    pub attempt: i64,
    /// `delivered`, `retry`, `failed`, or `rate_limited` is never logged (it waits).
    pub outcome: String,
    pub http_status: Option<i64>,
}

/// How one subscription is doing, for `list`, doctor and needs.
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct SubscriptionHealth {
    pub pending: i64,
    pub failed: i64,
    pub delivered: i64,
    /// Oldest pending delivery, RFC 3339.
    pub oldest_pending: Option<String>,
    /// When the current run of failures started (no delivery since), RFC 3339.
    pub failing_since: Option<String>,
    pub last_outcome: Option<String>,
    #[serde(skip)]
    pub oldest_pending_ms: Option<i64>,
    #[serde(skip)]
    pub failing_since_ms: Option<i64>,
}

impl AlertStore {
    /// Open (and create) the alerts database of `home`.
    pub fn open(home: &Path) -> Result<AlertStore> {
        let dir = ensure_dir(home)?;
        let path = dir.join(ALERTS_DB);
        let fresh = !path.exists();
        if fresh {
            // Created owner-only before SQLite writes to it.
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create(true).truncate(false);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            options.open(&path)?;
        }
        let mut conn = Connection::open(&path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        // The version is read, the schema brought up to date and the version advanced in
        // one write transaction: two processes opening at once take turns, and a stop part
        // way leaves the old schema whole.
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let version: i64 = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > ALERTS_SCHEMA {
            return Err(invalid(format!(
                "{} is from a newer another build (alerts schema v{version}); upgrade another",
                path.display()
            )));
        }
        if version < ALERTS_SCHEMA {
            tx.execute_batch(ALERTS_SQL)?;
            // v3 adds the detector tables, created by the schema above.
            // v2: a delivery being sent is claimed until a deadline. Each column is added
            // only if missing, so a database left half way by an older build still opens.
            for (column, ty) in [("claim_token", "TEXT"), ("claimed_until", "INTEGER")] {
                let present: bool = tx.query_row(
                    "SELECT COUNT(*) > 0 FROM pragma_table_info('outbox') WHERE name = ?1",
                    [column],
                    |r| r.get(0),
                )?;
                if !present {
                    tx.execute_batch(&format!("ALTER TABLE outbox ADD COLUMN {column} {ty}"))?;
                }
            }
            tx.pragma_update(None, "user_version", ALERTS_SCHEMA)?;
        }
        tx.commit()?;
        Ok(AlertStore {
            conn: std::sync::Mutex::new(conn),
        })
    }

    /// Open read-only for doctor and needs; `None` when there is no alerts database.
    pub fn open_read_only(home: &Path) -> Result<Option<AlertStore>> {
        let path = home.join(ALERTS_DIR).join(ALERTS_DB);
        if !path.is_file() {
            return Ok(None);
        }
        let conn = Connection::open_with_flags(
            &path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(2))?;
        Ok(Some(AlertStore {
            conn: std::sync::Mutex::new(conn),
        }))
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.conn.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn meta(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row("SELECT value FROM meta WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    fn set_meta(conn: &Connection, key: &str, value: &str) -> Result<()> {
        conn.execute(
            "INSERT INTO meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    /// Queue a delivery. Returns false when this (subscription, event, channel) was
    /// queued before: an event is delivered at most once per subscription and channel.
    pub fn enqueue(
        &self,
        sub_id: &str,
        ev: &AlertEvent,
        channel: &str,
        body: &[u8],
        now: i64,
    ) -> Result<bool> {
        Self::enqueue_on(&self.lock(), sub_id, ev, channel, body, now)
    }

    fn enqueue_on(
        conn: &Connection,
        sub_id: &str,
        ev: &AlertEvent,
        channel: &str,
        body: &[u8],
        now: i64,
    ) -> Result<bool> {
        let n = conn.execute(
            "INSERT OR IGNORE INTO outbox
               (sub_id, event_id, event, channel, body, state, attempts, next_at, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, ?6, ?6)",
            params![sub_id, ev.event_id, ev.event, channel, body, now],
        )?;
        Ok(n == 1)
    }

    /// Queue a manual test delivery already claimed by the caller, if the minute caps
    /// have room, in one write transaction with the cap check. Returns false over a cap.
    #[allow(clippy::too_many_arguments)]
    fn enqueue_claimed(
        &self,
        sub_id: &str,
        ev: &AlertEvent,
        channel: &str,
        body: &[u8],
        now: i64,
        token: &str,
        until: i64,
    ) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if in_use(&tx, now, Some(sub_id))? >= RATE_PER_SUBSCRIPTION
            || in_use(&tx, now, None)? >= RATE_GLOBAL
        {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO outbox
               (sub_id, event_id, event, channel, body, state, attempts, next_at, created_at, updated_at,
                claim_token, claimed_until)
             VALUES (?1, ?2, ?3, ?4, ?5, 'pending', 0, ?6, ?6, ?6, ?7, ?8)",
            params![sub_id, ev.event_id, ev.event, channel, body, now, token, until],
        )?;
        tx.commit()?;
        Ok(true)
    }

    fn row(r: &rusqlite::Row<'_>) -> rusqlite::Result<OutboxRow> {
        let next_ms: i64 = r.get(7)?;
        let created_ms: i64 = r.get(8)?;
        Ok(OutboxRow {
            id: r.get(0)?,
            sub_id: r.get(1)?,
            event_id: r.get(2)?,
            event: r.get(3)?,
            channel: r.get(4)?,
            state: r.get(5)?,
            attempts: r.get(6)?,
            next_at: fmt_ts(next_ms),
            created_at: fmt_ts(created_ms),
            last_status: r.get(9)?,
            last_error: r.get(10)?,
            body: r.get(11)?,
        })
    }

    const COLUMNS: &'static str = "id, sub_id, event_id, event, channel, state, attempts, next_at, created_at, last_status, last_error, body";

    /// Every outbox row, newest first, at most `limit`.
    pub fn outbox(&self, limit: u32) -> Result<Vec<OutboxRow>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM outbox ORDER BY id DESC LIMIT ?1",
            Self::COLUMNS
        ))?;
        let rows = stmt.query_map([limit], Self::row)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// The outbox row of one subscription and event, if queued.
    fn queued(&self, sub_id: &str, event_id: &str) -> Result<Option<OutboxRow>> {
        let conn = self.lock();
        Ok(conn
            .query_row(
                &format!(
                    "SELECT {} FROM outbox WHERE sub_id = ?1 AND event_id = ?2",
                    Self::COLUMNS
                ),
                params![sub_id, event_id],
                Self::row,
            )
            .optional()?)
    }

    /// Claim the next due delivery for one sender until `now + lease_ms`, in one
    /// immediate transaction, so two dispatchers never send the same row. Rows of a
    /// subscription in `paused` are not looked at. A row of a subscription in `active`
    /// takes one slot of the rate caps (attempts logged in the last minute plus live
    /// claims); over a cap it is put off a minute instead. Rows of any other subscription
    /// are claimed so the caller can fail them.
    fn claim(
        &self,
        now: i64,
        lease_ms: i64,
        active: &[String],
        paused: &[String],
        native_routes: &Value,
        wake: bool,
    ) -> Result<Claim> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let paused_json = serde_json::to_string(paused).unwrap_or_else(|_| "[]".into());
        let selected = tx
            .query_row(
                &format!(
                    "WITH due AS (
                        SELECT *, CASE WHEN channel = 'webhook' THEN sub_id ELSE COALESCE((
                            SELECT candidate.value
                            FROM json_each(CAST(body AS TEXT), '$._subscriptions') candidate
                            JOIN json_each(?3) route ON route.key = candidate.value
                            WHERE json_extract(route.value, '$.recipient') =
                                  json_extract(CAST(body AS TEXT), '$._recipient')
                              AND channel IN (SELECT value FROM json_each(route.value, '$.channels'))
                            ORDER BY candidate.key LIMIT 1
                        ), sub_id) END AS route_id
                        FROM outbox
                        WHERE state = 'pending' AND next_at <= ?1
                          AND (claimed_until IS NULL OR claimed_until <= ?1)
                          AND (?4 OR channel != 'wake')
                    )
                    SELECT {}, route_id FROM due
                     WHERE route_id NOT IN (SELECT value FROM json_each(?2))
                     ORDER BY next_at, id LIMIT 1",
                    Self::COLUMNS
                ),
                params![now, paused_json, native_routes.to_string(), wake],
                |row| Ok((Self::row(row)?, row.get::<_, String>(12)?)),
            )
            .optional()?;
        let Some((mut row, route)) = selected else {
            return Ok(Claim::Nothing);
        };
        if route != row.sub_id {
            let mut body: Value = serde_json::from_slice(&row.body)?;
            body["subscription"] = json!(route);
            row.body = serde_json::to_vec(&body)?;
            row.sub_id = route;
            tx.execute(
                "UPDATE outbox SET sub_id = ?2, body = ?3 WHERE id = ?1",
                params![row.id, row.sub_id, row.body],
            )?;
        }
        if active.contains(&row.sub_id)
            && (in_use(&tx, now, Some(&row.sub_id))? >= RATE_PER_SUBSCRIPTION
                || in_use(&tx, now, None)? >= RATE_GLOBAL)
        {
            tx.execute(
                "UPDATE outbox SET next_at = ?2 WHERE id = ?1",
                params![row.id, now + 60_000],
            )?;
            tx.commit()?;
            return Ok(Claim::Deferred);
        }
        let token = random_hex(16)?;
        tx.execute(
            "UPDATE outbox SET claim_token = ?2, claimed_until = ?3 WHERE id = ?1",
            params![row.id, token, now + lease_ms],
        )?;
        tx.commit()?;
        Ok(Claim::Row(Box::new(row), token))
    }

    /// Deliveries still waiting to be sent.
    fn waiting(&self) -> Result<i64> {
        Ok(self.lock().query_row(
            "SELECT COUNT(*) FROM outbox WHERE state = 'pending'",
            [],
            |r| r.get(0),
        )?)
    }

    /// Record one attempt under the claim `token`: `delivered`, `retry` (pending again at
    /// `next_at`) or `failed`. Returns false, changing nothing, when the claim is no longer
    /// this sender's (it lapsed and another dispatcher took the row over).
    #[allow(clippy::too_many_arguments)]
    fn settle(
        &self,
        row: &OutboxRow,
        token: &str,
        now: i64,
        next_at: i64,
        outcome: &str,
        status: Option<u16>,
        error: Option<&str>,
    ) -> Result<bool> {
        let state = match outcome {
            "delivered" => "delivered",
            "retry" => "pending",
            _ => "failed",
        };
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE outbox SET state = ?2, attempts = attempts + 1, next_at = ?3, updated_at = ?4,
               last_status = ?5, last_error = ?6, claim_token = NULL, claimed_until = NULL
             WHERE id = ?1 AND claim_token = ?7",
            params![row.id, state, next_at, now, status, error, token],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO delivery_log (at, sub_id, event_id, event, channel, attempt, outcome, http_status)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![now, row.sub_id, row.event_id, row.event, row.channel, row.attempts + 1, outcome, status],
        )?;
        tx.commit()?;
        Ok(true)
    }

    /// Give a claimed row back unsent, as it was: no attempt is counted or logged.
    fn release(&self, row: &OutboxRow, token: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE outbox SET claim_token = NULL, claimed_until = NULL
             WHERE id = ?1 AND claim_token = ?2",
            params![row.id, token],
        )?;
        Ok(())
    }

    /// The delivery log, newest first.
    pub fn log(&self, sub_id: Option<&str>, limit: u32) -> Result<Vec<LogLine>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT at, sub_id, event_id, event, channel, attempt, outcome, http_status
             FROM delivery_log WHERE (?1 IS NULL OR sub_id = ?1) ORDER BY seq DESC LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![sub_id, limit], |r| {
            Ok(LogLine {
                at: fmt_ts(r.get(0)?),
                subscription: r.get(1)?,
                event_id: r.get(2)?,
                event: r.get(3)?,
                channel: r.get(4)?,
                attempt: r.get(5)?,
                outcome: r.get(6)?,
                http_status: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Health of every subscription that has outbox rows, by subscription id.
    pub fn health(&self) -> Result<BTreeMap<String, SubscriptionHealth>> {
        let conn = self.lock();
        let mut out: BTreeMap<String, SubscriptionHealth> = BTreeMap::new();
        let mut stmt = conn.prepare(
            "SELECT sub_id, state, COUNT(*), MIN(created_at) FROM outbox GROUP BY sub_id, state",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
                r.get::<_, i64>(3)?,
            ))
        })?;
        for row in rows {
            let (sub, state, n, oldest) = row?;
            let h = out.entry(sub).or_default();
            match state.as_str() {
                "pending" => {
                    h.pending = n;
                    h.oldest_pending_ms = Some(oldest);
                    h.oldest_pending = Some(fmt_ts(oldest));
                }
                "failed" => h.failed = n,
                _ => h.delivered = n,
            }
        }
        // The current run of failures: failed or retried attempts after the last delivery.
        let mut stmt = conn.prepare(
            "SELECT l.sub_id, MIN(l.at), (SELECT outcome FROM delivery_log WHERE sub_id = l.sub_id AND outcome != 'read' ORDER BY seq DESC LIMIT 1)
             FROM delivery_log l
             WHERE l.outcome NOT IN ('delivered', 'read')
               AND l.seq > COALESCE((SELECT MAX(seq) FROM delivery_log d WHERE d.sub_id = l.sub_id AND d.outcome = 'delivered'), 0)
             GROUP BY l.sub_id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (sub, since, last) = row?;
            let h = out.entry(sub).or_default();
            h.failing_since_ms = Some(since);
            h.failing_since = Some(fmt_ts(since));
            h.last_outcome = last;
        }
        let mut stmt = conn.prepare(
            "SELECT sub_id, outcome FROM delivery_log WHERE seq IN (SELECT MAX(seq) FROM delivery_log GROUP BY sub_id)",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (sub, outcome) = row?;
            out.entry(sub).or_default().last_outcome = Some(outcome);
        }
        Ok(out)
    }

    /// Mint an emitter key for `name`. The key is returned once; only its hash is kept.
    pub fn add_emitter(&self, name: &str, now: i64) -> Result<EmitterKey> {
        valid_label(name)?;
        let key = format!("aek_{}", random_hex(24)?);
        let n = self.lock().execute(
            "INSERT OR IGNORE INTO emitters (name, key_hash, created_at) VALUES (?1, ?2, ?3)",
            params![name, sha256_hex(key.as_bytes()), now],
        )?;
        if n == 0 {
            return Err(Error::Conflict(format!(
                "an emitter named {name} exists; remove it first to mint a new key"
            )));
        }
        Ok(EmitterKey {
            name: name.into(),
            key,
        })
    }

    pub fn remove_emitter(&self, name: &str) -> Result<()> {
        let n = self
            .lock()
            .execute("DELETE FROM emitters WHERE name = ?1", [name])?;
        if n == 0 {
            return Err(Error::NotFound(format!("no emitter {name:?}")));
        }
        Ok(())
    }

    /// Emitter names and when they were made (RFC 3339).
    pub fn emitters(&self) -> Result<Vec<(String, String)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT name, created_at FROM emitters ORDER BY name")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, fmt_ts(r.get(1)?))))?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn emitter_for(&self, key: &str) -> Result<String> {
        let hash = sha256_hex(key.trim().as_bytes());
        let conn = self.lock();
        let mut stmt = conn.prepare("SELECT name, key_hash FROM emitters")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (name, stored) = row?;
            if secrets_eq(&stored, &hash) {
                return Ok(name);
            }
        }
        Err(Error::Forbidden(
            "the key in ANOTHER_EMIT_KEY is not an emitter key of this home; the owner mints one with `another event emitter add NAME --owner`".into(),
        ))
    }

    /// Drop delivered and failed rows and log lines older than [`KEEP_MS`].
    fn prune(&self, now: i64) -> Result<()> {
        let conn = self.lock();
        conn.execute(
            "DELETE FROM outbox WHERE state != 'pending' AND updated_at < ?1",
            [now - KEEP_MS],
        )?;
        conn.execute("DELETE FROM delivery_log WHERE at < ?1", [now - KEEP_MS])?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------------------
// Delivery
// ---------------------------------------------------------------------------------------

/// What a webhook POST came back with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PostOutcome {
    /// The HTTP status.
    Status(u16),
    /// No response: connection refused, timeout, TLS failure. The text has no URL.
    Error(String),
}

/// Sends a webhook. The daemon's implementation uses the shared HTTP client policy (no
/// redirects); tests inject their own.
pub trait WebhookSender {
    fn post(
        &self,
        url: &str,
        headers: &[(&str, String)],
        body: &[u8],
        timeout: Duration,
    ) -> PostOutcome;

    /// Submit one native wake. A transport that may have typed the line must return
    /// Unknown instead of No, so the dispatcher does not type it again.
    fn wake(&self, _store: &Store, _agent: &str, _line: &str) -> crate::Tri {
        crate::Tri::No
    }

    fn wake_enabled(&self) -> bool {
        true
    }
}

const WAKE_STARTED: &str = "wake submission started; delivery could not be confirmed";

/// One bounded, single-line notice for a hook or transport.
pub fn native_line(body: &Value) -> String {
    let fields = [
        "event", "status", "plugin", "agent", "item", "pr", "lane", "subject", "summary",
        "event_id",
    ];
    let details = fields
        .iter()
        .filter_map(|field| body[*field].as_str())
        .collect::<Vec<_>>();
    crate::single_line(&format!("Another alert: {}", details.join(" | ")), 600)
}

fn native_body(sub: &Subscription, ev: &AlertEvent, candidates: &[&str]) -> Result<Vec<u8>> {
    let mut body: Value = serde_json::from_slice(&webhook_body(&sub.id, ev))?;
    body["_recipient"] = json!(sub.subscriber);
    body["_subscriptions"] = json!(candidates);
    Ok(serde_json::to_vec(&body)?)
}

/// Retry policy. Times are milliseconds.
#[derive(Debug, Clone, Copy)]
pub struct RetryPolicy {
    /// First retry after about this long.
    pub base_ms: i64,
    /// No wait is longer than this.
    pub cap_ms: i64,
    /// Attempts before a delivery is recorded as failed.
    pub max_attempts: i64,
    /// One POST's deadline.
    pub timeout: Duration,
}

impl Default for RetryPolicy {
    fn default() -> Self {
        RetryPolicy {
            base_ms: 5_000,
            cap_ms: 5 * 60 * 1000,
            max_attempts: 8,
            timeout: Duration::from_secs(10),
        }
    }
}

impl RetryPolicy {
    /// The wait after attempt number `attempt` (1 is the first) failed: exponential from
    /// `base_ms`, capped at `cap_ms`, with jitter taking it to between half and all of
    /// that. `jitter` is in 0.0..=1.0.
    pub fn backoff(&self, attempt: i64, jitter: f64) -> i64 {
        let shift = (attempt - 1).clamp(0, 30) as u32;
        let full = self.base_ms.saturating_mul(1i64 << shift).min(self.cap_ms);
        let jitter = jitter.clamp(0.0, 1.0);
        full / 2 + ((full / 2) as f64 * jitter) as i64
    }
}

/// A jitter source in 0.0..=1.0.
pub fn system_jitter() -> f64 {
    let bytes = crate::crypto::random_bytes(2).unwrap_or_else(|_| vec![0x80, 0]);
    f64::from(u16::from_le_bytes([bytes[0], bytes[1]])) / f64::from(u16::MAX)
}

/// Deliveries of one subscription (or of all, for `None`) that count against the minute
/// caps at `now`: attempts logged in the last minute plus claims still live.
fn in_use(conn: &Connection, now: i64, sub: Option<&str>) -> Result<u32> {
    let n: i64 = conn.query_row(
        "SELECT (SELECT COUNT(*) FROM delivery_log
                  WHERE at >= ?1 AND outcome != 'read' AND (?3 IS NULL OR sub_id = ?3))
              + (SELECT COUNT(*) FROM outbox
                  WHERE claimed_until > ?2 AND (?3 IS NULL OR sub_id = ?3))",
        params![now - 60_000, now, sub],
        |r| r.get(0),
    )?;
    Ok(u32::try_from(n).unwrap_or(u32::MAX))
}

/// What [`AlertStore::claim`] found.
enum Claim {
    /// This row is the caller's to send until the claim deadline, under this token.
    Row(Box<OutboxRow>, String),
    /// A row was over a rate cap and was put off a minute.
    Deferred,
    /// Nothing is due.
    Nothing,
}

/// What one dispatcher pass did.
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct PassReport {
    pub events_read: usize,
    pub queued: usize,
    pub delivered: usize,
    pub retried: usize,
    pub failed: usize,
    pub deferred: usize,
    /// Problems that stopped part of the pass (a subscription file that does not parse).
    pub problems: Vec<String>,
}

/// The dispatcher: reads new events, queues them for matching subscriptions, delivers what
/// is due.
pub struct Dispatcher<'a> {
    pub home: &'a Path,
    pub sender: &'a dyn WebhookSender,
    pub policy: RetryPolicy,
    pub jitter: &'a dyn Fn() -> f64,
}

type Attempt = (&'static str, Option<u16>, Option<String>, bool);

impl Dispatcher<'_> {
    /// One pass. Never fails on a single delivery; an error here is the alerts database
    /// or the event log itself.
    pub fn pass(&self, store: &Store) -> Result<PassReport> {
        self.pass_with_probe(store, &crate::detectors::SystemProbe)
    }

    /// [`Dispatcher::pass`], with the detectors reading the host from `probe`.
    pub fn pass_with_probe(
        &self,
        store: &Store,
        probe: &dyn crate::detectors::HostProbe,
    ) -> Result<PassReport> {
        let alerts = AlertStore::open(self.home)?;
        let mut report = PassReport::default();
        let now = store.now();
        let subs = match self.subscriptions_now(&alerts)? {
            Ok(subs) => subs,
            Err(problem) => {
                report.problems.push(problem);
                return Ok(report);
            }
        };
        self.fan_out(store, &alerts, &subs, probe, now, &mut report)?;
        self.deliver(store, &alerts, &mut report)?;
        alerts.prune(now)?;
        Ok(report)
    }

    /// The subscriptions as the file says now, or the problem that stops delivery.
    /// Without the subscriptions nothing can be matched or delivered, and a missing
    /// subscription must not be read as a removed one: the file may be mid-edit. A missing
    /// file while deliveries wait is the same (removing a subscription rewrites the file),
    /// so nothing is settled until it is back. The read itself tells a missing file apart.
    fn subscriptions_now(
        &self,
        alerts: &AlertStore,
    ) -> Result<std::result::Result<Vec<Subscription>, String>> {
        Ok(match read_subscriptions(self.home) {
            Ok(Some(subs)) => Ok(subs),
            Ok(None) if alerts.waiting()? > 0 => Err(missing_file_problem(self.home)),
            Ok(None) => Ok(Vec::new()),
            Err(e) => Err(e.to_string()),
        })
    }

    fn fan_out(
        &self,
        store: &Store,
        alerts: &AlertStore,
        subs: &[Subscription],
        probe: &dyn crate::detectors::HostProbe,
        now: i64,
        report: &mut PassReport,
    ) -> Result<()> {
        let cursor = match alerts.meta("cursor")? {
            Some(c) => c.parse::<i64>().unwrap_or(0),
            None => {
                // First pass on this home: start at the end of the log, so turning
                // alerting on does not replay history.
                store.read(|conn| {
                    Ok(
                        conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |r| {
                            r.get::<_, i64>(0)
                        })?,
                    )
                })?
            }
        };
        let (rows, alerts_of): (Vec<LogRow>, Vec<Option<AlertEvent>>) = store.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT seq, event_id, ts, actor, kind, payload, node_id = ?3 FROM events
                 WHERE seq > ?1 ORDER BY seq LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![cursor, EVENTS_PER_PASS, store.node_id()], |r| {
                    Ok(LogRow {
                        seq: r.get(0)?,
                        event_id: r.get(1)?,
                        local: r.get(6)?,
                        ts: r.get(2)?,
                        actor: r.get(3)?,
                        kind: r.get(4)?,
                        payload: r.get(5)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mapped = rows.iter().map(|row| alert_of(conn, row)).collect();
            Ok((rows, mapped))
        })?;
        let mut events: Vec<AlertEvent> = alerts_of.into_iter().flatten().collect();
        // Attention episodes are marked seen in the same transaction that queues their
        // alerts, so a stop between the two cannot lose one.
        let mut conn = alerts.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let current: Option<String> = tx
            .query_row("SELECT value FROM meta WHERE key = 'cursor'", [], |row| {
                row.get(0)
            })
            .optional()?;
        if current
            .as_deref()
            .is_some_and(|saved| saved.parse::<i64>().unwrap_or(0) != cursor)
        {
            return Ok(());
        }
        report.events_read = rows.len();
        events.extend(self.attention_changes(store, &tx, now)?);
        // Detectors run only for the types an active subscription asks for, and their
        // episodes are recorded in this same transaction as the alerts they queue.
        let wanted: BTreeSet<&str> = crate::detectors::DETECTOR_TYPES
            .iter()
            .copied()
            .filter(|ty| {
                subs.iter()
                    .any(|s| !s.paused && s.events.iter().any(|e| e == ty))
            })
            .collect();
        if wanted.contains("agent.stale") {
            let seen: Vec<(String, i64)> = rows
                .iter()
                .filter(|r| r.local)
                .map(|r| (r.actor.clone(), r.ts))
                .collect();
            crate::detectors::note_actors(&tx, &seen)?;
        }
        if wanted.is_empty() {
            crate::detectors::forget(&tx)?;
        } else {
            match crate::detectors::load_config(self.home) {
                Ok(cfg) => events.extend(crate::detectors::sample(
                    store, &tx, &cfg, probe, &wanted, now,
                )?),
                // A detector file that does not load stops the detectors, not delivery.
                Err(e) => report.problems.push(e.to_string()),
            }
        }
        for ev in &events {
            let mut native_targets = BTreeMap::<_, (&AlertChannel, Vec<&Subscription>)>::new();
            for sub in subs.iter().filter(|s| s.wants(ev)) {
                for channel in &sub.channels {
                    if matches!(channel, AlertChannel::Wake) && ev.source == "plugin" {
                        continue;
                    }
                    if matches!(channel, AlertChannel::Webhook { .. }) {
                        let body = webhook_body(&sub.id, ev);
                        if AlertStore::enqueue_on(&tx, &sub.id, ev, channel.name(), &body, now)? {
                            report.queued += 1;
                        }
                    } else {
                        let (_, candidates) = native_targets
                            .entry((sub.subscriber.as_str(), channel.name()))
                            .or_insert_with(|| (channel, Vec::new()));
                        if candidates
                            .last()
                            .is_none_or(|previous| previous.id != sub.id)
                        {
                            candidates.push(sub);
                        }
                    }
                }
            }
            for (channel, candidates) in native_targets.into_values() {
                let sub = candidates[0];
                let candidate_ids: Vec<_> = candidates
                    .iter()
                    .map(|candidate| candidate.id.as_str())
                    .collect();
                let body = native_body(sub, ev, &candidate_ids)?;
                if AlertStore::enqueue_on(&tx, &sub.id, ev, channel.name(), &body, now)? {
                    report.queued += 1;
                }
            }
        }
        let through = rows.last().map_or(cursor, |last| last.seq);
        AlertStore::set_meta(&tx, "cursor", &through.to_string())?;
        tx.commit()?;
        Ok(())
    }

    /// Sessions whose attention reason changed to one that needs someone since the last
    /// pass: `agent.blocked` for blocked, `agent.needs_owner` for the other reasons of
    /// `another needs`. The id is stable for one episode, so a restart does not repeat it.
    fn attention_changes(
        &self,
        store: &Store,
        tx: &Connection,
        now: i64,
    ) -> Result<Vec<AlertEvent>> {
        let sessions = store.transport_sessions()?;
        let mut out = Vec::new();
        for row in &sessions {
            let reason = crate::transport::attention_reason(row, now);
            let seen: Option<Option<String>> = tx
                .query_row(
                    "SELECT reason FROM attention_seen WHERE agent_id = ?1 AND session_id = ?2",
                    params![row.agent_id, row.session_id],
                    |r| r.get(0),
                )
                .optional()?;
            let before = seen.clone().flatten();
            if before.as_deref() == reason {
                continue;
            }
            let since = row.attention_since.unwrap_or(now);
            tx.execute(
                "INSERT INTO attention_seen (agent_id, session_id, reason, since) VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(agent_id, session_id) DO UPDATE SET reason = excluded.reason, since = excluded.since",
                params![row.agent_id, row.session_id, reason, since],
            )?;
            let Some(reason) = reason else { continue };
            let event = if reason == "blocked" {
                "agent.blocked"
            } else {
                "agent.needs_owner"
            };
            let id = sha256_hex(
                format!(
                    "{}\n{}\n{}\n{}",
                    row.agent_id, row.session_id, reason, since
                )
                .as_bytes(),
            );
            out.push(AlertEvent {
                event: event.into(),
                event_id: format!("attn_{}", &id[..26]),
                ts_ms: now,
                pane: Some(format!("{} {}", row.transport, row.target)),
                status: Some(reason.to_string()),
                agent: Some(row.agent.clone()),
                project: project_of(&row.agent),
                source: "another".into(),
                ..Default::default()
            });
        }
        Ok(out)
    }

    /// How long a claimed delivery is the claimant's: one POST's deadline plus a minute.
    /// A dispatcher that stops mid-send leaves the row to the next one after this.
    fn lease_ms(&self) -> i64 {
        i64::try_from(self.policy.timeout.as_millis()).unwrap_or(i64::MAX / 2) + 60_000
    }

    fn deliver(&self, store: &Store, alerts: &AlertStore, report: &mut PassReport) -> Result<()> {
        for _ in 0..DELIVERIES_PER_PASS {
            // The file is read for every delivery: the owner may add, pause or remove a
            // subscription while an earlier request of this pass is in flight.
            let subs = match self.subscriptions_now(alerts)? {
                Ok(subs) => subs,
                Err(problem) => {
                    report.problems.push(problem);
                    break;
                }
            };
            let active: Vec<String> = subs
                .iter()
                .filter(|s| !s.paused)
                .map(|s| s.id.clone())
                .collect();
            let paused: Vec<String> = subs
                .iter()
                .filter(|s| s.paused)
                .map(|s| s.id.clone())
                .collect();
            let native_routes: serde_json::Map<String, Value> = subs
                .iter()
                .filter(|sub| !sub.paused)
                .filter_map(|sub| {
                    let channels: Vec<_> = sub
                        .channels
                        .iter()
                        .filter(|channel| !matches!(channel, AlertChannel::Webhook { .. }))
                        .map(AlertChannel::name)
                        .collect();
                    (!channels.is_empty()).then(|| {
                        (
                            sub.id.clone(),
                            json!({"recipient": sub.subscriber, "channels": channels}),
                        )
                    })
                })
                .collect();
            let (row, token) = match alerts.claim(
                store.now(),
                self.lease_ms(),
                &active,
                &paused,
                &Value::Object(native_routes),
                self.sender.wake_enabled(),
            )? {
                Claim::Row(row, token) => (*row, token),
                Claim::Deferred => {
                    report.deferred += 1;
                    continue;
                }
                Claim::Nothing => break,
            };
            // Decided against the file as it is after the claim, so a subscription added
            // (and its row queued) since the read above is not taken for a removed one.
            let subs = match self.subscriptions_now(alerts)? {
                Ok(subs) => subs,
                Err(problem) => {
                    alerts.release(&row, &token)?;
                    report.problems.push(problem);
                    break;
                }
            };
            let sub = subs.iter().find(|s| s.id == row.sub_id);
            // Paused now: not sent. Active now but not when claimed: the claim took no
            // slot of the rate caps, so it is given back and the next claim, made against
            // the file as it is now, reserves one or defers the row.
            if sub.is_some_and(|s| s.paused || !active.contains(&s.id)) {
                alerts.release(&row, &token)?;
                continue;
            }
            let Some(sub) = sub else {
                // The subscription was removed: nothing to deliver to.
                let now = store.now();
                if alerts.settle(
                    &row,
                    &token,
                    now,
                    now,
                    "failed",
                    None,
                    Some("subscription removed"),
                )? {
                    report.failed += 1;
                }
                continue;
            };
            let Some(channel) = sub.channels.iter().find(|c| c.name() == row.channel) else {
                let now = store.now();
                if alerts.settle(
                    &row,
                    &token,
                    now,
                    now,
                    "failed",
                    None,
                    Some("channel removed"),
                )? {
                    report.failed += 1;
                }
                continue;
            };
            let (outcome, status, error, retry) =
                self.attempt(store, alerts, sub, channel, &row, &token)?;
            // Times from the answer, not the start of the pass: a slow answer does not
            // use up the wait before the retry.
            let now = store.now();
            let attempt = row.attempts + 1;
            if outcome == "delivered" {
                if alerts.settle(&row, &token, now, now, "delivered", status, None)? {
                    report.delivered += 1;
                }
            } else if retry && attempt < self.policy.max_attempts {
                let wait = self.policy.backoff(attempt, (self.jitter)());
                if alerts.settle(
                    &row,
                    &token,
                    now,
                    now + wait,
                    "retry",
                    status,
                    error.as_deref(),
                )? {
                    report.retried += 1;
                }
            } else if alerts.settle(&row, &token, now, now, "failed", status, error.as_deref())? {
                report.failed += 1;
                // The failure is an event, not an error of the command that caused the alert.
                let _ = store.emit_alert_record(
                    "system",
                    DELIVERY_FAILED_KIND,
                    json!({
                        "subscription": row.sub_id,
                        "label": sub.label,
                        "event_id": row.event_id,
                        "event": row.event,
                        "channel": row.channel,
                        "attempts": attempt,
                        "http_status": status,
                        "error": error,
                    }),
                );
            }
        }
        Ok(())
    }

    /// One attempt: (outcome, HTTP status, error, whether to retry).
    fn attempt(
        &self,
        store: &Store,
        alerts: &AlertStore,
        sub: &Subscription,
        channel: &AlertChannel,
        row: &OutboxRow,
        token: &str,
    ) -> Result<Attempt> {
        Ok(match channel {
            AlertChannel::Webhook { url, secret_file } => {
                if let Err(e) = check_webhook_url(url) {
                    return Ok(("failed", None, Some(e.to_string()), false));
                }
                // A secret that cannot be read, or has loosened permissions, is retried:
                // the owner may fix the file before the attempts run out.
                let secret = match read_secret(secret_file) {
                    Ok(secret) => secret,
                    Err(e) => return Ok(("failed", None, Some(e.to_string()), true)),
                };
                let headers = [
                    ("Content-Type", "application/json".to_string()),
                    ("X-Hub-Signature-256", signature_header(&secret, &row.body)),
                    ("X-Another-Event", row.event.clone()),
                    ("X-Another-Delivery", row.event_id.clone()),
                ];
                match self
                    .sender
                    .post(url, &headers, &row.body, self.policy.timeout)
                {
                    PostOutcome::Status(code) if (200..300).contains(&code) => {
                        ("delivered", Some(code), None, false)
                    }
                    PostOutcome::Status(code) if (300..400).contains(&code) => (
                        "failed",
                        Some(code),
                        Some("redirect refused: webhooks do not follow redirects".into()),
                        false,
                    ),
                    PostOutcome::Status(code) => {
                        let retry = code == 408 || code == 429 || code >= 500;
                        ("failed", Some(code), Some(format!("HTTP {code}")), retry)
                    }
                    PostOutcome::Error(e) => ("failed", None, Some(e), true),
                }
            }
            native => {
                if !store.agent(&sub.subscriber).is_ok_and(|agent| {
                    agent.node_id == store.node_id() && agent.address == sub.subscriber
                }) {
                    return Ok((
                        "failed",
                        None,
                        Some("native alert recipient is unavailable".into()),
                        true,
                    ));
                }
                let mut body: Value =
                    serde_json::from_slice(&row.body).map_err(|_| invalid("invalid alert body"))?;
                let fields = body
                    .as_object_mut()
                    .ok_or_else(|| invalid("invalid alert body"))?;
                let recipient = fields.remove("_recipient");
                if recipient.as_ref().and_then(Value::as_str) != Some(sub.subscriber.as_str()) {
                    return Ok((
                        "failed",
                        None,
                        Some("native alert recipient changed".into()),
                        false,
                    ));
                }
                fields.remove("_subscriptions");
                let line = native_line(&body);
                match native {
                    AlertChannel::Inbox => match store.deliver_inbox_alert(
                        &sub.subscriber,
                        &row.event_id,
                        line,
                        serde_json::to_vec(&body)?,
                    ) {
                        Ok(()) => ("delivered", None, None, false),
                        Err(_) => (
                            "failed",
                            None,
                            Some("could not deliver inbox alert".into()),
                            true,
                        ),
                    },
                    AlertChannel::Hook | AlertChannel::Mcp => ("delivered", None, None, false),
                    AlertChannel::Wake => {
                        if row.last_error.as_deref() == Some(WAKE_STARTED) || alerts.lock().execute(
                            "UPDATE outbox SET last_error = ?3 WHERE id = ?1 AND claim_token = ?2",
                            params![row.id, token, WAKE_STARTED],
                        )? == 0 {
                            return Ok(("failed", None, Some(WAKE_STARTED.into()), false));
                        }
                        match self.sender.wake(store, &sub.subscriber, &line) {
                            crate::Tri::Yes => ("delivered", None, None, false),
                            crate::Tri::No => (
                                "failed",
                                None,
                                Some("no idle identified wake target accepted the alert".into()),
                                true,
                            ),
                            crate::Tri::Unknown => {
                                ("failed", None, Some(WAKE_STARTED.into()), false)
                            }
                        }
                    }
                    AlertChannel::Webhook { .. } => unreachable!(),
                }
            }
        })
    }

    /// Send a signed `alert.test` to one subscription's webhook and log it.
    pub fn test(&self, store: &Store, which: &str) -> Result<LogLine> {
        let sub = find_subscription(self.home, which)?;
        let alerts = AlertStore::open(self.home)?;
        let now = store.now();
        let ev = AlertEvent {
            event: "alert.test".into(),
            event_id: format!("test_{}", crate::store::new_id().to_ascii_lowercase()),
            ts_ms: now,
            status: Some("test".into()),
            source: "another".into(),
            ..Default::default()
        };
        let channel = sub
            .channels
            .iter()
            .find(|channel| matches!(channel, AlertChannel::Webhook { .. }))
            .ok_or_else(|| invalid("the subscription has no webhook to test"))?;
        let body = webhook_body(&sub.id, &ev);
        // Queued already claimed, so no dispatcher sends it too, and under the same minute
        // caps as every other delivery.
        let token = random_hex(16)?;
        if !alerts.enqueue_claimed(
            &sub.id,
            &ev,
            channel.name(),
            &body,
            now,
            &token,
            now + self.lease_ms(),
        )? {
            return Err(Error::Conflict(format!(
                "subscription {} or alerting as a whole reached its deliveries for this minute ({RATE_PER_SUBSCRIPTION} per subscription, {RATE_GLOBAL} in all); try again in a minute",
                sub.label
            )));
        }
        let row = alerts
            .queued(&sub.id, &ev.event_id)?
            .ok_or_else(|| invalid("the test delivery was not queued"))?;
        let (outcome, status, error, _) =
            self.attempt(store, &alerts, &sub, channel, &row, &token)?;
        let after = store.now();
        alerts.settle(
            &row,
            &token,
            after,
            after,
            outcome,
            status,
            error.as_deref(),
        )?;
        let mut line = alerts
            .log(Some(&sub.id), 1)?
            .into_iter()
            .next()
            .ok_or_else(|| invalid("the test delivery was not logged"))?;
        if outcome != "delivered" {
            if let Some(e) = error {
                line.outcome = format!("failed: {e}");
            }
        }
        Ok(line)
    }
}

/// Doctor and needs findings about alerting, read without changing anything.
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct AlertsReport {
    pub subscriptions: usize,
    /// The subscription file's problem, if it does not load.
    pub file_problem: Option<String>,
    /// `(label, problem)` for each secret file that cannot be used.
    pub secret_problems: Vec<(String, String)>,
    /// `(label, failing since RFC 3339, last outcome)`.
    pub failing: Vec<(String, String, String)>,
    /// `(label, oldest pending RFC 3339, pending count)`.
    pub stalled: Vec<(String, String, i64)>,
    pub backlog: i64,
    /// Labels failing for at least [`NEEDS_FAILING_MS`].
    pub failing_long: Vec<(String, String)>,
}

/// Read alerting's health for doctor and needs. Opens nothing for writing.
pub fn inspect(home: &Path, now: i64) -> Result<AlertsReport> {
    let mut report = AlertsReport::default();
    let mut missing = false;
    let subs = match read_subscriptions(home) {
        Ok(Some(subs)) => subs,
        Ok(None) => {
            missing = true;
            Vec::new()
        }
        Err(e) => {
            report.file_problem = Some(e.to_string());
            Vec::new()
        }
    };
    report.subscriptions = subs.len();
    for sub in &subs {
        for c in &sub.channels {
            let AlertChannel::Webhook { url, secret_file } = c else {
                continue;
            };
            if let Err(e) = check_webhook_url(url) {
                report
                    .secret_problems
                    .push((sub.label.clone(), e.to_string()));
            }
            if let Err(e) = read_secret(secret_file) {
                report
                    .secret_problems
                    .push((sub.label.clone(), e.to_string()));
            }
        }
    }
    let Some(alerts) = AlertStore::open_read_only(home)? else {
        return Ok(report);
    };
    let health = alerts.health()?;
    let label = |id: &str| {
        subs.iter()
            .find(|s| s.id == id)
            .map(|s| s.label.clone())
            .unwrap_or_else(|| id.to_string())
    };
    for (id, h) in &health {
        report.backlog += h.pending;
        if let Some(since) = h.failing_since_ms {
            let last = h.last_outcome.clone().unwrap_or_default();
            report.failing.push((label(id), fmt_ts(since), last));
            if now - since >= NEEDS_FAILING_MS {
                report.failing_long.push((label(id), fmt_ts(since)));
            }
        }
        if let Some(oldest) = h.oldest_pending_ms {
            if now - oldest >= STALLED_MS {
                report.stalled.push((label(id), fmt_ts(oldest), h.pending));
            }
        }
    }
    // The dispatcher stops on a missing file while deliveries wait; say so here too.
    if missing && report.backlog > 0 {
        report.file_problem = Some(missing_file_problem(home));
    }
    Ok(report)
}
