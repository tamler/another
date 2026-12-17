//! Activity feed: a readable projection of the event log so every peer can see who is
//! doing what. Items carry one-line summaries and ids, never message bodies.

use std::collections::BTreeMap;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::error::{Error, Result};
use crate::identity::address;
use crate::mail::{Importance, InboxQuery};
use crate::requests::RequestStatus;
use crate::store::{require_event_seq, Store};
use crate::time::fmt_ts;
use crate::tokens::TokenScope;
use crate::visibility::HoldView;

/// Coarse activity categories, derived from event kinds.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum ActivityKind {
    Mail,
    Request,
    Hold,
    Resource,
    Session,
    System,
    Federation,
    Queue,
    /// Events a sync skipped as too large to send, and their acknowledgements.
    Sync,
}

impl ActivityKind {
    pub const ALL: [ActivityKind; 9] = [
        ActivityKind::Mail,
        ActivityKind::Request,
        ActivityKind::Hold,
        ActivityKind::Resource,
        ActivityKind::Session,
        ActivityKind::System,
        ActivityKind::Federation,
        ActivityKind::Queue,
        ActivityKind::Sync,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            ActivityKind::Mail => "mail",
            ActivityKind::Request => "request",
            ActivityKind::Hold => "hold",
            ActivityKind::Resource => "resource",
            ActivityKind::Session => "session",
            ActivityKind::System => "system",
            ActivityKind::Federation => "federation",
            ActivityKind::Queue => "queue",
            ActivityKind::Sync => "sync",
        }
    }

    /// Category of an event kind such as `message.sent` or `hold.expired`.
    pub fn of_event(kind: &str) -> ActivityKind {
        match kind.split('.').next().unwrap_or_default() {
            "message" | "delivery" | "push" => ActivityKind::Mail,
            "request" => ActivityKind::Request,
            "hold" => ActivityKind::Hold,
            "resource" | "orphan" => ActivityKind::Resource,
            "session" | "agent" => ActivityKind::Session,
            "peer" | "pair" | "federation" => ActivityKind::Federation,
            "queue" => ActivityKind::Queue,
            "sync" => ActivityKind::Sync,
            _ => ActivityKind::System,
        }
    }
}

impl std::str::FromStr for ActivityKind {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        ActivityKind::ALL
            .into_iter()
            .find(|k| k.as_str() == s)
            .ok_or_else(|| {
                Error::Invalid(format!(
                    "unknown activity kind {s:?}; expected mail, request, hold, resource, session, system, federation, queue or sync"
                ))
            })
    }
}

/// Where a feed read starts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Since {
    /// Events at or after this time (ms since epoch).
    Time(i64),
    /// Events strictly after this event id (a cursor from a previous read).
    After(String),
}

impl Since {
    fn try_parse_time(raw: &str, now: i64) -> Option<i64> {
        if let Some(t) = crate::time::parse_duration(raw, true)
            .ok()
            .and_then(|secs| secs.checked_mul(1000))
            .and_then(|ms| now.checked_sub(ms))
        {
            return Some(t);
        }
        crate::time::parse_ts(raw)
    }

    /// Parse bare seconds or `15m` / `2h` / `1d` / `90s` (relative to `now`), an RFC 3339 time, or an event id.
    pub fn parse(raw: &str, now: i64) -> Result<Since> {
        let raw = raw.trim();
        if let Some(ms) = Self::try_parse_time(raw, now) {
            return Ok(Since::Time(ms));
        }
        if raw.len() == 26 && ulid::Ulid::from_string(raw).is_ok() {
            return Ok(Since::After(raw.to_ascii_uppercase()));
        }
        Err(Error::Invalid(format!(
            "invalid since {raw:?}: use a duration like 3600 (bare seconds), 90m or 2h, an RFC 3339 time, or an event id"
        )))
    }

    /// Parse bare seconds or `15m` / `2h` / `1d` / `90s` (relative to `now`), or an RFC 3339 time.
    /// Event ids are refused.
    pub fn parse_time(raw: &str, now: i64) -> Result<i64> {
        let raw = raw.trim();
        if let Some(ms) = Self::try_parse_time(raw, now) {
            return Ok(ms);
        }
        Err(Error::Invalid(format!(
            "invalid time {raw:?}: use a duration like 3600 (bare seconds), 90m or 2h, or an RFC 3339 time, not an event id"
        )))
    }
}

#[derive(Debug, Clone, Default)]
pub struct ActivityQuery {
    pub since: Option<Since>,
    /// Maximum items (default 50, at most 500).
    pub limit: u32,
    /// Only these categories (empty = all).
    pub kinds: Vec<ActivityKind>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct ActivityItem {
    pub event_id: String,
    pub ts: String,
    pub node_id: String,
    pub actor: String,
    pub category: ActivityKind,
    /// Raw event kind, e.g. `message.sent`.
    pub kind: String,
    /// One-line, human-readable description (no message bodies).
    pub summary: String,
    /// Ids of the objects involved (message_id, request_id, hold_id, ...).
    pub refs: Value,
}

/// One unread message in a digest: subject and ids, never the body.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct DigestMessage {
    pub message_id: String,
    pub thread_id: String,
    pub from: String,
    pub subject: String,
    pub importance: Importance,
    pub created_at: String,
    /// Set when this message opened a request.
    pub request_id: Option<String>,
}

/// A request the agent should claim or finish. Notes are omitted.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct DigestRequest {
    pub request_id: String,
    pub title: String,
    pub status: RequestStatus,
    pub owner: Option<String>,
    pub due_at: Option<String>,
}

/// One-call catch-up for a hosted chat app: unread subjects, open requests, recent activity.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct WhatsNew {
    pub agent: String,
    pub unread: u32,
    pub urgent_unread: u32,
    pub awaiting_ack: u32,
    /// Unread messages, newest first. Bodies are not included.
    pub messages: Vec<DigestMessage>,
    /// Open, stale and claimed requests this agent should act on.
    pub requests: Vec<DigestRequest>,
    /// Recent activity, oldest first, without routine renewals.
    pub activity: Vec<ActivityItem>,
    /// Pass back as `since` to continue the activity list.
    pub next_since: Option<String>,
    /// What to do next. When nothing is waiting, stop after reading this.
    pub next: String,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct ActivityFeed {
    /// Oldest first.
    pub items: Vec<ActivityItem>,
    /// Pass back as `since` to continue after the last item.
    pub next_since: Option<String>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AgentPresence {
    pub agent: String,
    pub program: String,
    pub status: String,
    pub last_seen_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct RequestCounts {
    pub open: u32,
    pub claimed: u32,
    pub stale: u32,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct ActivitySummary {
    pub since: String,
    pub until: String,
    /// Events in the window per category.
    pub counts: BTreeMap<String, u32>,
    /// Agents seen in the window or currently active.
    pub agents: Vec<AgentPresence>,
    pub requests: RequestCounts,
    pub live_holds: u32,
    /// Most recent notable events (deliveries and renewals left out), newest last.
    pub highlights: Vec<String>,
    /// Compact plain-text digest of the above.
    pub text: String,
}

const MAX_LIMIT: u32 = 500;
const HIGHLIGHTS: usize = 8;

/// Render one event as a feed item, looking up names the payload only references by id.
pub(crate) fn item(conn: &Connection, row: EventRow) -> Result<ActivityItem> {
    let p: Value = serde_json::from_str(&row.payload).unwrap_or(Value::Null);
    let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    let list = |k: &str| {
        p.get(k)
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .unwrap_or_default()
    };
    let actor = &row.actor;
    let (summary, refs) = match row.kind.as_str() {
        "node.created" => (
            format!("node {} created", s("display_name")),
            json!({ "node_id": s("node_id") }),
        ),
        "project.ensured" => (
            format!("project {} registered at {}", s("slug"), s("abs_path")),
            json!({ "project_id": s("project_id") }),
        ),
        "agent.registered" => (
            format!("{actor} registered ({})", s("program")),
            json!({ "agent_id": s("agent_id") }),
        ),
        "session.started" | "session.ended" => {
            let verb = if row.kind == "session.started" {
                "started"
            } else {
                "ended"
            };
            let client = p
                .get("client")
                .and_then(Value::as_str)
                .map(|c| format!(" ({c})"))
                .unwrap_or_default();
            (
                format!("{actor} {verb} a session{client}"),
                json!({ "agent_id": s("agent_id"), "session_id": p.get("session_id") }),
            )
        }
        "agent.presence" => {
            let who = agent_address(conn, &s("agent_id"))?;
            let host = p
                .get("hostname")
                .and_then(Value::as_str)
                .map(|host| format!(" host {host}"))
                .unwrap_or_default();
            let process = match (
                p.get("pid").and_then(Value::as_u64),
                p.get("started").and_then(Value::as_u64),
            ) {
                (Some(pid), Some(started)) => format!(" pid {pid} start {started}"),
                _ => " process unknown".to_string(),
            };
            (
                format!(
                    "{who} reported presence on node {}{host}{process}",
                    s("node_id")
                ),
                json!({ "agent_id": s("agent_id") }),
            )
        }
        "agent.orphaned" => {
            let who = agent_address(conn, &s("agent_id"))?;
            let raw_reason = s("reason");
            let reason = match raw_reason.as_str() {
                "pid_reused" => "pid reused",
                "pid_missing" => "pid missing",
                other if !other.is_empty() => other,
                _ => "process gone",
            };
            let held = p
                .get("held_items")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|item| item.get("summary").and_then(Value::as_str))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .filter(|text| !text.is_empty())
                .unwrap_or_else(|| "held items unknown".into());
            (
                format!("{who} appears orphaned ({reason}); held items: {held}"),
                json!({ "agent_id": s("agent_id") }),
            )
        }
        "agent.orphan_cleared" => {
            let who = agent_address(conn, &s("agent_id"))?;
            (
                format!("{who} reported presence again; the orphan flag cleared"),
                json!({ "agent_id": s("agent_id") }),
            )
        }
        "message.sent" => {
            let kind = if p.get("request_id").is_some_and(|r| !r.is_null()) {
                "request"
            } else {
                "message"
            };
            let urgency = match s("importance").as_str() {
                "urgent" => " [urgent]",
                "high" => " [high]",
                _ => "",
            };
            (
                format!(
                    "{actor} sent {kind} to {}: {}{urgency}",
                    list("to"),
                    s("subject")
                ),
                json!({ "message_id": s("message_id"), "thread_id": s("thread_id"), "request_id": p.get("request_id") }),
            )
        }
        "delivery.read" | "delivery.acked" => {
            let verb = if row.kind == "delivery.acked" {
                "acknowledged"
            } else {
                "read"
            };
            let mid = s("message_id");
            (
                format!("{actor} {verb} \"{}\"", message_subject(conn, &mid)?),
                json!({ "message_id": mid }),
            )
        }
        "request.created" => (
            format!("{actor} opened request: {}", s("title")),
            json!({ "request_id": s("request_id"), "thread_id": s("thread_id") }),
        ),
        "request.claimed" | "request.released" | "request.completed" | "request.cancelled"
        | "request.stale" | "request.updated" => {
            let rid = s("request_id");
            let title = request_title(conn, &rid)?;
            let text = match row.kind.as_str() {
                "request.claimed" => format!("{actor} claimed request: {title}"),
                "request.updated" => match p.get("due_at").and_then(Value::as_i64) {
                    Some(due) => format!(
                        "{actor} moved the deadline of request: {title} (now {})",
                        fmt_ts(due)
                    ),
                    None => format!("{actor} removed the deadline of request: {title}"),
                },
                "request.released" => format!("{actor} released request: {title}"),
                "request.completed" => format!("{actor} completed request: {title}"),
                "request.cancelled" => format!("{actor} cancelled request: {title}"),
                _ if s("reason") == "dashboard" => {
                    format!("request went stale from the local dashboard: {title}")
                }
                _ => format!("request went stale (past due): {title}"),
            };
            (text, json!({ "request_id": rid }))
        }
        "request.reminded" => {
            let rid = s("request_id");
            let title = request_title(conn, &rid)?;
            let to = agent_address(conn, &s("to"))?;
            let text = if s("kind") == "due_soon" {
                format!("reminded {to} that a request is due soon: {title}")
            } else {
                format!("told {to} that a request is overdue: {title}")
            };
            (
                text,
                json!({ "request_id": rid, "message_id": s("message_id") }),
            )
        }
        "hold.acquired" | "hold.updated" => {
            let mode = if p.get("exclusive").and_then(Value::as_bool) == Some(true) {
                "exclusive"
            } else {
                "shared"
            };
            let project = project_slug(conn, &s("project_id"))?;
            let by = if p.get("auto").and_then(Value::as_bool) == Some(true) {
                ", taken by the edit hook"
            } else {
                ""
            };
            (
                format!("{actor} holds {project}:{} ({mode}{by})", s("pattern")),
                json!({ "hold_id": s("hold_id"), "project_id": s("project_id") }),
            )
        }
        "hold.renewed" | "hold.released" => {
            let n = p
                .get("hold_ids")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let verb = if row.kind == "hold.renewed" {
                "renewed"
            } else {
                "released"
            };
            let why = match s("reason").as_str() {
                "session_end" => " at session end",
                "dashboard" => " from the local dashboard",
                _ => "",
            };
            (
                format!("{actor} {verb} {n} hold(s){why}"),
                json!({ "hold_ids": p.get("hold_ids") }),
            )
        }
        "hold.blocked" => {
            let first = p
                .get("conflicts")
                .and_then(Value::as_array)
                .and_then(|a| a.first())
                .cloned()
                .unwrap_or(Value::Null);
            let c = |k: &str| {
                first
                    .get(k)
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string()
            };
            // A remote caller's feed drops the holder of a hold its token may not see.
            let holder = match first.get("holder").and_then(Value::as_str) {
                Some(holder) => holder.to_string(),
                None if first.is_object() => "another agent in this checkout".to_string(),
                None => String::new(),
            };
            let hold_id = match first.get("hold_id") {
                Some(id) => id.clone(),
                None if first.is_object() => Value::Null,
                None => json!(""),
            };
            (
                format!(
                    "{actor} was stopped editing {}:{} (held by {holder})",
                    s("project"),
                    c("path"),
                ),
                json!({ "project_id": s("project_id"), "hold_id": hold_id }),
            )
        }
        "push.notified" => {
            let n = p
                .get("message_ids")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let when = if s("channel") == "post_tool" {
                "mid-task"
            } else if s("channel") == "stop" {
                "when it went idle"
            } else {
                "at a prompt"
            };
            (
                format!("{actor} was told about {n} new message(s) {when}"),
                json!({ "message_ids": p.get("message_ids") }),
            )
        }
        "push.woke" => {
            let what = if s("outcome") == "sent" {
                "woke"
            } else {
                "could not wake"
            };
            (
                format!("{what} {actor} in {} {}", s("via"), s("target")),
                json!({ "message_ids": p.get("message_ids") }),
            )
        }
        "transport.wake" => {
            let text = match s("outcome").as_str() {
                "started" => format!("woke {actor}"),
                "not_started" => format!("woke {actor} but it did not start working"),
                "unconfirmed" => format!("sent a wake to {actor}; not confirmed"),
                "refused_blocked" => format!("did not wake {actor}: waiting on a person"),
                "gone" => format!("did not wake {actor}: no such session"),
                _ => format!("could not wake {actor}"),
            };
            (text, json!({ "message_ids": p.get("message_ids") }))
        }
        "transport.gone" => (
            format!("{actor}'s session in {} is gone", s("transport")),
            json!({ "session_id": s("session_id") }),
        ),
        "hold.expired" => {
            let who = agent_address(conn, &s("agent_id"))?;
            (
                format!("hold on {} by {who} expired", s("pattern")),
                json!({ "hold_id": s("hold_id") }),
            )
        }
        "resource.registered" => (
            format!(
                "{actor} registered {} {} ({}){}",
                s("kind"),
                s("name"),
                s("mode"),
                p.get("purpose")
                    .and_then(Value::as_str)
                    .map(|x| format!(" for {x}"))
                    .unwrap_or_default()
            ),
            json!({ "resource_id": s("resource_id") }),
        ),
        "resource.adopted" | "resource.borrowed" | "resource.stopped" => {
            let rid = s("resource_id");
            let verb = match row.kind.as_str() {
                "resource.adopted" => "adopted",
                "resource.borrowed" => "borrowed",
                _ => "marked stopped",
            };
            (
                format!("{actor} {verb} {}", resource_label(conn, &rid)?),
                json!({ "resource_id": rid }),
            )
        }
        "resource.released" | "resource.renewed" => {
            let n = p
                .get("lease_ids")
                .and_then(Value::as_array)
                .map_or(0, Vec::len);
            let verb = if row.kind == "resource.renewed" {
                "renewed"
            } else {
                "released"
            };
            let text = match p.get("resource_id").and_then(Value::as_str) {
                Some(rid) => format!("{actor} {verb} {}", resource_label(conn, rid)?),
                None if s("reason") == "session_end" => {
                    format!("{actor} released {n} resource lease(s) at session end")
                }
                None => format!("{actor} {verb} {n} resource lease(s)"),
            };
            (
                text,
                json!({ "resource_id": p.get("resource_id"), "lease_ids": p.get("lease_ids") }),
            )
        }
        "resource.transferred" => {
            let rid = s("resource_id");
            (
                format!(
                    "{} now owned by {}",
                    resource_label(conn, &rid)?,
                    agent_address(conn, &s("owner_id"))?
                ),
                json!({ "resource_id": rid }),
            )
        }
        "resource.lease_expired" => {
            let rid = s("resource_id");
            (
                format!(
                    "lease on {} by {} expired",
                    resource_label(conn, &rid)?,
                    agent_address(conn, &s("agent_id"))?
                ),
                json!({ "resource_id": rid, "lease_id": s("lease_id") }),
            )
        }
        "resource.reap_requested" => (
            format!(
                "{actor} asked a human to reap {}: {}",
                s("target"),
                s("reason")
            ),
            json!({ "target": s("target") }),
        ),
        "resource.reaped" => (
            format!("{actor} reaped {}", s("detail")),
            json!({ "resource_id": p.get("resource_id"), "pid": p.get("pid") }),
        ),
        "token.created" | "token.revoked" => {
            let verb = if row.kind == "token.created" {
                "created"
            } else {
                "revoked"
            };
            (
                format!("remote access token {} {verb}", s("token_id")),
                json!({ "token_id": s("token_id") }),
            )
        }
        "node.renamed" => (
            format!("node renamed to {}", s("display_name")),
            json!({ "node_id": s("node_id") }),
        ),
        "peer.paired" => {
            let again = p.get("again").and_then(Value::as_bool) == Some(true);
            let verb = if again { "paired again" } else { "paired" };
            (
                format!("{verb} with node {} ({})", s("display_name"), s("role")),
                json!({ "node_id": s("node_id") }),
            )
        }
        "peer.readmitted" => (
            format!("re-admitted node {}", s("display_name")),
            json!({ "node_id": s("node_id") }),
        ),
        "peer.name_released" => (
            format!(
                "released the name {} of node {}",
                s("previous_name"),
                s("node_id")
            ),
            json!({ "node_id": s("node_id") }),
        ),
        "peer.revoked" => (
            format!("unpaired node {}", s("node_id")),
            json!({ "node_id": s("node_id") }),
        ),
        // Queue events. A line names the actor, the verb, the item's number, its scope id
        // and a reason code. The title, body, done condition, notes, result text, reason
        // text and error text are never shown, and `refs` is the item's id and number.
        "queue.proposed"
        | "queue.admitted"
        | "queue.rejected"
        | "queue.updated"
        | "queue.claimed"
        | "queue.noted"
        | "queue.released"
        | "queue.handoff"
        | "queue.completed"
        | "queue.notify_failed" => {
            let (item, refs) = queue_item_ref(conn, &p)?;
            let text = match row.kind.as_str() {
                "queue.proposed" => match s("kind").as_str() {
                    "security" => format!("{actor} proposed {item} [security]"),
                    "data_loss" => format!("{actor} proposed {item} [data loss]"),
                    _ => format!("{actor} proposed {item}"),
                },
                "queue.admitted" if p.get("self_admitted") == Some(&Value::Bool(true)) => {
                    format!("{actor} admitted {item}, its own proposal")
                }
                "queue.admitted" => format!("{actor} admitted {item}"),
                "queue.rejected" => format!("{actor} rejected {item}"),
                "queue.updated" => format!("{actor} edited {item}"),
                "queue.claimed" => format!("{actor} claimed {item}"),
                "queue.noted" => format!("{actor} added a note to {item}"),
                "queue.released" => {
                    // The reason code `owner` covers any admitter; the line says which
                    // authority acted, so a delegate's release does not read as the owner's.
                    let reason = match s("reason").as_str() {
                        "agent" => "agent",
                        "owner" if s("authority") == "delegate" => "delegate",
                        "owner" => "owner",
                        "session_end" => "session_end",
                        "grace" => "grace",
                        "transport_gone" => "transport_gone",
                        _ => "other",
                    };
                    format!("{actor} released {item}: {reason}")
                }
                "queue.handoff" => format!(
                    "{actor} handed {item} to {}",
                    agent_address(conn, &s("to"))?
                ),
                "queue.completed" => format!("{actor} completed {item}"),
                _ => format!("a notice about {item} could not be sent"),
            };
            (text, refs)
        }
        "queue.limit_set" => {
            let to = p.get("to").and_then(Value::as_i64).unwrap_or_default();
            let text = if p.get("default") == Some(&Value::Bool(true)) {
                format!("{actor} set the default queue limit to {to}")
            } else {
                format!(
                    "{actor} set the queue limit of {} to {to}",
                    agent_address(conn, &s("agent_id"))?
                )
            };
            (text, json!({}))
        }
        "queue.delegate_added" | "queue.delegate_removed" => {
            let verb = if row.kind == "queue.delegate_added" {
                "named"
            } else {
                "removed"
            };
            (
                format!(
                    "{actor} {verb} a queue delegate: {}",
                    agent_address(conn, &s("agent_id"))?
                ),
                json!({}),
            )
        }
        "queue.setting_changed" => {
            let text = match (s("key").as_str(), p.get("to").and_then(Value::as_i64)) {
                ("grace_seconds", Some(to)) => {
                    format!("{actor} set the queue grace period to {to} seconds")
                }
                _ => format!("{actor} changed a queue setting"),
            };
            (text, json!({}))
        }
        // A peer wrote these values: each is shown as one bounded line (D97).
        "sync.skipped" => {
            let shown = |k: &str, max: usize| crate::mail::display_line(&s(k), max);
            let mut text = format!(
                "skipped event {} ({}, {} bytes, written by {}): too large to send",
                shown("event_id", 40),
                shown("event_kind", 80),
                p.get("bytes").and_then(Value::as_u64).unwrap_or_default(),
                shown("event_actor", 80),
            );
            if p.get("about").and_then(Value::as_str).is_some() {
                text.push_str(&format!("; {}", shown("about", 120)));
            }
            (
                text,
                json!({ "event_id": shown("event_id", 128), "event_node": shown("event_node", 128) }),
            )
        }
        "sync.skip_acked" => {
            let shown = |max: usize| crate::mail::display_line(&s("event_id"), max);
            (
                format!(
                    "acknowledged the skip of event {}; it stays in the log and is not sent",
                    shown(40)
                ),
                json!({ "event_id": shown(128) }),
            )
        }
        // Local-only actor contract records. Their payloads name exact local paths,
        // private outbox and inbox directories and participant ids: a line names the
        // actor and the verb, and `refs` holds public ids only.
        "contract.enrolled" => ("a participant enrolled".to_string(), json!({})),
        "actor.registered" => (
            format!("{actor} registered as a contract actor"),
            json!({ "actor_id": s("actor_id") }),
        ),
        "lease.checked_out" => {
            let kind = match s("subject_kind").as_str() {
                "file" => "file",
                "presence" => "presence",
                "resource" => "resource",
                "queue" => "queue",
                "request" => "request",
                "wake" => "wake",
                "delivery" => "delivery",
                _ => "other",
            };
            (
                format!("{actor} checked out a {kind} lease"),
                json!({ "lease_id": s("lease_id") }),
            )
        }
        "lease.renewed" => (
            format!("{actor} renewed a lease"),
            json!({ "lease_id": s("lease_id") }),
        ),
        "lease.released" => {
            let count = p
                .get("lease_ids")
                .and_then(Value::as_array)
                .map_or(1, Vec::len);
            let reason = match s("reason").as_str() {
                "explicit" => "explicit",
                "session_end" => "session_end",
                _ => "other",
            };
            (
                format!("{actor} released {count} lease(s): {reason}"),
                json!({}),
            )
        }
        "edit.completed" => {
            let outcome = match s("outcome").as_str() {
                "success" => "success",
                "failed_execution" => "failed_execution",
                "permission_denied" => "permission_denied",
                _ => "unknown",
            };
            (format!("{actor} finished an edit: {outcome}"), json!({}))
        }
        "session.closed" => (format!("{actor} closed its session"), json!({})),
        "session.resumed" => (format!("{actor} resumed its session"), json!({})),
        // A kind this build does not know must never fall through to the payload.
        other => (format!("{actor}: {other}"), json!({})),
    };
    // Merged feed: events from other nodes carry their node's name.
    let foreign: Option<String> = conn
        .query_row(
            "SELECT display_name FROM nodes WHERE node_id = ?1 AND is_local = 0",
            [&row.node_id],
            |r| r.get(0),
        )
        .optional()?;
    let summary = match foreign {
        Some(node) => format!("[{node}] {summary}"),
        None => summary,
    };
    // A summary quotes event payloads as recorded, a peer's included, and is printed by
    // `another activity`, the dashboard and the MCP `whats_new` tool: keep it one line.
    let summary = crate::mail::display_line(&summary, usize::MAX);
    Ok(ActivityItem {
        category: ActivityKind::of_event(&row.kind),
        event_id: row.event_id,
        ts: fmt_ts(row.ts),
        node_id: row.node_id,
        actor: row.actor,
        kind: row.kind,
        summary,
        refs,
    })
}

/// How a queue event names its item, `Q12 (M1)`, and its `refs`: the id and the number, both
/// taken from the item's row, never copied from the payload. An item this node has no row
/// for is named by its number alone, or `an item`, with empty `refs`.
fn queue_item_ref(conn: &Connection, payload: &Value) -> Result<(String, Value)> {
    let item_id = payload
        .get("item_id")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let row: Option<(i64, Option<String>)> = conn
        .query_row(
            "SELECT seq, scope FROM queue_items WHERE item_id = ?1",
            [item_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        Some((seq, Some(scope))) => (
            format!("Q{seq} ({scope})"),
            json!({ "item_id": item_id, "seq": seq }),
        ),
        Some((seq, None)) => (format!("Q{seq}"), json!({ "item_id": item_id, "seq": seq })),
        None => match payload.get("seq").and_then(Value::as_i64) {
            Some(seq) => (format!("Q{seq}"), json!({})),
            None => ("an item".to_string(), json!({})),
        },
    })
}

fn resource_label(conn: &Connection, id: &str) -> Result<String> {
    Ok(conn
        .query_row(
            "SELECT kind, name FROM resources WHERE resource_id = ?1",
            [id],
            |r| {
                Ok(format!(
                    "{} {}",
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?
                ))
            },
        )
        .optional()?
        .unwrap_or_else(|| id.to_string()))
}

fn message_subject(conn: &Connection, id: &str) -> Result<String> {
    Ok(conn
        .query_row(
            "SELECT subject FROM messages WHERE message_id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_else(|| id.to_string()))
}

fn request_title(conn: &Connection, id: &str) -> Result<String> {
    Ok(conn
        .query_row(
            "SELECT title FROM requests WHERE request_id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_else(|| id.to_string()))
}

fn project_slug(conn: &Connection, id: &str) -> Result<String> {
    Ok(conn
        .query_row(
            "SELECT slug FROM projects WHERE project_id = ?1",
            [id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or_else(|| id.to_string()))
}

fn agent_address(conn: &Connection, id: &str) -> Result<String> {
    Ok(conn
        .query_row(
            "SELECT a.address, NULL FROM agents a
             LEFT JOIN projects p ON p.project_id = a.project_id WHERE a.agent_id = ?1",
            [id],
            |r| {
                Ok(address(
                    &r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?.as_deref(),
                ))
            },
        )
        .optional()?
        .unwrap_or_else(|| id.to_string()))
}

pub(crate) struct EventRow {
    pub(crate) event_id: String,
    pub(crate) node_id: String,
    pub(crate) ts: i64,
    pub(crate) actor: String,
    pub(crate) kind: String,
    pub(crate) payload: String,
}

fn kind_matches(kinds: &[ActivityKind], kind: &str) -> bool {
    kinds.is_empty() || kinds.contains(&ActivityKind::of_event(kind))
}

/// Records of this node's private actor contract (SPEC-B7): enrolment, actor
/// registration, leases, edit outcomes and an actor session's close and resume. Their
/// payloads name exact local paths, private outbox and inbox directories and
/// participant ids, so they never federate and never reach a remote reader.
pub(crate) fn is_local_only(kind: &str) -> bool {
    matches!(
        kind.split('.').next().unwrap_or_default(),
        // Alerting's records and emitted external facts name local subscriptions, lanes
        // and files: they stay on the node that has the subscriptions.
        "contract" | "actor" | "lease" | "edit" | "alert" | "external"
    ) || matches!(kind, "session.closed" | "session.resumed")
}

/// Events after `since`, oldest first; without `since`, the newest `limit` events.
/// `shared` leaves out the node's local-only records, for a remote reader. With `view`
/// (a remote caller), hold events are kept or rewritten by it before `limit` counts them,
/// so a page holds only what the caller may see.
fn read_events(
    conn: &Connection,
    since: Option<&Since>,
    kinds: &[ActivityKind],
    limit: u32,
    shared: bool,
    view: Option<&HoldView>,
) -> Result<Vec<EventRow>> {
    let after_seq: Option<i64> = match since {
        Some(Since::After(id)) => Some(require_event_seq(conn, id)?),
        _ => None,
    };
    let since_ts = match since {
        Some(Since::Time(t)) => Some(*t),
        _ => None,
    };
    let newest_first = since.is_none();
    let sql = format!(
        "SELECT event_id, node_id, ts, actor, kind, payload FROM events
         WHERE (?1 IS NULL OR seq > ?1) AND (?2 IS NULL OR ts >= ?2)
         ORDER BY seq {}",
        if newest_first { "DESC" } else { "ASC" }
    );
    let mut stmt = conn.prepare(&sql)?;
    let mut rows = stmt.query(params![after_seq, since_ts])?;
    let mut out = Vec::new();
    while let Some(r) = rows.next()? {
        let kind: String = r.get(4)?;
        if !kind_matches(kinds, &kind) || (shared && is_local_only(&kind)) {
            continue;
        }
        let node_id: String = r.get(1)?;
        let mut payload: String = r.get(5)?;
        if let Some(view) = view {
            if kind.starts_with("hold.") {
                match view.hold_event(conn, &node_id, &kind, &payload)? {
                    Some(shown) => payload = shown,
                    None => continue,
                }
            }
        }
        out.push(EventRow {
            event_id: r.get(0)?,
            node_id,
            ts: r.get(2)?,
            actor: r.get(3)?,
            kind,
            payload,
        });
        if out.len() as u32 >= limit {
            break;
        }
    }
    if newest_first {
        out.reverse();
    }
    Ok(out)
}

impl Store {
    /// Read the activity feed.
    pub fn activity(&self, query: ActivityQuery) -> Result<ActivityFeed> {
        self.feed(query, None, false)
    }

    /// Read the activity feed as a remote reader sees it: the node's local-only actor
    /// contract records are left out.
    pub fn shared_activity(&self, query: ActivityQuery) -> Result<ActivityFeed> {
        self.feed(query, None, true)
    }

    /// [`Store::activity`] for a caller that may be remote (`scope`). A remote caller
    /// reads the shared feed ([`Store::shared_activity`]), and its hold events show only
    /// holds its token may see and hide names it may not (see `visibility`).
    pub fn activity_scoped(
        &self,
        query: ActivityQuery,
        scope: Option<&TokenScope>,
    ) -> Result<ActivityFeed> {
        self.feed(query, scope, scope.is_some())
    }

    fn feed(
        &self,
        query: ActivityQuery,
        scope: Option<&TokenScope>,
        shared: bool,
    ) -> Result<ActivityFeed> {
        let limit = match query.limit {
            0 => 50,
            n => n.min(MAX_LIMIT),
        };
        self.sweep()?;
        self.read(|conn| {
            let view = scope
                .map(|s| HoldView::of(conn, self.node_id(), s))
                .transpose()?;
            let rows = read_events(
                conn,
                query.since.as_ref(),
                &query.kinds,
                limit,
                shared,
                view.as_ref(),
            )?;
            let items = rows
                .into_iter()
                .map(|r| item(conn, r))
                .collect::<Result<Vec<_>>>()?;
            let next_since = items
                .last()
                .map(|i| i.event_id.clone())
                .or(match &query.since {
                    Some(Since::After(id)) => Some(id.clone()),
                    _ => None,
                });
            Ok(ActivityFeed { items, next_since })
        })
    }

    /// Summarize activity since a point in time (default: the last hour).
    pub fn activity_summary(&self, since: Option<Since>) -> Result<ActivitySummary> {
        self.activity_summary_scoped(since, None)
    }

    /// [`Store::activity_summary`] for a caller that may be remote (`scope`): hold events,
    /// their counts and highlights, and the live hold total cover only holds its token may
    /// see. Local-only actor contract events are excluded. Agents and request totals stay
    /// node-wide.
    pub fn activity_summary_scoped(
        &self,
        since: Option<Since>,
        scope: Option<&TokenScope>,
    ) -> Result<ActivitySummary> {
        let now = self.now();
        let since = since.unwrap_or(Since::Time(now - 3_600_000));
        self.sweep()?;
        self.read(|conn| {
            let view = scope
                .map(|s| HoldView::of(conn, self.node_id(), s))
                .transpose()?;
            let since_ms = match &since {
                Since::Time(t) => *t,
                Since::After(id) => conn
                    .query_row("SELECT ts FROM events WHERE event_id = ?1", [id], |r| {
                        r.get(0)
                    })
                    .optional()?
                    .ok_or_else(|| Error::NotFound(format!("unknown event id {id:?}")))?,
            };
            let rows = read_events(
                conn,
                Some(&since),
                &[],
                u32::MAX,
                scope.is_some(),
                view.as_ref(),
            )?;
            let mut counts: BTreeMap<String, u32> = BTreeMap::new();
            for r in &rows {
                *counts
                    .entry(ActivityKind::of_event(&r.kind).as_str().to_string())
                    .or_default() += 1;
            }
            let notable: Vec<EventRow> = rows
                .into_iter()
                .filter(|r| {
                    !matches!(
                        r.kind.as_str(),
                        "delivery.read"
                            | "delivery.acked"
                            | "hold.renewed"
                            | "resource.renewed"
                            | "push.notified"
                    )
                })
                .collect();
            let skip = notable.len().saturating_sub(HIGHLIGHTS);
            let highlights = notable
                .into_iter()
                .skip(skip)
                .map(|r| item(conn, r).map(|i| i.summary))
                .collect::<Result<Vec<_>>>()?;

            let mut stmt = conn.prepare(
                "SELECT a.address, NULL, a.program, a.status, a.last_seen_at FROM agents a
                 LEFT JOIN projects p ON p.project_id = a.project_id
                 WHERE a.node_id = ?1 AND (a.status = 'active' OR a.last_seen_at >= ?2)
                 ORDER BY a.last_seen_at DESC",
            )?;
            let agents = stmt
                .query_map(params![self.node_id(), since_ms], |r| {
                    Ok(AgentPresence {
                        agent: address(
                            &r.get::<_, String>(0)?,
                            r.get::<_, Option<String>>(1)?.as_deref(),
                        ),
                        program: r.get(2)?,
                        status: r.get(3)?,
                        last_seen_at: r.get::<_, Option<i64>>(4)?.map(fmt_ts),
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let requests = conn.query_row(
                "SELECT count(*) FILTER (WHERE status = 'open'),
                        count(*) FILTER (WHERE status = 'claimed'),
                        count(*) FILTER (WHERE status = 'stale')
                 FROM requests WHERE node_id = ?1",
                [self.node_id()],
                |r| {
                    Ok(RequestCounts {
                        open: r.get(0)?,
                        claimed: r.get(1)?,
                        stale: r.get(2)?,
                    })
                },
            )?;
            let live_holds: u32 = match &view {
                None => conn.query_row(
                    "SELECT count(*) FROM holds WHERE node_id = ?1 AND released_at IS NULL",
                    [self.node_id()],
                    |r| r.get(0),
                )?,
                Some(view) => {
                    let mut stmt = conn.prepare(
                        "SELECT hold_id FROM holds WHERE node_id = ?1 AND released_at IS NULL",
                    )?;
                    let ids = stmt
                        .query_map([self.node_id()], |r| r.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    let mut n = 0;
                    for id in ids {
                        if view.shows_hold(conn, &id)? {
                            n += 1;
                        }
                    }
                    n
                }
            };

            let active: Vec<&str> = agents
                .iter()
                .filter(|a| a.status == "active")
                .map(|a| a.agent.as_str())
                .collect();
            let mut text = format!(
                "{} event(s) since {}; active agents: {}; requests: {} open, {} claimed, {} stale; {} live hold(s).",
                counts.values().sum::<u32>(),
                fmt_ts(since_ms),
                if active.is_empty() { "none".to_string() } else { active.join(", ") },
                requests.open,
                requests.claimed,
                requests.stale,
                live_holds
            );
            for h in &highlights {
                text.push_str("\n- ");
                text.push_str(h);
            }
            Ok(ActivitySummary {
                since: fmt_ts(since_ms),
                until: fmt_ts(now),
                counts,
                agents,
                requests,
                live_holds,
                highlights,
                text,
            })
        })
    }

    /// Compact catch-up for one agent. Message bodies and request notes are left out.
    pub fn whats_new(&self, agent: &str, since: Option<Since>, limit: u32) -> Result<WhatsNew> {
        self.whats_new_scoped(agent, since, limit, None)
    }

    /// [`Store::whats_new`] for a caller that may be remote (`scope`): its activity list is
    /// [`Store::activity_scoped`].
    pub fn whats_new_scoped(
        &self,
        agent: &str,
        since: Option<Since>,
        limit: u32,
        scope: Option<&TokenScope>,
    ) -> Result<WhatsNew> {
        let limit = match limit {
            0 => 10,
            n => n.min(20),
        };
        let since = since.unwrap_or_else(|| Since::Time(self.now() - 86_400_000));
        let inbox = self.inbox(
            agent,
            InboxQuery {
                unread_only: true,
                urgent_only: false,
                limit,
            },
        )?;
        let feed = self.activity_scoped(
            ActivityQuery {
                since: Some(since),
                limit,
                kinds: vec![
                    ActivityKind::Mail,
                    ActivityKind::Request,
                    ActivityKind::Hold,
                    ActivityKind::Resource,
                    ActivityKind::Session,
                ],
            },
            scope,
        )?;
        let messages = inbox
            .messages
            .iter()
            .map(|item| DigestMessage {
                message_id: item.message.message_id.clone(),
                thread_id: item.message.thread_id.clone(),
                from: item.message.from.clone(),
                subject: item.message.subject.clone(),
                importance: item.message.importance,
                created_at: item.message.created_at.clone(),
                request_id: item.message.request_id.clone(),
            })
            .collect::<Vec<_>>();
        let requests = inbox
            .requests
            .iter()
            .filter(|r| {
                matches!(
                    r.status,
                    RequestStatus::Open | RequestStatus::Stale | RequestStatus::Claimed
                )
            })
            .take(limit as usize)
            .map(|r| DigestRequest {
                request_id: r.request_id.clone(),
                title: r.title.clone(),
                status: r.status,
                owner: r.owner.clone(),
                due_at: r.due_at.clone(),
            })
            .collect::<Vec<_>>();
        let next_since = feed.next_since.clone();
        let activity = feed
            .items
            .into_iter()
            .filter(|item| {
                !matches!(
                    item.kind.as_str(),
                    "delivery.read"
                        | "delivery.acked"
                        | "hold.renewed"
                        | "resource.renewed"
                        | "push.notified"
                        | "token.created"
                        | "token.revoked"
                )
            })
            .collect::<Vec<_>>();
        let next = digest_next(
            &inbox.agent,
            inbox.unread,
            inbox.urgent_unread,
            requests.len(),
        );
        Ok(WhatsNew {
            agent: inbox.agent,
            unread: inbox.unread,
            urgent_unread: inbox.urgent_unread,
            awaiting_ack: inbox.awaiting_ack,
            messages,
            requests,
            next_since,
            activity,
            next,
        })
    }
}

fn digest_next(agent: &str, unread: u32, urgent: u32, requests: usize) -> String {
    if unread == 0 && requests == 0 {
        return format!(
            "Nothing is waiting for {agent}. Stop here unless the user asked for a specific action."
        );
    }
    let mut parts = Vec::new();
    if unread > 0 {
        let urgent = if urgent > 0 {
            format!(", {urgent} urgent")
        } else {
            String::new()
        };
        parts.push(format!(
            "{unread} unread message(s){urgent}. Handle each one, then call acknowledge with its message_id. Reply with send_message and reply_to."
        ));
    }
    if requests > 0 {
        parts.push(format!(
            "{requests} request(s) need an owner. Call claim_request before starting one, then complete_request when it is done."
        ));
    }
    parts.push(
        "Use this digest instead of fetching full inboxes. Do not paste it back to the user."
            .into(),
    );
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_since() {
        let now = 10_000_000;
        assert_eq!(
            Since::parse("15m", now).unwrap(),
            Since::Time(now - 900_000)
        );
        assert_eq!(
            Since::parse("2h", now).unwrap(),
            Since::Time(now - 7_200_000)
        );
        assert_eq!(
            Since::parse("1970-01-01T00:00:01Z", now).unwrap(),
            Since::Time(1000)
        );
        let id = ulid::Ulid::new().to_string();
        assert_eq!(Since::parse(&id, now).unwrap(), Since::After(id));
        assert!(Since::parse("yesterday", now).is_err());
        assert!(Since::parse("5y", now).is_err());
    }

    #[test]
    fn parses_since_time() {
        let now = 10_000_000;
        assert_eq!(Since::parse_time("90", now).unwrap(), now - 90_000);
        assert_eq!(Since::parse_time("15m", now).unwrap(), now - 900_000);
        assert_eq!(Since::parse_time("2h", now).unwrap(), now - 7_200_000);
        assert_eq!(
            Since::parse_time("1970-01-01T00:00:01Z", now).unwrap(),
            1000
        );
        let id = ulid::Ulid::new().to_string();
        let err = Since::parse_time(&id, now).unwrap_err();
        assert_eq!(err.code(), "invalid");
        assert!(err.to_string().contains("not an event id"));
        assert!(Since::parse_time("yesterday", now).is_err());
        assert!(Since::parse_time("1s", i64::MIN).is_err());
    }

    #[test]
    fn categories() {
        assert_eq!(ActivityKind::of_event("message.sent"), ActivityKind::Mail);
        assert_eq!(ActivityKind::of_event("delivery.acked"), ActivityKind::Mail);
        assert_eq!(ActivityKind::of_event("hold.expired"), ActivityKind::Hold);
        assert_eq!(
            ActivityKind::of_event("session.started"),
            ActivityKind::Session
        );
        assert_eq!(ActivityKind::of_event("node.created"), ActivityKind::System);
    }
}
