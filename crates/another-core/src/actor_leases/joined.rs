//! Local, proof-bound join and presence for a dedicated connection.

use super::{
    check_actor, fingerprint, replay, save, ActorProof, ActorView, PresenceClaim, RegisteredActor,
};
use crate::{Error, Result, Store};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::json;

pub(crate) const JOIN_NATIVE_KEY: &str = "another.local-join/1";
const LINE_LIMIT: usize = 200;
pub const DEFAULT_JOIN_STALE_SECONDS: i64 = 900;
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
    pub away: bool,
    pub presence: String,
    pub hung: bool,
    pub stale_since: Option<i64>,
    pub hung_since: Option<i64>,
}

pub(super) fn is_joined(actor: &ActorView) -> bool {
    actor.parent_actor_id.is_none() && actor.native_key == JOIN_NATIVE_KEY
}

pub(crate) fn reserved_presence(conn: &Connection, actor_id: &str) -> Result<bool> {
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
    AwayAfter(i64),
    Status(&'a str),
    Work(Option<&'a str>),
    Progress,
}

impl Store {
    /// Mint a fresh local root for one dedicated connection. Keep its proof private.
    pub fn join_actor(&self, label: &str) -> Result<RegisteredActor> {
        self.join_actor_with_presence(label, None)
    }

    pub fn join_actor_with_presence(
        &self,
        label: &str,
        presence: Option<&PresenceClaim>,
    ) -> Result<RegisteredActor> {
        crate::identity::validate_name(label)?;
        let participant = self.enroll_participant()?;
        let actor = self.register_actor(&participant, JOIN_NATIVE_KEY, label, None)?;
        if let Some(claim) = presence {
            self.note_actor_presence(&actor.proof, claim, "joined")?;
        }
        Ok(actor)
    }

    /// Refresh the authenticated activity clock.
    pub fn actor_heartbeat(&self, proof: &ActorProof) -> Result<()> {
        self.actor_heartbeat_with_presence(proof, None)
    }

    pub fn actor_heartbeat_with_presence(
        &self,
        proof: &ActorProof,
        presence: Option<&PresenceClaim>,
    ) -> Result<()> {
        self.touch_joined_actor_with_presence(proof, true, presence)
    }

    /// Count a proof-bearing call without extending any right or logging an event.
    pub(crate) fn touch_joined_actor(&self, proof: &ActorProof, required: bool) -> Result<()> {
        self.touch_joined_actor_with_presence(proof, required, None)
    }

    pub(crate) fn touch_joined_actor_with_presence(
        &self,
        proof: &ActorProof,
        required: bool,
        presence: Option<&PresenceClaim>,
    ) -> Result<()> {
        if !required && !self.is_joined_actor(&proof.actor_id)? {
            return Ok(());
        }
        self.write(|tx| {
            let actor = if required {
                check_joined(tx, proof, tx.now)?
            } else {
                check_actor(tx, proof, tx.now, false)?
            };
            // A late completion can still report its outcome after session end.
            if actor.closed_at.is_some() {
                return Ok(());
            }
            touch(tx, &actor)?;
            if let Some(claim) = presence {
                super::report_presence_tx(tx, &actor, claim, "heartbeat")?;
                crate::agent_orphans::clear_if_returned_tx(tx, &actor.actor_id)?;
            }
            Ok(())
        })
    }

    pub fn is_joined_actor(&self, id: &str) -> Result<bool> {
        self.read(|conn| reserved_presence(conn, id))
    }

    pub fn set_actor_away_after(&self, proof: &ActorProof, seconds: i64) -> Result<()> {
        self.apply_joined_mutation(proof, None, JoinedMutation::AwayAfter(seconds), None)
    }

    /// Post a single line of status for this epoch. An empty line clears it.
    pub fn set_actor_status(&self, proof: &ActorProof, status: &str) -> Result<()> {
        self.apply_joined_mutation(proof, None, JoinedMutation::Status(status), None)
    }

    /// Declare work, or clear it. Repeating a declaration does not record progress.
    pub fn set_actor_work(&self, proof: &ActorProof, work: Option<&str>) -> Result<()> {
        self.apply_joined_mutation(proof, None, JoinedMutation::Work(work), None)
    }

    /// Record progress on declared work and refresh authenticated activity.
    pub fn actor_progress(&self, proof: &ActorProof) -> Result<()> {
        self.apply_joined_mutation(proof, None, JoinedMutation::Progress, None)
    }

    /// A protocol mutation and its receipt commit together. A retry records
    /// liveness without replaying progress or overwriting a newer status.
    pub(crate) fn apply_joined_mutation(
        &self,
        proof: &ActorProof,
        request_id: Option<&str>,
        mutation: JoinedMutation<'_>,
        presence: Option<&PresenceClaim>,
    ) -> Result<()> {
        let receipt = request_id
            .map(|id| fingerprint("joined_actor", &mutation).map(|hash| (id, hash)))
            .transpose()?;
        self.write(|tx| {
            let actor = check_joined(tx, proof, tx.now)?;
            touch(tx, &actor)?;
            if let Some(claim) = presence {
                super::report_presence_tx(tx, &actor, claim, "joined_mutation")?;
                crate::agent_orphans::clear_if_returned_tx(tx, &actor.actor_id)?;
            }
            if let Some((id, hash)) = &receipt {
                if replay::<()>(tx, &actor, id, hash)?.is_some() {
                    return Ok(());
                }
            }
            match mutation {
                JoinedMutation::Heartbeat => {}
                JoinedMutation::AwayAfter(seconds) => {
                    if !(1..=i64::MAX / 1000).contains(&seconds) {
                        return Err(Error::Invalid("away threshold must be positive seconds".into()));
                    }
                    tx.emit(&actor.name, "actor.away_after", json!({
                        "actor_id": actor.actor_id,
                        "seconds": seconds
                    }))?;
                }
                JoinedMutation::Status(status) => {
                    let status = line(status)?;
                    let status = (!status.is_empty()).then_some(status);
                    tx.emit(
                        &actor.name,
                        "actor.status",
                        json!({"actor_id": actor.actor_id, "epoch": actor.session_epoch, "status": status}),
                    )?;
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
                }
            }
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

fn touch(tx: &crate::store::Tx<'_>, actor: &ActorView) -> Result<()> {
    tx.execute(
        "UPDATE contract_actors SET last_actor_activity_at = max(last_actor_activity_at, ?2)
         WHERE actor_id = ?1",
        params![actor.actor_id, tx.now],
    )?;
    Ok(())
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
                     CASE WHEN progress.seq > work.seq THEN progress.ts ELSE work.ts END END,
                (SELECT json_extract(e.payload, '$.seconds') FROM events e
                 WHERE e.node_id = ?2 AND e.kind = 'actor.away_after'
                   AND json_extract(e.payload, '$.actor_id') = l.actor_id
                 ORDER BY e.seq DESC LIMIT 1)
         FROM live l
         LEFT JOIN latest status ON status.actor_id = l.actor_id AND status.kind = 'actor.status' AND status.rank = 1
         LEFT JOIN latest work ON work.actor_id = l.actor_id AND work.kind = 'actor.work' AND work.rank = 1
         LEFT JOIN latest progress ON progress.actor_id = l.actor_id AND progress.kind = 'actor.progress' AND progress.rank = 1
         ORDER BY l.name",
    )?;
    let rows = stmt.query_map(params![JOIN_NATIVE_KEY, node], |row| {
        let activity: i64 = row.get(3)?;
        let progress: Option<i64> = row.get(6)?;
        let override_seconds: Option<i64> = row.get(7)?;
        let away_ms = override_seconds.map_or(stale_ms, |seconds| seconds.saturating_mul(1000));
        let stale_since = Some(activity.saturating_add(away_ms)).filter(|&at| at <= now);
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
            away: stale_since.is_some(),
            presence: (if stale_since.is_some() {
                "away"
            } else if hung_since.is_some() {
                "hung"
            } else {
                "live"
            })
            .to_owned(),
            hung: hung_since.is_some(),
            stale_since,
            hung_since,
        })
    })?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}
