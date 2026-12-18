//! Directed requests. A timeout closes the request without approving anything.
use super::{get_request, Request, RequestStatus, MAX_REQUEST_NOTE_BYTES};
use crate::actor_leases::acting_agent;
use crate::mail::{owner_mail_tx, send_by_id_tx, system_mail_tx, NewRequest, SendMessage};
use crate::store::Tx;
use crate::{ActorProof, Error, Result, Store};
use rusqlite::{params, OptionalExtension};
use serde_json::json;

pub fn validate_decision_answer(text: &str) -> Result<()> {
    if text.trim().is_empty() {
        return Err(Error::Invalid("decision answer cannot be blank".into()));
    }
    crate::queue::within_bytes("decision answer", text, MAX_REQUEST_NOTE_BYTES)?;
    crate::queue::no_unsafe("decision answer", text, true)
}

impl Store {
    /// Address a local actor by its exact public address, or the terminal owner.
    pub fn ask_decision(
        &self,
        proof: &ActorProof,
        to: &str,
        question: &str,
        default: Option<&str>,
        timeout_seconds: Option<i64>,
    ) -> Result<Request> {
        if let Some(text) = default {
            validate_decision_answer(text)?;
        }
        self.write(|tx| {
            let worker = acting_agent(tx, tx.now, tx.node_id, proof)?;
            let target: Option<String> = if to == "owner" {
                None
            } else {
                Some(tx.query_row(
                    "SELECT a.agent_id FROM agents a JOIN contract_actors c ON c.actor_id = a.agent_id
                     WHERE a.node_id = ?1 AND a.address = ?2 AND c.retired_at IS NULL",
                    params![tx.node_id, to], |r| r.get(0),
                ).optional()?.ok_or_else(|| Error::Invalid("use a local actor address or owner".into()))?)
            };
            if target.as_deref() == Some(worker.id.as_str()) {
                return Err(Error::Invalid(
                    "a decision addressee must be another local actor or owner".into(),
                ));
            }
            let input = SendMessage {
                subject: question.into(),
                body: "Decision requested. Answer with another decision answer and the request ID.".into(),
                request: Some(NewRequest { due_in_seconds: timeout_seconds }),
                ..Default::default()
            };
            let message = match &target {
                Some(bot) => send_by_id_tx(tx, &worker.id, bot, &input, true)?,
                None => owner_mail_tx(tx, &worker.id, &input)?,
            };
            let id = message.request_id.expect("request was opened");
            tx.emit(&worker.address, "decision.requested", json!({
                "request_id": id, "agent": to, "status": "requested"
            }))?;
            tx.execute("UPDATE requests SET decision_to = ?2, decision_default = ?3, owner_id = ?4
                        WHERE request_id = ?1", params![id, to, default, target])?;
            get_request(tx, &id)
        })
    }

    /// The local CLI supplies None only after its terminal owner confirmation.
    pub fn answer_decision(
        &self,
        proof: Option<&ActorProof>,
        id: &str,
        answer: &str,
    ) -> Result<Request> {
        validate_decision_answer(answer)?;
        // Return the conflict outside the transaction so a late answer commits
        // the timeout even when there is no dispatcher running.
        self.write(|tx| {
            let actor = proof
                .map(|p| acting_agent(tx, tx.now, tx.node_id, p))
                .transpose()?;
            let (target, worker): (Option<String>, String) = tx
                .query_row(
                    "SELECT owner_id, created_by FROM requests WHERE request_id = ?1
                 AND node_id = ?2 AND decision_to IS NOT NULL",
                    params![id, tx.node_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or_else(|| Error::NotFound("unknown decision".into()))?;
            if actor
                .as_ref()
                .is_some_and(|a| Some(&a.id) != target.as_ref())
            {
                return Err(Error::Forbidden(
                    "only the addressee or owner can answer".into(),
                ));
            }
            expire_tx(tx)?;
            let request = get_request(tx, id)?;
            if request.status != RequestStatus::Open {
                return Ok(None);
            }
            let by = actor.as_ref().map_or("owner", |a| a.address.as_str());
            let input = SendMessage {
                subject: if actor.is_some() {
                    format!("Decision {id} answered")
                } else {
                    format!("Decision {id} answered by owner")
                },
                body: answer.into(),
                reply_to: Some(request.message_id),
                ..Default::default()
            };
            let reply = match &actor {
                Some(bot) => send_by_id_tx(tx, &bot.id, &worker, &input, true)?,
                None => owner_mail_tx(tx, &worker, &input)?,
            };
            tx.emit(
                by,
                "decision.answered",
                json!({
                    "request_id": id, "agent": request.created_by, "status": "answered",
                    "message_id": reply.message_id
                }),
            )?;
            tx.execute(
                "UPDATE requests SET status = 'done', note = ?2, updated_at = ?3, closed_at = ?3
                        WHERE request_id = ?1",
                params![id, answer, tx.now],
            )?;
            get_request(tx, id).map(Some)
        })?
        .ok_or_else(|| Error::Conflict("decision already answered or timed out".into()))
    }

    /// Run the same deadline check as the normal request sweep.
    pub fn expire_decisions(&self) -> Result<usize> {
        // An idle alert pass should not acquire a write lock or sync leases.
        let due = self.read(|conn| {
            Ok(conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM requests WHERE node_id = ?1 AND status = 'open'
             AND due_at <= ?2 AND decision_to IS NOT NULL)",
                params![self.node_id(), self.now()],
                |r| r.get::<_, bool>(0),
            )?)
        })?;
        if !due {
            return Ok(0);
        }
        self.write(expire_tx)
    }
}

pub(super) fn expire_tx(tx: &Tx<'_>) -> Result<usize> {
    let mut stmt = tx.prepare(
        "SELECT r.request_id, r.decision_to, a.address, r.created_by, r.message_id,
                r.title, r.decision_default, r.owner_id
         FROM requests r
         JOIN agents a ON a.agent_id = r.created_by
         WHERE r.node_id = ?1 AND r.status = 'open' AND r.due_at <= ?2
           AND r.decision_to IS NOT NULL",
    )?;
    let due = stmt
        .query_map(params![tx.node_id, tx.now], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, Option<String>>(6)?,
                r.get::<_, Option<String>>(7)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for (id, target, worker, worker_id, message_id, title, default, owner_id) in &due {
        let body = match default {
            Some(default) => format!(
                "Decision timed out. No answer was recorded, so the request was cancelled without approval. Recorded default: {default}"
            ),
            None => "Decision timed out. No answer was recorded, so the request was cancelled without approval.".into(),
        };
        let prefix = format!("Decision {id} timed out: ");
        let input = SendMessage {
            subject: format!(
                "{prefix}{}",
                crate::mail::single_line(
                    title,
                    crate::mail::MAX_SUBJECT_CHARS.saturating_sub(prefix.chars().count())
                )
            ),
            body,
            reply_to: Some(message_id.clone()),
            ..Default::default()
        };
        match owner_id {
            Some(bot_id) => {
                send_by_id_tx(tx, bot_id, worker_id, &input, false)?;
            }
            None => {
                system_mail_tx(tx, worker_id, &input)?;
            }
        }
        tx.emit(
            "system",
            "decision.timed_out",
            json!({
                "request_id": id, "agent": target, "worker": worker, "status": "timed_out"
            }),
        )?;
        tx.execute(
            "UPDATE requests SET status = 'cancelled', note = decision_default,
                    updated_at = ?2, closed_at = ?2 WHERE request_id = ?1",
            params![id, tx.now],
        )?;
    }
    Ok(due.len())
}
