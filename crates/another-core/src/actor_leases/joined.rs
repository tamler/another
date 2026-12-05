//! Local, proof-bound join and presence for a dedicated connection.

use super::{
    check_actor, fingerprint, record_actor_activity, replay, save, ActorProof, ActorView,
    RegisteredActor,
};
use crate::{Error, Result, Store};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;

const JOIN_NATIVE_KEY: &str = "another.local-join/1";
const LINE_LIMIT: usize = 200;
pub const DEFAULT_JOIN_STALE_SECONDS: i64 = 120;
pub const DEFAULT_JOIN_HUNG_SECONDS: i64 = 900;

/// Local operator thresholds for joined-actor views.
pub fn joined_actor_thresholds() -> Result<(i64, i64)> {
    fn seconds(key: &str, default: i64) -> Result<i64> {
        let Some(value) = std::env::var_os(key) else {
            return Ok(default);
        };
        value
            .to_str()
            .and_then(|s| s.parse::<i64>().ok())
            .filter(|&n| n > 0 && n <= i64::MAX / 1000)
            .ok_or_else(|| Error::Invalid(format!("{key} must be a positive number of seconds")))
    }
    Ok((
        seconds("ANOTHER_JOIN_STALE_SECONDS", DEFAULT_JOIN_STALE_SECONDS)?,
        seconds("ANOTHER_JOIN_HUNG_SECONDS", DEFAULT_JOIN_HUNG_SECONDS)?,
    ))
}

#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema, PartialEq, Eq)]
pub struct JoinedActorView {
    pub actor_id: String,
    pub name: String,
    pub session_epoch: i64,
    pub last_actor_activity_at: i64,
    pub status: Option<String>,
    pub work: Option<String>,
    pub last_progress_at: Option<i64>,
    pub stale: bool,
    pub hung: bool,
    pub stale_since: Option<i64>,
    pub hung_since: Option<i64>,
}

pub(super) fn is_joined(actor: &ActorView) -> bool {
    actor.parent_actor_id.is_none() && actor.native_key == JOIN_NATIVE_KEY
}

pub(super) fn reserved_presence(conn: &Connection, actor_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM contract_actors
         WHERE actor_id = ?1 AND native_key = ?2 AND parent_actor_id IS NULL)",
        params![actor_id, JOIN_NATIVE_KEY],
        |row| row.get(0),
    )?)
}

fn check_joined(conn: &Connection, proof: &ActorProof, now: i64) -> Result<ActorView> {
    let actor = check_actor(conn, proof, now, true)?;
    if !is_joined(&actor) {
        return Err(Error::Forbidden(
            "a dedicated joined actor is required".into(),
        ));
    }
    Ok(actor)
}

fn line(text: &str) -> Result<String> {
    if text.chars().take(LINE_LIMIT + 1).count() > LINE_LIMIT {
        return Err(Error::Invalid(format!(
            "joined actor text must be at most {LINE_LIMIT} characters"
        )));
    }
    Ok(crate::mail::display_line(text, LINE_LIMIT).trim().into())
}

fn declared_work(conn: &Connection, node: &str, actor: &ActorView) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT json_extract(payload, '$.work') FROM events
             WHERE node_id = ?1 AND kind = 'actor.work'
               AND json_extract(payload, '$.actor_id') = ?2
               AND json_extract(payload, '$.epoch') = ?3 ORDER BY seq DESC LIMIT 1",
            params![node, actor.actor_id, actor.session_epoch],
            |row| row.get(0),
        )
        .optional()?
        .flatten())
}

#[derive(Serialize)]
pub(crate) enum JoinedMutation<'a> {
    Heartbeat,
    Status(&'a str),
    Work(Option<&'a str>),
    Progress,
}

impl Store {
    /// Mint a fresh local root for one dedicated connection. Keep its proof private.
    pub fn join_actor(&self, label: &str) -> Result<RegisteredActor> {
        crate::identity::validate_name(label)?;
        let participant = self.enroll_participant()?;
        self.register_actor(&participant, JOIN_NATIVE_KEY, label, None)
    }

    /// Refresh the existing authenticated activity clock and its presence right.
    pub fn actor_heartbeat(&self, proof: &ActorProof) -> Result<()> {
        self.apply_joined_mutation(proof, None, JoinedMutation::Heartbeat)
    }

    /// Post a single line of status for this epoch. An empty line clears it.
    pub fn set_actor_status(&self, proof: &ActorProof, status: &str) -> Result<()> {
        self.apply_joined_mutation(proof, None, JoinedMutation::Status(status))
    }

    /// Declare work, or clear it. Repeating a declaration does not record progress.
    pub fn set_actor_work(&self, proof: &ActorProof, work: Option<&str>) -> Result<()> {
        self.apply_joined_mutation(proof, None, JoinedMutation::Work(work))
    }

    /// Record progress on declared work and refresh authenticated activity.
    pub fn actor_progress(&self, proof: &ActorProof) -> Result<()> {
        self.apply_joined_mutation(proof, None, JoinedMutation::Progress)
    }

    /// A protocol mutation and its receipt commit together. A retry must not
    /// refresh either clock or overwrite a newer status.
    pub(crate) fn apply_joined_mutation(
        &self,
        proof: &ActorProof,
        request_id: Option<&str>,
        mutation: JoinedMutation<'_>,
    ) -> Result<()> {
        let receipt = request_id
            .map(|id| fingerprint("joined_actor", &mutation).map(|hash| (id, hash)))
            .transpose()?;
        self.write(|tx| {
            let actor = check_joined(tx, proof, tx.now)?;
            if let Some((id, hash)) = &receipt {
                if replay::<()>(tx, &actor, id, hash)?.is_some() {
                    return Ok(());
                }
            }
            let source = match mutation {
                JoinedMutation::Heartbeat => "heartbeat",
                JoinedMutation::Status(status) => {
                    let status = line(status)?;
                    let status = (!status.is_empty()).then_some(status);
                    tx.emit(
                        &actor.name,
                        "actor.status",
                        json!({"actor_id": actor.actor_id, "epoch": actor.session_epoch, "status": status}),
                    )?;
                    "attributed_activity"
                }
                JoinedMutation::Work(work) => {
                    let work = work.map(line).transpose()?;
                    if work.as_deref() == Some("") {
                        return Err(Error::Invalid("declared work cannot be blank".into()));
                    }
                    if declared_work(tx, tx.node_id, &actor)? != work {
                        tx.emit(
                            &actor.name,
                            "actor.work",
                            json!({"actor_id": actor.actor_id, "epoch": actor.session_epoch, "work": work}),
                        )?;
                    }
                    "attributed_activity"
                }
                JoinedMutation::Progress => {
                    if declared_work(tx, tx.node_id, &actor)?.is_none() {
                        return Err(Error::Invalid(
                            "declare work before recording progress".into(),
                        ));
                    }
                    tx.emit(
                        &actor.name,
                        "actor.progress",
                        json!({"actor_id": actor.actor_id, "epoch": actor.session_epoch}),
                    )?;
                    "attributed_activity"
                }
            };
            record_actor_activity(tx, &actor, source, None)?;
            if let Some((id, hash)) = receipt {
                save(tx, &actor, id, &hash, &())?;
            }
            Ok(())
        })
    }

    /// Read open joined actors under the local operator's thresholds.
    pub fn joined_actors(&self) -> Result<Vec<JoinedActorView>> {
        let (stale_seconds, hung_seconds) = joined_actor_thresholds()?;
        self.joined_actors_with_thresholds(stale_seconds, hung_seconds)
    }

    /// Read open joined actors at explicit thresholds.
    pub fn joined_actors_with_thresholds(
        &self,
        stale_seconds: i64,
        hung_seconds: i64,
    ) -> Result<Vec<JoinedActorView>> {
        let now = self.now();
        self.read(|conn| {
            super::joined_actors_in(conn, self.node_id(), now, stale_seconds, hung_seconds)
        })
    }
}

/// Read joined actor state inside a caller's existing database snapshot.
pub(crate) fn joined_actors_in(
    conn: &Connection,
    node: &str,
    now: i64,
    stale_seconds: i64,
    hung_seconds: i64,
) -> Result<Vec<JoinedActorView>> {
    let threshold_ms = |seconds: i64| {
        seconds
            .checked_mul(1000)
            .filter(|&ms| ms > 0)
            .ok_or_else(|| Error::Invalid("joined actor threshold must be positive".into()))
    };
    let stale_ms = threshold_ms(stale_seconds)?;
    let hung_ms = threshold_ms(hung_seconds)?;
    // Use the event-kind index for status and progress history. Restrict to open
    // actors and current epochs before ranking, so a resume cannot inherit work.
    let mut stmt = conn.prepare(
        "WITH live AS MATERIALIZED (
             SELECT a.actor_id, a.name, s.epoch, a.last_actor_activity_at AS activity
             FROM contract_actors a JOIN session_scopes s ON s.scope_id = a.session_scope_id
             WHERE a.native_key = ?1 AND a.parent_actor_id IS NULL
               AND a.retired_at IS NULL AND s.closed_at IS NULL
         ), latest AS MATERIALIZED (
             SELECT l.actor_id, e.kind, e.seq, e.ts, e.payload,
                    ROW_NUMBER() OVER (PARTITION BY l.actor_id, e.kind ORDER BY e.seq DESC) AS rank
             FROM events e JOIN live l ON json_extract(e.payload, '$.actor_id') = l.actor_id
             WHERE e.node_id = ?2 AND e.kind IN ('actor.status', 'actor.work', 'actor.progress')
               AND json_extract(e.payload, '$.epoch') = l.epoch
         )
         SELECT l.actor_id, l.name, l.epoch, l.activity,
                json_extract(status.payload, '$.status'), json_extract(work.payload, '$.work'),
                CASE WHEN json_extract(work.payload, '$.work') IS NOT NULL THEN
                     CASE WHEN progress.seq > work.seq THEN progress.ts ELSE work.ts END END
         FROM live l
         LEFT JOIN latest status ON status.actor_id = l.actor_id AND status.kind = 'actor.status' AND status.rank = 1
         LEFT JOIN latest work ON work.actor_id = l.actor_id AND work.kind = 'actor.work' AND work.rank = 1
         LEFT JOIN latest progress ON progress.actor_id = l.actor_id AND progress.kind = 'actor.progress' AND progress.rank = 1
         ORDER BY l.name",
    )?;
    let rows = stmt.query_map(params![JOIN_NATIVE_KEY, node], |row| {
        let activity: i64 = row.get(3)?;
        let progress: Option<i64> = row.get(6)?;
        let stale_since = Some(activity.saturating_add(stale_ms)).filter(|&at| at <= now);
        let hung_since = progress
            .map(|at| at.saturating_add(hung_ms))
            .filter(|&at| stale_since.is_none() && at <= now);
        Ok(JoinedActorView {
            actor_id: row.get(0)?,
            name: row.get(1)?,
            session_epoch: row.get(2)?,
            last_actor_activity_at: activity,
            status: row.get(4)?,
            work: row.get(5)?,
            last_progress_at: progress,
            stale: stale_since.is_some(),
            hung: hung_since.is_some(),
            stale_since,
            hung_since,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
