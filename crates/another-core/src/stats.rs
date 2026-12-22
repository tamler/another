//! Countable evidence that coordination happened: edits the edit hook stopped, holds it took,
//! mail pushed into running sessions (mid-task notices and Herdr wakes), whether pushed mail
//! was then read or answered, and requests claimed and completed.
//!
//! Everything is counted from the event log, so each number traces back to events with a
//! timestamp and the identities involved. `another stats` prints the result.

use std::collections::HashSet;

use rusqlite::{params, OptionalExtension};
use serde::Serialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::activity::Since;
use crate::error::Result;
use crate::mail::{load_message, Message};
use crate::store::{require_event_seq, Store};
use crate::time::fmt_ts;

/// Kinds this module writes.
pub const NOTICE_EVENT: &str = "push.notified";
pub const BLOCKED_EVENT: &str = "hold.blocked";

/// How many recent items `stats` lists next to the counts.
const MAX_ITEMS: usize = 50;

/// One edit the edit hook stopped.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct BlockedEdit {
    pub at: String,
    /// The agent that was stopped.
    pub agent: String,
    pub project: String,
    pub path: String,
    /// The agent holding it, its project and the held pattern.
    pub holder: String,
    pub holder_project: String,
    pub pattern: String,
}

/// One wake the daemon attempted.
#[derive(Debug, Clone, Serialize, schemars::JsonSchema)]
pub struct WakeRecord {
    pub at: String,
    pub agent: String,
    pub via: String,
    pub target: String,
    /// A `transport.wake` outcome (`started`, `not_started`, ...); `sent` or `failed` on
    /// events written before the transport interface.
    pub outcome: String,
    pub messages: u32,
}

/// Counts for a period. "Pushed" means a mid-task notice or a sent wake; prompt notices
/// are counted separately since they arrive anyway when the agent next gets a prompt.
#[derive(Debug, Clone, Default, Serialize, schemars::JsonSchema)]
pub struct TrialStats {
    pub since: String,
    pub until: String,
    /// Blocking notices recorded by the edit hook. Repeated attempts against an unchanged
    /// set of blockers are omitted by current builds; older events count every attempt.
    pub edits_blocked: u32,
    /// Distinct (agent, holder, path) collisions among those, so retries count once.
    pub collisions: u32,
    /// Holds the edit hook took on files about to be edited.
    pub holds_auto_acquired: u32,
    /// Mid-task notices shown after a tool call.
    pub notices_mid_task: u32,
    /// Notices shown at a prompt.
    pub notices_prompt: u32,
    pub wakes_sent: u32,
    pub wakes_failed: u32,
    /// Distinct (agent, message) pairs delivered by a mid-task notice or a sent wake.
    pub messages_pushed: u32,
    /// Of those, how many the agent then read, acknowledged or replied to.
    pub pushes_acted_on: u32,
    pub requests_created: u32,
    pub requests_claimed: u32,
    pub requests_completed: u32,
    /// Most recent first, at most 50.
    pub blocked: Vec<BlockedEdit>,
    /// Most recent first, at most 50.
    pub wakes: Vec<WakeRecord>,
}

fn ids(message_ids: &[String]) -> Value {
    json!(message_ids)
}

/// Content identity for a push, including audience, request kind and thread context.
/// The body is hashed locally and never included in a push notice or suppression event.
fn notice_fingerprint(mut message: Message) -> Result<String> {
    message.to.sort();
    message.cc.sort();
    let thread = (message.thread_id != message.message_id).then_some(message.thread_id);
    let bytes = serde_json::to_vec(&json!({
        "from": message.from, "to": message.to, "cc": message.cc,
        "subject": message.subject, "body": message.body,
        "importance": message.importance, "ack": message.ack_required,
        "reply_to": message.reply_to, "thread": thread, "request": message.request_id.is_some(),
    }))?;
    Ok(format!("{:x}", Sha256::digest(bytes)))
}

fn note_pushed_messages(
    pushed: &mut Vec<(String, String, i64)>,
    agent_id: &str,
    messages: &[String],
    ts: i64,
) {
    let agent_id = agent_id.to_string();
    for message_id in messages {
        pushed.push((agent_id.clone(), message_id.clone(), ts));
    }
}

/// Give back the claims on `message_ids`, inside the caller's transaction.
pub(crate) fn release_announcement_tx(
    tx: &crate::store::Tx<'_>,
    agent_id: &str,
    message_ids: &[String],
) -> Result<()> {
    for id in message_ids {
        tx.execute(
            "DELETE FROM announcements WHERE agent_id = ?1 AND (message_id = ?2 OR duplicate_of = ?2)",
            params![agent_id, id],
        )?;
    }
    Ok(())
}

impl Store {
    /// Claim the right to announce `message_ids` to `agent`. In one transaction, each id that
    /// is an unread delivery to the agent and has not been announced by any channel yet is
    /// marked announced; those ids are returned, in the order given. Concurrent hooks and the
    /// daemon therefore never announce the same message twice: whoever claims it shows it.
    ///
    /// `channel` is `post_tool`, `prompt`, `stop`, `wake` or `session_start`. For `post_tool`,
    /// `prompt` and `stop` a `push.notified` event with every claimed id is written in the same
    /// transaction (the evidence `another stats` counts); a wake records its own event once
    /// it knows the outcome, and the session-start digest is not a push.
    pub fn claim_announcement(
        &self,
        agent: &str,
        message_ids: &[String],
        channel: &str,
        client: Option<&str>,
    ) -> Result<Vec<String>> {
        if message_ids.is_empty() {
            return Ok(Vec::new());
        }
        self.write(|tx| {
            let me = crate::identity::resolve_delivery_agent(tx, tx.node_id, agent)?;
            claim_announcement_tx(tx, &me, message_ids, channel, client)
        })
    }

    /// Give back a claim (a wake that could not be delivered), so another channel can
    /// announce those messages.
    pub fn release_announcement(&self, agent: &str, message_ids: &[String]) -> Result<()> {
        self.write(|tx| {
            let me = crate::identity::resolve_delivery_agent(tx, tx.node_id, agent)?;
            release_announcement_tx(tx, &me.id, message_ids)
        })
    }
}

/// [`Store::claim_announcement`], inside the caller's transaction.
pub(crate) fn claim_announcement_tx(
    tx: &crate::store::Tx<'_>,
    me: &crate::identity::AgentRef,
    message_ids: &[String],
    channel: &str,
    client: Option<&str>,
) -> Result<Vec<String>> {
    let claimed = claim_announcements_quiet(tx, me, message_ids, channel)?;
    emit_notified(tx, me, &claimed, channel, client, None)?;
    Ok(claimed)
}

/// Claim without the `push.notified` event, for a caller that claims in several steps
/// and emits one event for the whole delivery.
pub(crate) fn claim_announcements_quiet(
    tx: &crate::store::Tx<'_>,
    me: &crate::identity::AgentRef,
    message_ids: &[String],
    channel: &str,
) -> Result<Vec<String>> {
    let mut claimed = Vec::new();
    for id in message_ids {
        let eligible = tx
            .query_row(
                "SELECT 1 FROM deliveries d WHERE d.agent_id = ?1 AND d.message_id = ?2
                     AND d.read_at IS NULL AND NOT EXISTS (SELECT 1 FROM announcements a
                         WHERE a.agent_id = d.agent_id AND a.message_id = d.message_id)",
                params![me.id, id],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !eligible {
            continue;
        }
        let closed: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM requests r JOIN request_holds rh ON rh.request_id = r.request_id
                     WHERE r.message_id = ?1 AND r.status IN ('done', 'cancelled'))",
                    [id], |r| r.get(0),
                )?;
        let fingerprint = if closed {
            None
        } else {
            Some(notice_fingerprint(load_message(tx, id)?)?)
        };
        let duplicate: Option<String> = if let Some(key) = &fingerprint {
            tx.query_row(
                        "SELECT a.message_id FROM announcements a WHERE a.agent_id = ?1 AND a.fingerprint = ?2
                         AND a.duplicate_of IS NULL AND a.announced_at > ?3
                         AND NOT EXISTS (SELECT 1 FROM requests r WHERE r.message_id = a.message_id
                             AND r.status IN ('done', 'cancelled'))
                         ORDER BY a.announced_at DESC LIMIT 1",
                        params![me.id, key, tx.now - 300_000], |r| r.get(0),
                    ).optional()?
        } else {
            None
        };
        if closed || duplicate.is_some() {
            tx.emit(&me.address, "push.suppressed", json!({
                        "agent_id": me.id, "message_id": id, "duplicate_of": duplicate,
                        "reason": if closed { "hold request closed" } else { "identical push within five minutes" },
                    }))?;
        }
        let n = tx.execute(
                    "INSERT OR IGNORE INTO announcements (agent_id, message_id, channel, announced_at, fingerprint, duplicate_of)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                    params![me.id, id, channel, tx.now, fingerprint, duplicate],
                )?;
        if n > 0 && !closed && duplicate.is_none() {
            claimed.push(id.clone());
        }
    }
    Ok(claimed)
}

pub(crate) fn emit_notified(
    tx: &crate::store::Tx<'_>,
    me: &crate::identity::AgentRef,
    claimed: &[String],
    channel: &str,
    client: Option<&str>,
    session_epoch: Option<i64>,
) -> Result<()> {
    if !claimed.is_empty() && matches!(channel, "post_tool" | "prompt" | "stop") {
        let mut payload = json!({
            "agent_id": me.id,
            "agent": me.address,
            "channel": channel,
            "client": client,
            "message_ids": ids(claimed),
        });
        if let Some(epoch) = session_epoch {
            payload["session_epoch"] = json!(epoch);
        }
        tx.emit(&me.address, NOTICE_EVENT, payload)?;
    }
    Ok(())
}

impl Store {
    /// Count this node's coordination evidence since `since` (default: everything).
    pub fn trial_stats(&self, since: Option<Since>) -> Result<TrialStats> {
        self.read(|conn| {
            let (after_seq, after_ts): (i64, i64) = match &since {
                None => (0, i64::MIN),
                Some(Since::Time(t)) => (0, *t),
                Some(Since::After(id)) => (require_event_seq(conn, id)?, i64::MIN),
            };
            let mut stmt = conn.prepare(
                "SELECT ts, actor, kind, payload FROM events
                 WHERE node_id = ?1 AND seq > ?2 AND ts >= ?3
                   AND kind IN ('hold.blocked', 'hold.acquired', 'hold.updated',
                                'push.notified', 'push.woke', 'transport.wake', 'request.created',
                                'request.claimed', 'request.completed')
                 ORDER BY seq DESC",
            )?;
            let rows = stmt
                .query_map(params![self.node_id(), after_seq, after_ts], |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let mut out = TrialStats {
                since: match &since {
                    None => "the beginning".into(),
                    Some(Since::Time(t)) => fmt_ts(*t),
                    Some(Since::After(id)) => format!("after event {id}"),
                },
                until: fmt_ts(self.now()),
                ..Default::default()
            };
            let mut collisions = HashSet::new();
            // (agent_id, message_id, pushed at)
            let mut pushed: Vec<(String, String, i64)> = Vec::new();
            for (ts, actor, kind, payload) in rows {
                let p: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
                let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or("").to_string();
                let message_ids = || -> Vec<String> {
                    p.get("message_ids")
                        .and_then(Value::as_array)
                        .map(|a| {
                            a.iter()
                                .filter_map(Value::as_str)
                                .map(str::to_string)
                                .collect()
                        })
                        .unwrap_or_default()
                };
                match kind.as_str() {
                    "hold.blocked" => {
                        out.edits_blocked += 1;
                        let conflicts = p
                            .get("conflicts")
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();
                        for c in &conflicts {
                            let c = |k: &str| {
                                c.get(k).and_then(Value::as_str).unwrap_or("").to_string()
                            };
                            collisions.insert((actor.clone(), c("holder"), c("path")));
                            if out.blocked.len() < MAX_ITEMS {
                                out.blocked.push(BlockedEdit {
                                    at: fmt_ts(ts),
                                    agent: actor.clone(),
                                    project: s("project"),
                                    path: c("path"),
                                    holder: c("holder"),
                                    holder_project: c("project"),
                                    pattern: c("pattern"),
                                });
                            }
                        }
                    }
                    "hold.acquired" | "hold.updated" => {
                        if p.get("auto").and_then(Value::as_bool) == Some(true)
                            && kind == "hold.acquired"
                        {
                            out.holds_auto_acquired += 1;
                        }
                    }
                    "push.notified" => match s("channel").as_str() {
                        "post_tool" | "stop" => {
                            if s("channel") == "stop" {
                                out.notices_prompt += 1;
                            } else {
                                out.notices_mid_task += 1;
                            }
                            let agent_id = s("agent_id");
                            note_pushed_messages(&mut pushed, &agent_id, &message_ids(), ts);
                        }
                        _ => out.notices_prompt += 1,
                    },
                    "push.woke" => {
                        let messages = message_ids();
                        if s("outcome") == "sent" {
                            out.wakes_sent += 1;
                            let agent_id = s("agent_id");
                            note_pushed_messages(&mut pushed, &agent_id, &messages, ts);
                        } else {
                            out.wakes_failed += 1;
                        }
                        if out.wakes.len() < MAX_ITEMS {
                            out.wakes.push(WakeRecord {
                                at: fmt_ts(ts),
                                agent: actor.clone(),
                                via: s("via"),
                                target: s("target"),
                                outcome: s("outcome"),
                                messages: messages.len() as u32,
                            });
                        }
                    }
                    // Only the daemon wrote `push.woke`, so only its wakes are counted:
                    // `started` where `sent` counted, a failure as a failed wake, and the
                    // other outcomes as neither.
                    "transport.wake" if s("trigger") == "daemon" => {
                        let messages = message_ids();
                        if s("outcome") == "started" {
                            out.wakes_sent += 1;
                            let agent_id = s("agent_id");
                            note_pushed_messages(&mut pushed, &agent_id, &messages, ts);
                        } else if p.get("failure").and_then(Value::as_bool) == Some(true) {
                            out.wakes_failed += 1;
                        }
                        if out.wakes.len() < MAX_ITEMS {
                            out.wakes.push(WakeRecord {
                                at: fmt_ts(ts),
                                agent: actor.clone(),
                                via: s("transport"),
                                target: s("target"),
                                outcome: s("outcome"),
                                messages: messages.len() as u32,
                            });
                        }
                    }
                    "request.created" => out.requests_created += 1,
                    "request.claimed" => out.requests_claimed += 1,
                    "request.completed" => out.requests_completed += 1,
                    _ => {}
                }
            }
            out.collisions = collisions.len() as u32;
            // A message pushed more than once counts once, from its first push.
            pushed.sort_by_key(|(_, _, ts)| *ts);
            let mut seen = HashSet::new();
            for (agent_id, message_id, at) in pushed {
                if !seen.insert((agent_id.clone(), message_id.clone())) {
                    continue;
                }
                out.messages_pushed += 1;
                let acted: bool = conn.query_row(
                    "SELECT EXISTS (
                       SELECT 1 FROM deliveries WHERE message_id = ?1 AND agent_id = ?2
                         AND (read_at >= ?3 OR acked_at >= ?3))
                     OR EXISTS (
                       SELECT 1 FROM messages WHERE reply_to = ?1 AND sender_id = ?2
                         AND created_at >= ?3)",
                    params![message_id, agent_id, at],
                    |r| r.get(0),
                )?;
                if acted {
                    out.pushes_acted_on += 1;
                }
            }
            Ok(out)
        })
    }
}
