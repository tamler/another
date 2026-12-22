//! Mail: immutable messages grouped into threads, with per-recipient delivery state.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::error::{Error, Result};
use crate::identity::{address, resolve_agent, AgentRef};
use crate::requests::{create_request_tx, list_requests_for_inbox, Request};
use crate::store::{new_id, Store, Tx};
use crate::time::{fmt_opt, fmt_ts};
use crate::ActorProof;

const MAX_BODY_BYTES: usize = 256 * 1024;
pub const MAX_SUBJECT_CHARS: usize = 300;

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum Importance {
    Low,
    #[default]
    Normal,
    High,
    Urgent,
}

impl Importance {
    pub fn as_str(self) -> &'static str {
        match self {
            Importance::Low => "low",
            Importance::Normal => "normal",
            Importance::High => "high",
            Importance::Urgent => "urgent",
        }
    }
}

impl std::str::FromStr for Importance {
    type Err = Error;
    fn from_str(s: &str) -> Result<Self> {
        match s {
            "low" => Ok(Importance::Low),
            "normal" => Ok(Importance::Normal),
            "high" => Ok(Importance::High),
            "urgent" => Ok(Importance::Urgent),
            _ => Err(Error::Invalid(format!(
                "unknown importance {s:?}; expected low, normal, high or urgent"
            ))),
        }
    }
}

/// Input for [`Store::send_message`].
#[derive(Debug, Clone, Default)]
pub struct SendMessage {
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub importance: Importance,
    pub ack_required: bool,
    /// Reply to this message: joins its thread.
    pub reply_to: Option<String>,
    /// Post into an existing thread without replying to a specific message.
    pub thread_id: Option<String>,
    /// Also open a request (owned work item) addressed to the recipients.
    pub request: Option<NewRequest>,
}

#[derive(Debug, Clone, Default)]
pub struct NewRequest {
    /// Request becomes `stale` if not done this many seconds after creation.
    pub due_in_seconds: Option<i64>,
}

/// Input for [`Store::reply`].
#[derive(Debug, Clone, Default)]
pub struct Reply {
    pub from: String,
    pub message_id: String,
    pub body: String,
    /// Reply to every original recipient, not just the sender.
    pub all: bool,
    pub importance: Option<Importance>,
    pub ack_required: bool,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Message {
    pub message_id: String,
    pub thread_id: String,
    pub reply_to: Option<String>,
    pub from: String,
    pub to: Vec<String>,
    pub cc: Vec<String>,
    pub subject: String,
    pub body: String,
    pub importance: Importance,
    pub ack_required: bool,
    pub created_at: String,
    /// Request opened by this message, if any.
    pub request_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct InboxItem {
    #[serde(flatten)]
    pub message: Message,
    /// `to` or `cc`.
    pub role: String,
    pub read_at: Option<String>,
    pub acked_at: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct InboxQuery {
    pub unread_only: bool,
    /// Only `high` and `urgent` messages.
    pub urgent_only: bool,
    pub limit: u32,
}

/// An unread message as a notice shows it: sender and subject, never the body.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct UnreadItem {
    pub message_id: String,
    pub from: String,
    pub subject: String,
    pub importance: Importance,
    pub created_at: String,
    /// The request this message opened, if any.
    pub request_id: Option<String>,
}

/// Result of [`Store::unannounced`].
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct UnreadAfter {
    pub agent: String,
    /// Unread messages newer than the cursor (all of them, not only `items`).
    pub count: u32,
    /// How many of those are high or urgent.
    pub urgent: u32,
    /// Newest first, at most the requested limit.
    pub items: Vec<UnreadItem>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Inbox {
    pub agent: String,
    pub unread: u32,
    pub urgent_unread: u32,
    pub awaiting_ack: u32,
    pub messages: Vec<InboxItem>,
    /// Requests addressed to this agent that are open or stale, plus ones it owns.
    pub requests: Vec<Request>,
}

/// A proof-bound, bounded mail view for a participating actor. Requests are a separate
/// business surface and are deliberately omitted from this page.
#[derive(Debug, Clone, Serialize)]
pub struct ActorInbox {
    pub agent: String,
    pub unread: u32,
    pub urgent_unread: u32,
    pub awaiting_ack: u32,
    pub messages: Vec<InboxItem>,
}

/// Maximum wait duration (seconds) for `--wait` on inbox and ask commands.
pub const MAX_WAIT_SECONDS: u64 = 300;
/// Sliding window for message loop & burst checks (ms).
pub const MSG_RATE_WINDOW_MS: i64 = 60_000;
/// Maximum messages one actor may send to one recipient per minute.
pub const MSG_RATE_PER_RECIPIENT: u32 = 20;
/// Maximum messages one actor may send across all recipients per minute.
pub const MSG_RATE_PER_SENDER: u32 = 60;
/// Window within which identical (sender, recipients, subject, body) messages are refused (ms).
pub const MSG_REPEAT_WINDOW_MS: i64 = 60_000;
/// Maximum unread messages from one sender to one recipient before new sends are refused.
pub const MSG_BACKLOG_CAP: u32 = 50;

/// Ordered, cursor-paginated inbox slice returned by [`Store::actor_inbox_after`].
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct OrderedInbox {
    pub agent: String,
    pub messages: Vec<InboxItem>,
    pub next_cursor: Option<String>,
    pub has_more: bool,
}

fn encode_inbox_cursor(agent_id: &str, rowid: i64) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .encode(format!("v1:{agent_id}:{rowid}").as_bytes())
}

fn decode_inbox_cursor(raw: &str, expected_agent_id: &str) -> Result<i64> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(raw)
        .map_err(|_| Error::Invalid("CURSOR_INVALID: malformed inbox cursor".into()))?;
    let text = String::from_utf8(bytes)
        .map_err(|_| Error::Invalid("CURSOR_INVALID: malformed inbox cursor".into()))?;
    let mut parts = text.splitn(3, ':');
    let version = parts.next();
    let agent_id = parts.next();
    let rowid = parts.next().and_then(|v| v.parse::<i64>().ok());
    let (Some("v1"), Some(agent_id), Some(rowid)) = (version, agent_id, rowid) else {
        return Err(Error::Invalid(
            "CURSOR_INVALID: malformed inbox cursor".into(),
        ));
    };
    if rowid < 0 {
        return Err(Error::Invalid(
            "CURSOR_INVALID: malformed inbox cursor".into(),
        ));
    }
    if agent_id != expected_agent_id {
        return Err(Error::Forbidden(
            "CURSOR_FOREIGN: inbox cursor belongs to another recipient".into(),
        ));
    }
    Ok(rowid)
}

struct SendRefusal {
    code: &'static str,
    message: String,
    sender_id: String,
    sender: String,
    recipient_ids: Vec<String>,
    count: u32,
}

fn check_loop_guard_tx(
    tx: &Tx<'_>,
    sender: &AgentRef,
    recipients: &[(&AgentRef, &str)],
    subject: &str,
    body: &str,
) -> Result<Option<SendRefusal>> {
    let rate_since = tx.now.saturating_sub(MSG_RATE_WINDOW_MS);
    let repeat_since = tx.now.saturating_sub(MSG_REPEAT_WINDOW_MS);
    let mut recipient_ids: Vec<String> = recipients.iter().map(|(a, _)| a.id.clone()).collect();
    recipient_ids.sort();
    recipient_ids.dedup();

    // 1. Total per-sender rate cap (60 / minute).
    let sender_count: u32 = tx.query_row(
        "SELECT COUNT(*) FROM messages WHERE sender_id = ?1 AND created_at > ?2",
        params![sender.id, rate_since],
        |r| r.get(0),
    )?;
    if sender_count >= MSG_RATE_PER_SENDER {
        return Ok(Some(SendRefusal {
            code: "MSG_RATE_LIMITED",
            message: format!(
                "sender {} reached {} messages in 60 seconds; wait before sending again",
                sender.address, MSG_RATE_PER_SENDER
            ),
            sender_id: sender.id.clone(),
            sender: sender.address.clone(),
            recipient_ids,
            count: sender_count,
        }));
    }

    // 2. Per-(sender, recipient) rate cap (20 / minute).
    for (rec, _) in recipients {
        let pair_count: u32 = tx.query_row(
            "SELECT COUNT(*) FROM messages m
             JOIN deliveries d ON d.message_id = m.message_id
             WHERE m.sender_id = ?1 AND d.agent_id = ?2 AND m.created_at > ?3",
            params![sender.id, rec.id, rate_since],
            |r| r.get(0),
        )?;
        if pair_count >= MSG_RATE_PER_RECIPIENT {
            return Ok(Some(SendRefusal {
                code: "MSG_RATE_LIMITED",
                message: format!(
                    "sender {} reached {} messages to {} in 60 seconds; wait before sending again",
                    sender.address, MSG_RATE_PER_RECIPIENT, rec.address
                ),
                sender_id: sender.id.clone(),
                sender: sender.address.clone(),
                recipient_ids: vec![rec.id.clone()],
                count: pair_count,
            }));
        }
    }

    // 3. Identical repeat drop within 60 seconds (same sender, recipient set, subject, body).
    {
        let mut stmt = tx.prepare(
            "SELECT message_id FROM messages
             WHERE sender_id = ?1 AND created_at > ?2 AND subject = ?3 AND body = ?4
             ORDER BY rowid DESC",
        )?;
        let candidate_ids: Vec<String> = stmt
            .query_map(params![sender.id, repeat_since, subject, body], |r| {
                r.get(0)
            })?
            .collect::<rusqlite::Result<_>>()?;
        for mid in candidate_ids {
            let mut rstmt = tx.prepare("SELECT agent_id FROM deliveries WHERE message_id = ?1")?;
            let mut prev: Vec<String> = rstmt
                .query_map([&mid], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            prev.sort();
            prev.dedup();
            if prev == recipient_ids {
                return Ok(Some(SendRefusal {
                    code: "MSG_REPEAT",
                    message: format!(
                        "identical message from {} was already sent within 60 seconds",
                        sender.address
                    ),
                    sender_id: sender.id.clone(),
                    sender: sender.address.clone(),
                    recipient_ids,
                    count: 1,
                }));
            }
        }
    }

    // 4. Unread backlog cap per (sender, recipient) (50 unread).
    for (rec, _) in recipients {
        let unread: u32 = tx.query_row(
            "SELECT COUNT(*) FROM messages m
             JOIN deliveries d ON d.message_id = m.message_id
             WHERE m.sender_id = ?1 AND d.agent_id = ?2 AND d.read_at IS NULL",
            params![sender.id, rec.id],
            |r| r.get(0),
        )?;
        if unread >= MSG_BACKLOG_CAP {
            return Ok(Some(SendRefusal {
                code: "MSG_BACKLOG",
                message: format!(
                    "{} already has {} unread messages from {}; wait for them to read/ack before sending more",
                    rec.address, unread, sender.address
                ),
                sender_id: sender.id.clone(),
                sender: sender.address.clone(),
                recipient_ids: vec![rec.id.clone()],
                count: unread,
            }));
        }
    }

    Ok(None)
}

fn emit_send_refusal_tx(tx: &Tx<'_>, refusal: &SendRefusal) -> Result<()> {
    tx.emit(
        &refusal.sender,
        "message.refused",
        json!({
            "code": refusal.code,
            "sender_id": refusal.sender_id,
            "recipient_ids": refusal.recipient_ids,
            "count": refusal.count,
            "window_secs": MSG_RATE_WINDOW_MS / 1000,
        }),
    )?;
    Ok(())
}

/// One message a hook announced: sender and subject only, never the body.
#[derive(Debug, Clone, Serialize)]
pub struct NewMail {
    pub message_id: String,
    pub from: String,
    pub subject: String,
    pub importance: Importance,
}

/// What [`Store::take_actor_new_mail`] claimed, and how many new messages wait beyond it.
#[derive(Debug, Clone, Serialize)]
pub struct ActorNewMail {
    pub items: Vec<NewMail>,
    pub more: u32,
}

const MAX_ACTOR_INBOX_MESSAGES: u32 = 100;

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct ThreadSummary {
    pub thread_id: String,
    pub subject: String,
    pub messages: u32,
    pub unread: u32,
    pub participants: Vec<String>,
    pub last_at: String,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct Thread {
    pub thread_id: String,
    pub messages: Vec<Message>,
}

#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct AckOutcome {
    pub agent: String,
    pub updated: Vec<String>,
    pub unchanged: Vec<String>,
}

/// Characters that must never reach a terminal from text another agent chose: C0 and C1
/// controls and DEL (CR, LF, ESC, tab, …), Unicode line and paragraph separators, plus bidirectional overrides and
/// isolates, which can make text display in a different order than it is typed.
pub fn is_unsafe_text_char(c: char) -> bool {
    c.is_control()
        || matches!(c, '\u{2028}' | '\u{2029}' | '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
}

/// `text` as one line that is safe to type into or print on a terminal: every unsafe
/// character (see [`is_unsafe_text_char`]) becomes a space, and the result is cut to
/// `max_chars` characters (with `…` when cut). Used for subjects that arrive from other
/// nodes and for everything a wake types (wake.rs).
pub fn single_line(text: &str, max_chars: usize) -> String {
    let clean: String = text
        .chars()
        .map(|c| if is_unsafe_text_char(c) { ' ' } else { c })
        .collect();
    if clean.chars().count() <= max_chars {
        return clean;
    }
    let mut cut: String = clean.chars().take(max_chars.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// [`single_line`] for text that is only shown: every character that cannot be seen or
/// that changes the order text is shown in (the set a wake target refuses) becomes a space
/// first. Used for everything `another needs` prints that an agent or a peer wrote.
pub fn display_line(text: &str, max_chars: usize) -> String {
    let visible = text.replace(crate::wake::is_invisible, " ");
    single_line(&visible, max_chars)
}

/// The subject of a reply to a message with `original` as its subject: kept as is when it
/// already starts with "re:" in any case, otherwise prefixed with "Re: ". The original may
/// have been stored before D75, so it is made one safe line, with room left for the prefix.
/// Every reply path (`Store::reply` and MCP `send_message` with `reply_to`) uses this.
pub fn reply_subject(original: &str) -> String {
    let original = single_line(original, MAX_SUBJECT_CHARS - 4);
    if original.to_ascii_lowercase().starts_with("re:") {
        original
    } else {
        format!("Re: {original}")
    }
}

fn check_text(subject: &str, body: &str) -> Result<()> {
    if subject.trim().is_empty() {
        return Err(Error::Invalid("subject must not be empty".into()));
    }
    // A subject is typed into the recipient's terminal by a wake and printed by the CLI.
    if subject.chars().any(is_unsafe_text_char) {
        return Err(Error::Invalid(
            "subject must be one line of text: no line breaks, tabs, escape or other control characters".into(),
        ));
    }
    if subject.chars().count() > MAX_SUBJECT_CHARS {
        return Err(Error::Invalid(format!(
            "subject is longer than {MAX_SUBJECT_CHARS} characters"
        )));
    }
    check_body(body)
}

/// The body size rule, shared with a paired peer's `message.sent` (see
/// `federation::foreign_authority`), so a peer cannot store or relay a larger body.
pub(crate) fn check_body(body: &str) -> Result<()> {
    if body.len() > MAX_BODY_BYTES {
        return Err(Error::Invalid(format!(
            "body is larger than {MAX_BODY_BYTES} bytes"
        )));
    }
    Ok(())
}

pub(crate) fn load_message(conn: &Connection, message_id: &str) -> Result<Message> {
    let row = conn
        .query_row(
            "SELECT m.message_id, m.thread_id, m.reply_to, a.address, NULL, m.subject, m.body,
                    m.importance, m.ack_required, m.created_at,
                    (SELECT request_id FROM requests r WHERE r.message_id = m.message_id)
             FROM messages m
             JOIN agents a ON a.agent_id = m.sender_id
             LEFT JOIN projects p ON p.project_id = a.project_id
             WHERE m.message_id = ?1",
            [message_id],
            |r| {
                let name: String = r.get(3)?;
                let slug: Option<String> = r.get(4)?;
                let importance: String = r.get(7)?;
                Ok(Message {
                    message_id: r.get(0)?,
                    thread_id: r.get(1)?,
                    reply_to: r.get(2)?,
                    from: address(&name, slug.as_deref()),
                    to: Vec::new(),
                    cc: Vec::new(),
                    subject: r.get(5)?,
                    body: r.get(6)?,
                    importance: importance.parse().unwrap_or_default(),
                    ack_required: r.get(8)?,
                    created_at: fmt_ts(r.get(9)?),
                    request_id: r.get(10)?,
                })
            },
        )
        .optional()?
        .ok_or_else(|| Error::NotFound(format!("unknown message {message_id:?}")))?;
    let mut msg = row;
    let mut stmt = conn.prepare(
        "SELECT d.role, a.address, NULL FROM deliveries d
         JOIN agents a ON a.agent_id = d.agent_id
         LEFT JOIN projects p ON p.project_id = a.project_id
         WHERE d.message_id = ?1 ORDER BY d.rowid",
    )?;
    let rows = stmt.query_map([message_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            address(
                &r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?.as_deref(),
            ),
        ))
    })?;
    for row in rows {
        let (role, addr) = row?;
        if role == "cc" {
            msg.cc.push(addr);
        } else {
            msg.to.push(addr);
        }
    }
    Ok(msg)
}

fn resolve_all(tx: &Tx<'_>, names: &[String]) -> Result<Vec<AgentRef>> {
    names
        .iter()
        .map(|n| crate::identity::resolve_any(tx, tx.node_id, n))
        .collect()
}

pub(crate) fn send_tx(tx: &Tx<'_>, input: &SendMessage) -> Result<Message> {
    send_inner_tx(tx, input, true)
}

fn send_inner_tx(tx: &Tx<'_>, input: &SendMessage, touch_sender: bool) -> Result<Message> {
    check_text(&input.subject, &input.body)?;
    if input.to.is_empty() {
        return Err(Error::Invalid("at least one recipient is required".into()));
    }
    let sender = crate::identity::resolve_acting_agent(tx, tx.node_id, &input.from)?;
    let to = resolve_all(tx, &input.to)?;
    let cc = resolve_all(tx, &input.cc)?;
    deliver_tx(
        tx,
        input,
        &sender,
        &to,
        &cc,
        DeliverySource::Agent { touch_sender },
    )
}

/// An automatic notice from one local agent to another, both known by id. Nothing is
/// resolved by display address, which can have become ambiguous since the ids were stored.
/// `input.from`, `to` and `cc` are ignored; the sender is not touched.
pub(crate) fn send_notice_tx(
    tx: &Tx<'_>,
    from_id: &str,
    to_id: &str,
    input: &SendMessage,
) -> Result<Message> {
    send_by_id_tx(tx, from_id, to_id, input, false)
}

/// A message from one local agent to another, both known by id, sent on the sender's
/// explicit behalf: like [`send_notice_tx`], but the sender's activity is recorded.
pub(crate) fn send_by_id_tx(
    tx: &Tx<'_>,
    from_id: &str,
    to_id: &str,
    input: &SendMessage,
    touch_sender: bool,
) -> Result<Message> {
    check_text(&input.subject, &input.body)?;
    let sender = agent_by_id(tx, from_id)?;
    let to = [agent_by_id(tx, to_id)?];
    deliver_tx(
        tx,
        input,
        &sender,
        &to,
        &[],
        DeliverySource::Agent { touch_sender },
    )
}

fn agent_by_id(tx: &Tx<'_>, agent_id: &str) -> Result<AgentRef> {
    tx.query_row(
        "SELECT agent_id, address, node_id FROM agents WHERE agent_id = ?1",
        [agent_id],
        |r| {
            Ok(AgentRef {
                id: r.get(0)?,
                address: r.get(1)?,
                node_id: r.get(2)?,
            })
        },
    )
    .optional()?
    .ok_or_else(|| Error::NotFound(format!("unknown agent id {agent_id:?}")))
}

enum DeliverySource {
    Agent { touch_sender: bool },
    Alert(String),
}

/// Store and deliver a message whose sender and recipients are already resolved.
fn deliver_tx(
    tx: &Tx<'_>,
    input: &SendMessage,
    sender: &AgentRef,
    to: &[AgentRef],
    cc: &[AgentRef],
    source: DeliverySource,
) -> Result<Message> {
    let (message_id, event_actor, touch_sender) = match source {
        DeliverySource::Agent { touch_sender } => (new_id(), sender.address.as_str(), touch_sender),
        DeliverySource::Alert(id) => (id, "system", false),
    };
    let thread_id = match (&input.reply_to, &input.thread_id) {
        (Some(parent), given) => {
            let parent_thread: String = tx
                .query_row(
                    "SELECT thread_id FROM messages WHERE message_id = ?1",
                    [parent],
                    |r| r.get(0),
                )
                .optional()?
                .ok_or_else(|| Error::NotFound(format!("unknown message {parent:?}")))?;
            if given.as_ref().is_some_and(|t| *t != parent_thread) {
                return Err(Error::Invalid(
                    "thread_id does not match the thread of reply_to".into(),
                ));
            }
            parent_thread
        }
        (None, Some(thread)) => {
            let exists = tx
                .query_row(
                    "SELECT 1 FROM messages WHERE thread_id = ?1 LIMIT 1",
                    [thread],
                    |_| Ok(()),
                )
                .optional()?
                .is_some();
            if !exists {
                return Err(Error::NotFound(format!("unknown thread {thread:?}")));
            }
            thread.clone()
        }
        (None, None) => message_id.clone(),
    };

    // Each agent receives a message once; `to` wins over `cc`.
    let mut recipients: Vec<(&AgentRef, &str)> = Vec::new();
    for (list, role) in [(&to, "to"), (&cc, "cc")] {
        for agent in list.iter() {
            if !recipients.iter().any(|(a, _)| a.id == agent.id) {
                recipients.push((agent, role));
            }
        }
    }
    let addrs = |role: &str| -> Vec<String> {
        recipients
            .iter()
            .filter(|(_, r)| *r == role)
            .map(|(a, _)| a.address.clone())
            .collect()
    };

    // Recipients on other nodes travel through the hub; requests stay node-local.
    let mut foreign_nodes: Vec<String> = recipients
        .iter()
        .map(|(a, _)| a.node_id.clone())
        .filter(|n| n != tx.node_id)
        .collect();
    foreign_nodes.sort();
    foreign_nodes.dedup();
    if !foreign_nodes.is_empty() {
        if crate::actor_leases::reserved_presence(tx, &sender.id)? {
            return Err(Error::Forbidden(
                "joined actor mail is local to this node".into(),
            ));
        }
        if input.request.is_some() {
            return Err(Error::Invalid(
                "requests are node-local: open them only with agents on this node".into(),
            ));
        }
        for node in &foreign_nodes {
            crate::federation::allowed_towards(tx, node, crate::federation::Perm::SendMail)?;
        }
    }
    let mut recipient_nodes = vec![tx.node_id.to_string()];
    recipient_nodes.extend(foreign_nodes);
    let request_id = input.request.as_ref().map(|_| new_id());
    let event_id = tx.emit(
        event_actor,
        "message.sent",
        json!({
            "message_id": message_id,
            "thread_id": thread_id,
            "reply_to": input.reply_to,
            "from": sender.address,
            "to": addrs("to"),
            "cc": addrs("cc"),
            "subject": input.subject,
            "body": input.body,
            "importance": input.importance.as_str(),
            "ack_required": input.ack_required,
            "request_id": request_id,
            "sender_id": sender.id,
            "recipients": recipients
                .iter()
                .map(|(a, role)| json!({ "agent_id": a.id, "node_id": a.node_id, "role": role }))
                .collect::<Vec<_>>(),
            "recipient_nodes": recipient_nodes,
        }),
    )?;
    tx.execute(
        "INSERT INTO messages (message_id, node_id, thread_id, reply_to, sender_id, subject, body,
           importance, ack_required, created_at, event_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            message_id,
            tx.node_id,
            thread_id,
            input.reply_to,
            sender.id,
            input.subject,
            input.body,
            input.importance.as_str(),
            input.ack_required,
            tx.now,
            event_id
        ],
    )?;
    for (agent, role) in &recipients {
        tx.execute(
            "INSERT INTO deliveries (message_id, agent_id, node_id, role) VALUES (?1, ?2, ?3, ?4)",
            params![message_id, agent.id, agent.node_id, role],
        )?;
    }
    if let (Some(req), Some(request_id)) = (&input.request, &request_id) {
        create_request_tx(
            tx,
            request_id,
            sender,
            &message_id,
            &thread_id,
            &input.subject,
            req.due_in_seconds,
        )?;
    }
    if touch_sender {
        touch(tx, &sender.id)?;
    }
    load_message(tx, &message_id)
}

pub(crate) fn touch(tx: &Tx<'_>, agent_id: &str) -> Result<()> {
    tx.execute(
        "UPDATE agents SET last_seen_at = ?2, status = 'active' WHERE agent_id = ?1",
        params![agent_id, tx.now],
    )?;
    Ok(())
}

pub(crate) fn inbox_page(
    conn: &Connection,
    agent_id: &str,
    address: &str,
    query: InboxQuery,
    new_only: bool,
) -> Result<ActorInbox> {
    let (unread, urgent_unread, awaiting_ack): (u32, u32, u32) = conn.query_row(
        "SELECT
           count(*) FILTER (WHERE d.read_at IS NULL),
           count(*) FILTER (WHERE d.read_at IS NULL AND m.importance IN ('high', 'urgent')),
           count(*) FILTER (WHERE m.ack_required = 1 AND d.acked_at IS NULL)
         FROM deliveries d JOIN messages m ON m.message_id = d.message_id
         WHERE d.agent_id = ?1",
        [agent_id],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
    )?;
    let limit = if query.limit == 0 { 50 } else { query.limit };
    let mut stmt = conn.prepare(
        "SELECT d.message_id, d.role, d.read_at, d.acked_at
         FROM deliveries d JOIN messages m ON m.message_id = d.message_id
         WHERE d.agent_id = ?1
           AND (?2 = 0 OR d.read_at IS NULL)
           AND (?3 = 0 OR m.importance IN ('high', 'urgent'))
           AND (?5 = 0 OR NOT EXISTS (SELECT 1 FROM announcements a
             WHERE a.agent_id = d.agent_id AND a.message_id = d.message_id))
         ORDER BY CASE WHEN ?5 THEN d.rowid END ASC, m.created_at DESC, m.message_id DESC
         LIMIT ?4",
    )?;
    let rows = stmt
        .query_map(
            params![
                agent_id,
                query.unread_only,
                query.urgent_only,
                limit,
                new_only
            ],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, Option<i64>>(3)?,
                ))
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let messages = rows
        .into_iter()
        .map(|(id, role, read_at, acked_at)| {
            Ok(InboxItem {
                message: load_message(conn, &id)?,
                role,
                read_at: fmt_opt(read_at),
                acked_at: fmt_opt(acked_at),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(ActorInbox {
        agent: address.to_owned(),
        unread,
        urgent_unread,
        awaiting_ack,
        messages,
    })
}

/// Most times a Stop hook may continue one session with new mail.
pub const MAX_STOP_CONTINUES: u32 = 3;

impl Store {
    pub(crate) fn deliver_inbox_alert(
        &self,
        subscriber: &str,
        event_id: &str,
        subject: String,
        body: Vec<u8>,
    ) -> Result<()> {
        self.write(|tx| {
            let agent = crate::identity::resolve_any(tx, tx.node_id, subscriber)?;
            if agent.node_id != tx.node_id || agent.address != subscriber {
                return Err(Error::Forbidden(
                    "alert recipient must be an exact local address".into(),
                ));
            }
            let id = format!(
                "alert_{}",
                crate::crypto::sha256_hex(format!("{}:{event_id}", agent.id).as_bytes())
            );
            if tx.query_row(
                "SELECT EXISTS (SELECT 1 FROM messages WHERE message_id = ?1)",
                [&id],
                |row| row.get::<_, bool>(0),
            )? {
                return Ok(());
            }
            let message = SendMessage {
                subject,
                body: String::from_utf8(body)
                    .map_err(|_| Error::Invalid("invalid alert body".into()))?,
                ..Default::default()
            };
            deliver_tx(
                tx,
                &message,
                &agent,
                std::slice::from_ref(&agent),
                &[],
                DeliverySource::Alert(id.clone()),
            )?;
            // Inbox, hook and wake are independently selected alert channels.
            tx.execute(
                "INSERT INTO announcements (agent_id, message_id, channel, announced_at)
                 VALUES (?1, ?2, 'alert_inbox', ?3)",
                params![agent.id, id, tx.now],
            )?;
            Ok(())
        })
    }

    /// Send a message (optionally opening a request) to one or more agents.
    pub fn send_message(&self, input: SendMessage) -> Result<Message> {
        let guarded = self.is_actor_caller();
        let outcome: std::result::Result<Message, SendRefusal> = self.write(|tx| {
            if guarded {
                check_text(&input.subject, &input.body)?;
                if input.to.is_empty() {
                    return Err(Error::Invalid("at least one recipient is required".into()));
                }
                let sender = crate::identity::resolve_acting_agent(tx, tx.node_id, &input.from)?;
                let to = resolve_all(tx, &input.to)?;
                let cc = resolve_all(tx, &input.cc)?;
                let mut recipients: Vec<(&AgentRef, &str)> = Vec::new();
                for (list, role) in [(&to, "to"), (&cc, "cc")] {
                    for agent in list.iter() {
                        if !recipients.iter().any(|(a, _)| a.id == agent.id) {
                            recipients.push((agent, role));
                        }
                    }
                }
                if let Some(refusal) =
                    check_loop_guard_tx(tx, &sender, &recipients, &input.subject, &input.body)?
                {
                    emit_send_refusal_tx(tx, &refusal)?;
                    return Ok(Err(refusal));
                }
                return Ok(Ok(deliver_tx(
                    tx,
                    &input,
                    &sender,
                    &to,
                    &cc,
                    DeliverySource::Agent { touch_sender: true },
                )?));
            }
            Ok(Ok(send_tx(tx, &input)?))
        })?;
        match outcome {
            Ok(msg) => Ok(msg),
            Err(refusal) => Err(Error::Invalid(format!(
                "{}: {}",
                refusal.code, refusal.message
            ))),
        }
    }

    /// Reply within the original message's thread.
    pub fn reply(&self, input: Reply) -> Result<Message> {
        let guarded = self.is_actor_caller();
        let outcome: std::result::Result<Message, SendRefusal> = self.write(|tx| {
            let me = crate::identity::resolve_acting_agent(tx, tx.node_id, &input.from)?;
            let visible: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM messages m WHERE m.message_id = ?1
                 AND (m.sender_id = ?2 OR EXISTS (SELECT 1 FROM deliveries d
                   WHERE d.message_id = m.message_id AND d.agent_id = ?2)))",
                params![input.message_id, me.id],
                |row| row.get(0),
            )?;
            if !visible {
                return Err(Error::NotFound("unknown message in your mail".into()));
            }
            let original = load_message(tx, &input.message_id)?;
            let mut to = vec![original.from.clone()];
            let mut cc = Vec::new();
            if input.all {
                to.extend(original.to.iter().cloned());
                cc.extend(original.cc.iter().cloned());
            }
            to.retain(|a| *a != me.address);
            cc.retain(|a| *a != me.address);
            if to.is_empty() {
                // Replying to your own message: address the original recipients.
                to = original.to.clone();
            }
            let subject = reply_subject(&original.subject);
            let send = SendMessage {
                from: input.from.clone(),
                to,
                cc,
                subject,
                body: input.body.clone(),
                importance: input.importance.unwrap_or(original.importance),
                ack_required: input.ack_required,
                reply_to: Some(original.message_id.clone()),
                thread_id: None,
                request: None,
            };
            if guarded {
                check_text(&send.subject, &send.body)?;
                let to_refs = resolve_all(tx, &send.to)?;
                let cc_refs = resolve_all(tx, &send.cc)?;
                let mut recipients: Vec<(&AgentRef, &str)> = Vec::new();
                for (list, role) in [(&to_refs, "to"), (&cc_refs, "cc")] {
                    for agent in list.iter() {
                        if !recipients.iter().any(|(a, _)| a.id == agent.id) {
                            recipients.push((agent, role));
                        }
                    }
                }
                if let Some(refusal) =
                    check_loop_guard_tx(tx, &me, &recipients, &send.subject, &send.body)?
                {
                    emit_send_refusal_tx(tx, &refusal)?;
                    return Ok(Err(refusal));
                }
                return Ok(Ok(deliver_tx(
                    tx,
                    &send,
                    &me,
                    &to_refs,
                    &cc_refs,
                    DeliverySource::Agent { touch_sender: true },
                )?));
            }
            Ok(Ok(send_tx(tx, &send)?))
        })?;
        match outcome {
            Ok(msg) => Ok(msg),
            Err(refusal) => Err(Error::Invalid(format!(
                "{}: {}",
                refusal.code, refusal.message
            ))),
        }
    }

    /// New messages for a hook to show an actor, oldest first. In one transaction it picks at
    /// most `limit` unread deliveries that no channel has announced and marks them
    /// announced for `channel` (`session_start`, `prompt`, `post_tool` or `stop`), so the
    /// same message is never injected twice. It never marks anything read or acknowledged:
    /// the agent does that. `more` counts new messages left for a later call. The proof is
    /// checked first, so a forged, stale or closed one is refused even when no mail waits.
    /// The `stop` channel works at most [`MAX_STOP_CONTINUES`] times per session.
    pub fn take_actor_new_mail(
        &self,
        proof: &ActorProof,
        channel: &str,
        client: Option<&str>,
        limit: u32,
    ) -> Result<ActorNewMail> {
        // No unread unannounced mail is the common case: do not take the write lock for
        // it. The proof is checked first, so a wrong proof never learns whether mail waits.
        let any = self.read(|conn| {
            let snapshot = conn.unchecked_transaction()?;
            let actor = crate::actor_leases::actor_for_read(&snapshot, proof, self.now())?;
            let any = snapshot.query_row(
                "SELECT EXISTS (SELECT 1 FROM deliveries d
                 WHERE d.agent_id = ?1 AND d.read_at IS NULL
                   AND NOT EXISTS (SELECT 1 FROM announcements a
                                   WHERE a.agent_id = d.agent_id AND a.message_id = d.message_id))",
                [&actor.actor_id],
                |r| r.get::<_, bool>(0),
            )?;
            let spent = any
                && channel == "stop"
                && stop_continues_used(&snapshot, &actor.actor_id, actor.session_epoch)?
                    >= MAX_STOP_CONTINUES;
            snapshot.commit()?;
            Ok(any && !spent)
        })?;
        if !any {
            return Ok(ActorNewMail {
                items: Vec::new(),
                more: 0,
            });
        }
        self.write(|tx| {
            let actor = crate::actor_leases::actor_for_read(tx, proof, tx.now)?;
            let empty = ActorNewMail {
                items: Vec::new(),
                more: 0,
            };
            // Two agents that answer each other must not keep each other running: a
            // session gets a limited number of Stop continuations. Its mail still shows
            // at the next session start, prompt or tool call.
            if channel == "stop"
                && stop_continues_used(tx, &actor.actor_id, actor.session_epoch)?
                    >= MAX_STOP_CONTINUES
            {
                return Ok(empty);
            }
            let candidates: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT d.message_id FROM deliveries d
                     WHERE d.agent_id = ?1 AND d.read_at IS NULL
                       AND NOT EXISTS (SELECT 1 FROM announcements a
                                       WHERE a.agent_id = d.agent_id AND a.message_id = d.message_id)
                     ORDER BY d.rowid ASC LIMIT 200",
                )?;
                let rows = stmt.query_map([&actor.actor_id], |r| r.get(0))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            if candidates.is_empty() {
                return Ok(empty);
            }
            let me = AgentRef {
                id: actor.actor_id.clone(),
                address: actor.name.clone(),
                node_id: tx.node_id.to_string(),
            };
            // Suppressed rows (closed holds, repeats) must not use up the slice: go on
            // until `limit` are claimed or the candidates run out.
            let limit = limit as usize;
            let mut claimed: Vec<String> = Vec::new();
            let mut at = 0;
            while claimed.len() < limit && at < candidates.len() {
                let end = (at + (limit - claimed.len())).min(candidates.len());
                claimed.extend(crate::stats::claim_announcements_quiet(
                    tx,
                    &me,
                    &candidates[at..end],
                    channel,
                )?);
                at = end;
            }
            crate::stats::emit_notified(
                tx,
                &me,
                &claimed,
                channel,
                client,
                Some(actor.session_epoch),
            )?;
            let mut items = Vec::new();
            for id in &claimed {
                let message = load_message(tx, id)?;
                items.push(NewMail {
                    message_id: message.message_id,
                    from: message.from,
                    subject: message.subject,
                    importance: message.importance,
                });
            }
            Ok(ActorNewMail {
                items,
                more: tx.query_row(
                    "SELECT COUNT(*) FROM deliveries d
                     WHERE d.agent_id = ?1 AND d.read_at IS NULL
                       AND NOT EXISTS (SELECT 1 FROM announcements a
                                       WHERE a.agent_id = d.agent_id AND a.message_id = d.message_id)",
                    [&actor.actor_id],
                    |r| r.get::<_, u32>(0),
                )?,
            })
        })
    }

    /// Messages delivered to `who`, newest first, plus counters and relevant requests.
    pub fn inbox(&self, who: &str, query: InboxQuery) -> Result<Inbox> {
        // A view must not materialize expiry or claim notifications.
        self.read(|conn| {
            let me = resolve_agent(conn, self.node_id(), who)?;
            let page = inbox_page(conn, &me.id, &me.address, query, false)?;
            let requests = list_requests_for_inbox(conn, &me.id)?;
            Ok(Inbox {
                agent: me.address,
                unread: page.unread,
                urgent_unread: page.urgent_unread,
                awaiting_ack: page.awaiting_ack,
                messages: page.messages,
                requests,
            })
        })
    }

    /// Proof-bound actor inbox page, newest first, without the unbounded request list.
    /// Reading messages leaves their delivery state untouched. Joined actors report
    /// presence with the call.
    pub fn actor_inbox(&self, proof: &ActorProof, query: InboxQuery) -> Result<ActorInbox> {
        self.touch_joined_actor(proof, false)?;
        if query.limit > MAX_ACTOR_INBOX_MESSAGES {
            return Err(Error::Invalid(format!(
                "actor inbox limit exceeds {MAX_ACTOR_INBOX_MESSAGES}"
            )));
        }
        self.read(|conn| {
            // Bind authorization, unread count and message selection to one snapshot.
            let snapshot = conn.unchecked_transaction()?;
            let actor = crate::actor_leases::actor_for_read(&snapshot, proof, self.now())?;
            let page = inbox_page(&snapshot, &actor.actor_id, &actor.name, query, false)?;
            snapshot.commit()?;
            Ok(page)
        })
    }

    /// Read-only, delivery-ordered inbox page strictly after an opaque per-recipient
    /// cursor. Leaves `read_at`, `acked_at`, and `announcements` untouched.
    pub fn actor_inbox_after(
        &self,
        proof: &ActorProof,
        after: Option<&str>,
        limit: u32,
        unread_only: bool,
        urgent_only: bool,
    ) -> Result<OrderedInbox> {
        let limit = limit.clamp(1, MAX_ACTOR_INBOX_MESSAGES);
        self.read(|conn| {
            let snapshot = conn.unchecked_transaction()?;
            let actor = crate::actor_leases::actor_for_read(&snapshot, proof, self.now())?;
            let after_rowid = match after {
                Some(raw) => decode_inbox_cursor(raw, &actor.actor_id)?,
                None => 0,
            };
            let fetch = (limit as usize) + 1;
            let mut stmt = snapshot.prepare(
                "SELECT d.rowid, d.message_id, d.role, d.read_at, d.acked_at
                 FROM deliveries d
                 JOIN messages m ON m.message_id = d.message_id
                 WHERE d.agent_id = ?1
                   AND d.rowid > ?2
                   AND (?3 = 0 OR d.read_at IS NULL)
                   AND (?4 = 0 OR m.importance IN ('high', 'urgent'))
                 ORDER BY d.rowid ASC
                 LIMIT ?5",
            )?;
            struct DeliveryRow {
                rowid: i64,
                message_id: String,
                role: String,
                read_at: Option<i64>,
                acked_at: Option<i64>,
            }
            let mut rows: Vec<DeliveryRow> = stmt
                .query_map(
                    params![
                        actor.actor_id,
                        after_rowid,
                        i32::from(unread_only),
                        i32::from(urgent_only),
                        fetch as i64
                    ],
                    |r| {
                        Ok(DeliveryRow {
                            rowid: r.get(0)?,
                            message_id: r.get(1)?,
                            role: r.get(2)?,
                            read_at: r.get(3)?,
                            acked_at: r.get(4)?,
                        })
                    },
                )?
                .collect::<rusqlite::Result<_>>()?;
            drop(stmt);
            let has_more = rows.len() > limit as usize;
            if has_more {
                rows.truncate(limit as usize);
            }
            let last_rowid = rows.last().map(|r| r.rowid);
            let mut messages = Vec::with_capacity(rows.len());
            for row in rows {
                let message = load_message(&snapshot, &row.message_id)?;
                messages.push(InboxItem {
                    message,
                    role: row.role,
                    read_at: row.read_at.map(fmt_ts),
                    acked_at: row.acked_at.map(fmt_ts),
                });
            }
            let next_cursor = last_rowid
                .map(|rowid| encode_inbox_cursor(&actor.actor_id, rowid))
                .or_else(|| after.filter(|s| !s.is_empty()).map(str::to_string));
            snapshot.commit()?;
            Ok(OrderedInbox {
                agent: actor.name,
                messages,
                next_cursor,
                has_more,
            })
        })
    }

    /// Read-only check for the earliest reply to `after_message_id` inside `thread_id`
    /// delivered to the actor authenticated by `proof` from another sender.
    pub fn actor_thread_reply_after(
        &self,
        proof: &ActorProof,
        thread_id: &str,
        after_message_id: &str,
    ) -> Result<Option<Message>> {
        self.read(|conn| {
            let snapshot = conn.unchecked_transaction()?;
            let actor = crate::actor_leases::actor_for_read(&snapshot, proof, self.now())?;
            let after_rowid: i64 = snapshot
                .query_row(
                    "SELECT rowid FROM messages WHERE message_id = ?1",
                    [after_message_id],
                    |r| r.get(0),
                )
                .optional()?
                .unwrap_or(0);
            let reply_id: Option<String> = snapshot
                .query_row(
                    "SELECT m.message_id
                     FROM messages m
                     JOIN deliveries d ON d.message_id = m.message_id
                     WHERE m.thread_id = ?1
                       AND m.rowid > ?2
                       AND m.message_id != ?3
                       AND m.reply_to IS NOT NULL
                       AND m.sender_id != ?4
                       AND d.agent_id = ?4
                     ORDER BY m.rowid ASC
                     LIMIT 1",
                    params![thread_id, after_rowid, after_message_id, actor.actor_id],
                    |r| r.get(0),
                )
                .optional()?;
            let msg = reply_id
                .as_deref()
                .map(|id| load_message(&snapshot, id))
                .transpose()?;
            snapshot.commit()?;
            Ok(msg)
        })
    }

    /// Atomically take the next page of unannounced actor mail.
    pub fn take_actor_cli_mail(&self, proof: &ActorProof, limit: u32) -> Result<ActorInbox> {
        self.touch_joined_actor(proof, false)?;
        if !(1..=MAX_ACTOR_INBOX_MESSAGES).contains(&limit) {
            return Err(Error::Invalid("invalid actor inbox limit".into()));
        }
        self.write(|tx| {
            let actor = crate::actor_leases::actor_for_read(tx, proof, tx.now)?;
            let page = inbox_page(
                tx,
                &actor.actor_id,
                &actor.name,
                InboxQuery {
                    limit,
                    unread_only: true,
                    urgent_only: false,
                },
                true,
            )?;
            for item in &page.messages {
                tx.execute(
                    "INSERT INTO announcements (agent_id, message_id, channel, announced_at)
                     VALUES (?1, ?2, 'agent_cli', ?3)",
                    params![actor.actor_id, item.message.message_id, tx.now],
                )?;
            }
            Ok(page)
        })
    }

    /// Unread messages for `who` that no channel has announced yet (see
    /// [`Store::claim_announcement`]), newest first. For a known `floor` message, return
    /// deliveries inserted after it locally for that agent; an empty floor means
    /// no floor. An unknown floor retains the legacy ULID comparison. Read only (no sweep,
    /// no presence update), so a hook can afford it on every tool call.
    pub fn unannounced(&self, who: &str, floor: &str, limit: u32) -> Result<UnreadAfter> {
        self.read(|conn| {
            let me = resolve_agent(conn, self.node_id(), who)?;
            let (count, urgent): (u32, u32) = conn.query_row(
                "SELECT count(*), count(*) FILTER (WHERE m.importance IN ('high', 'urgent'))
                 FROM deliveries d JOIN messages m ON m.message_id = d.message_id
                 WHERE d.agent_id = ?1 AND d.read_at IS NULL
                   AND (?2 = '' OR CASE WHEN EXISTS (SELECT 1 FROM deliveries WHERE message_id = ?2 AND agent_id = ?1)
                        THEN d.rowid > (SELECT rowid FROM deliveries WHERE message_id = ?2 AND agent_id = ?1)
                        ELSE d.message_id > ?2 END)
                   AND NOT EXISTS (SELECT 1 FROM announcements a
                                   WHERE a.agent_id = d.agent_id AND a.message_id = d.message_id)",
                params![me.id, floor],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            let mut items = Vec::new();
            if count > 0 {
                let mut stmt = conn.prepare(
                    "SELECT m.message_id, coalesce(s.address, s.name), m.subject, m.importance,
                       m.created_at,
                       (SELECT r.request_id FROM requests r WHERE r.message_id = m.message_id
                        LIMIT 1)
                     FROM deliveries d JOIN messages m ON m.message_id = d.message_id
                     JOIN agents s ON s.agent_id = m.sender_id
                     WHERE d.agent_id = ?1 AND d.read_at IS NULL
                       AND (?2 = '' OR CASE WHEN EXISTS (SELECT 1 FROM deliveries WHERE message_id = ?2 AND agent_id = ?1)
                            THEN d.rowid > (SELECT rowid FROM deliveries WHERE message_id = ?2 AND agent_id = ?1)
                            ELSE d.message_id > ?2 END)
                       AND NOT EXISTS (SELECT 1 FROM announcements a
                                       WHERE a.agent_id = d.agent_id
                                         AND a.message_id = d.message_id)
                     ORDER BY d.rowid DESC LIMIT ?3",
                )?;
                items = stmt
                    .query_map(params![me.id, floor, limit.max(1)], |r| {
                        let importance: String = r.get(3)?;
                        Ok(UnreadItem {
                            message_id: r.get(0)?,
                            from: r.get(1)?,
                            subject: r.get(2)?,
                            importance: importance.parse().unwrap_or_default(),
                            created_at: fmt_ts(r.get(4)?),
                            request_id: r.get(5)?,
                        })
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
            }
            Ok(UnreadAfter {
                agent: me.address,
                count,
                urgent,
                items,
            })
        })
    }

    /// Mark deliveries read, and acknowledged too when `ack` is set.
    pub fn acknowledge(&self, who: &str, message_ids: &[String], ack: bool) -> Result<AckOutcome> {
        if message_ids.is_empty() {
            return Err(Error::Invalid("no message ids given".into()));
        }
        self.write(|tx| {
            let me = crate::identity::resolve_acting_agent(tx, tx.node_id, who)?;
            let mut updated = Vec::new();
            let mut unchanged = Vec::new();
            for id in message_ids {
                let state: Option<(Option<i64>, Option<i64>)> = tx
                    .query_row(
                        "SELECT read_at, acked_at FROM deliveries WHERE message_id = ?1 AND agent_id = ?2",
                        params![id, me.id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                let Some((read_at, acked_at)) = state else {
                    return Err(Error::NotFound(format!(
                        "message {id:?} was not delivered to {}",
                        me.address
                    )));
                };
                let mark_read = read_at.is_none();
                let mark_ack = ack && acked_at.is_none();
                if !mark_read && !mark_ack {
                    unchanged.push(id.clone());
                    continue;
                }
                let kind = if mark_ack { "delivery.acked" } else { "delivery.read" };
                let message_node: String = tx.query_row(
                    "SELECT node_id FROM messages WHERE message_id = ?1",
                    [id],
                    |r| r.get(0),
                )?;
                tx.emit(
                    &me.address,
                    kind,
                    json!({ "message_id": id, "agent_id": me.id, "message_node": message_node }),
                )?;
                tx.execute(
                    "UPDATE deliveries SET
                       read_at = coalesce(read_at, ?3),
                       acked_at = CASE WHEN ?4 THEN coalesce(acked_at, ?3) ELSE acked_at END
                     WHERE message_id = ?1 AND agent_id = ?2",
                    params![id, me.id, tx.now, mark_ack],
                )?;
                updated.push(id.clone());
            }
            touch(tx, &me.id)?;
            Ok(AckOutcome {
                agent: me.address,
                updated,
                unchanged,
            })
        })
    }

    /// Threads `who` has sent to or received in, most recently active first.
    pub fn threads(&self, who: &str, limit: u32) -> Result<Vec<ThreadSummary>> {
        self.read(|conn| {
            let me = resolve_agent(conn, self.node_id(), who)?;
            let limit = if limit == 0 { 50 } else { limit };
            let mut stmt = conn.prepare(
                "SELECT m.thread_id, count(*), max(m.created_at),
                   (SELECT count(*) FROM deliveries d JOIN messages m2 ON m2.message_id = d.message_id
                     WHERE m2.thread_id = m.thread_id AND d.agent_id = ?1 AND d.read_at IS NULL),
                   (SELECT subject FROM messages f WHERE f.message_id = m.thread_id)
                 FROM messages m
                 WHERE m.thread_id IN (
                   SELECT thread_id FROM messages WHERE sender_id = ?1
                   UNION
                   SELECT m3.thread_id FROM deliveries d3 JOIN messages m3 ON m3.message_id = d3.message_id
                    WHERE d3.agent_id = ?1)
                 GROUP BY m.thread_id
                 ORDER BY max(m.created_at) DESC
                 LIMIT ?2",
            )?;
            let rows = stmt
                .query_map(params![me.id, limit], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, u32>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, u32>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.into_iter()
                .map(|(thread_id, messages, last_at, unread, subject)| {
                    let participants = thread_participants(conn, &thread_id)?;
                    Ok(ThreadSummary {
                        subject: subject.unwrap_or_default(),
                        thread_id,
                        messages,
                        unread,
                        participants,
                        last_at: fmt_ts(last_at),
                    })
                })
                .collect()
        })
    }

    /// All messages in a thread, oldest first.
    pub fn thread(&self, thread_id: &str) -> Result<Thread> {
        self.read(|conn| {
            let mut stmt = conn.prepare(
                "SELECT message_id FROM messages WHERE thread_id = ?1 ORDER BY created_at, message_id",
            )?;
            let ids = stmt
                .query_map([thread_id], |r| r.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if ids.is_empty() {
                return Err(Error::NotFound(format!("unknown thread {thread_id:?}")));
            }
            let messages = ids
                .iter()
                .map(|id| load_message(conn, id))
                .collect::<Result<Vec<_>>>()?;
            Ok(Thread {
                thread_id: thread_id.to_string(),
                messages,
            })
        })
    }

    pub fn message(&self, message_id: &str) -> Result<Message> {
        self.read(|conn| load_message(conn, message_id))
    }
}

fn thread_participants(conn: &Connection, thread_id: &str) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(
        "SELECT DISTINCT a.address, NULL FROM agents a
         LEFT JOIN projects p ON p.project_id = a.project_id
         WHERE a.agent_id IN (
           SELECT sender_id FROM messages WHERE thread_id = ?1
           UNION
           SELECT d.agent_id FROM deliveries d JOIN messages m ON m.message_id = d.message_id
            WHERE m.thread_id = ?1)
         ORDER BY a.address",
    )?;
    let rows = stmt.query_map([thread_id], |r| {
        Ok(address(
            &r.get::<_, String>(0)?,
            r.get::<_, Option<String>>(1)?.as_deref(),
        ))
    })?;
    Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
}

/// Stop continuations already used by a session epoch: one `push.notified` event on
/// channel `stop` is written per continuation that showed messages. Counting per epoch
/// ensures a resumed session (`epoch >= 2`) starts with a fresh continuation budget while
/// counting legacy events written without `session_epoch` only if they happened in the
/// current epoch (`ts >= session_scopes.opened_at`).
fn stop_continues_used(
    conn: &rusqlite::Connection,
    actor_id: &str,
    session_epoch: i64,
) -> Result<u32> {
    Ok(conn.query_row(
        "SELECT COUNT(*) FROM events WHERE kind = 'push.notified'
           AND json_extract(payload, '$.agent_id') = ?1
           AND json_extract(payload, '$.channel') = 'stop'
           AND (json_extract(payload, '$.session_epoch') = ?2
                OR (json_extract(payload, '$.session_epoch') IS NULL
                    AND ts >= COALESCE(
                        (SELECT s.opened_at FROM contract_actors ca
                         JOIN session_scopes s ON s.scope_id = ca.session_scope_id
                         WHERE ca.actor_id = ?1),
                        0
                    )))",
        rusqlite::params![actor_id, session_epoch],
        |r| r.get(0),
    )?)
}
