//! Home-local policy for native, actor-authenticated ready-work discovery.

use rusqlite::{params, OptionalExtension};
use serde::Serialize;

use crate::{
    actor_leases::{actor_for_read, ActorProof},
    crypto::request_nonce,
    queue::{check_scope, ready_work_in, ReadyWorkSummary},
    Error, Result, Store,
};

const POLICY_SLOT: i64 = 1;
const CODEX_POLICY_SLOT: i64 = 2;
const NATIVE_READY_PAGE_LIMIT: u32 = 6;

/// The operator's home-wide scope grant for native ready-work reads.
#[derive(Clone, Debug, Serialize)]
pub struct NativeReadyGrant {
    pub scope: String,
    pub generation: String,
}

pub(crate) fn read_grant(conn: &rusqlite::Connection) -> Result<Option<NativeReadyGrant>> {
    Ok(conn
        .query_row(
            "SELECT scope, generation FROM native_ready_policy WHERE slot = ?1",
            [POLICY_SLOT],
            |row| {
                Ok(NativeReadyGrant {
                    scope: row.get(0)?,
                    generation: row.get(1)?,
                })
            },
        )
        .optional()?)
}

pub(crate) fn read_codex_grant(conn: &rusqlite::Connection) -> Result<Option<NativeReadyGrant>> {
    Ok(conn
        .query_row(
            "SELECT p.scope, p.generation
             FROM native_ready_policy AS p
             JOIN native_ready_policy AS c
               ON c.slot = ?2
              AND c.scope = p.scope
              AND c.generation = p.generation
             WHERE p.slot = ?1",
            params![POLICY_SLOT, CODEX_POLICY_SLOT],
            |row| {
                Ok(NativeReadyGrant {
                    scope: row.get(0)?,
                    generation: row.get(1)?,
                })
            },
        )
        .optional()?)
}

fn ensure_native_ready_scope(tx: &crate::store::Tx<'_>, scope: &str) -> Result<NativeReadyGrant> {
    if let Some(grant) = read_grant(tx)? {
        if grant.scope == scope {
            return Ok(grant);
        }
        return Err(Error::Conflict(
            "native ready-work is already enabled for another scope".into(),
        ));
    }
    let grant = NativeReadyGrant {
        scope: scope.to_owned(),
        generation: request_nonce()?,
    };
    tx.execute(
        "INSERT INTO native_ready_policy(slot, scope, generation) VALUES (?1, ?2, ?3)",
        params![POLICY_SLOT, grant.scope, grant.generation],
    )?;
    Ok(grant)
}

impl Store {
    /// Enable native ready-work reads for one validated scope. Repeating the same scope
    /// retains its generation; requesting a different scope requires disabling first.
    pub fn enable_native_ready(&self, scope: &str) -> Result<NativeReadyGrant> {
        check_scope(scope)?;
        self.write(|tx| ensure_native_ready_scope(tx, scope))
    }

    /// Explicitly opt Codex into the currently active native ready-work grant. The grant
    /// must still match the operator-approved scope and generation; this never creates or
    /// restores the primary grant.
    pub fn allow_codex_native_ready(&self, expected: &NativeReadyGrant) -> Result<()> {
        self.write(|tx| {
            let Some(grant) = read_grant(tx)? else {
                return Err(Error::Conflict(
                    "native ready-work grant changed before Codex opt-in".into(),
                ));
            };
            if grant.scope != expected.scope || grant.generation != expected.generation {
                return Err(Error::Conflict(
                    "native ready-work grant changed before Codex opt-in".into(),
                ));
            }
            tx.execute(
                "INSERT INTO native_ready_policy(slot, scope, generation) VALUES (?1, ?2, ?3)
                 ON CONFLICT(slot) DO UPDATE SET scope=excluded.scope, generation=excluded.generation",
                params![CODEX_POLICY_SLOT, expected.scope, expected.generation],
            )?;
            Ok(())
        })
    }

    /// Revoke native ready-work reads and return the exact grant removed by this
    /// transaction, if one was active.
    pub fn disable_native_ready(&self) -> Result<Option<NativeReadyGrant>> {
        self.write(|tx| {
            let grant = read_grant(tx)?;
            tx.execute(
                "DELETE FROM native_ready_policy WHERE slot IN (?1, ?2)",
                params![POLICY_SLOT, CODEX_POLICY_SLOT],
            )?;
            Ok(grant)
        })
    }

    /// Return the current local native ready-work grant, if enabled.
    pub fn native_ready_grant(&self) -> Result<Option<NativeReadyGrant>> {
        self.read(read_grant)
    }

    /// Return the Codex opt-in only while it exactly matches the active primary scope grant.
    pub fn codex_native_ready_grant(&self) -> Result<Option<NativeReadyGrant>> {
        self.read(read_codex_grant)
    }

    /// Read at most six scope-filtered ready work summaries for a live actor. The grant,
    /// proof, and rows are read inside one deferred SQLite snapshot. A missing or stale
    /// generation is fail-closed; a proof for an ended or stale actor returns Forbidden.
    pub fn native_ready_page(
        &self,
        proof: &ActorProof,
        generation: &str,
    ) -> Result<Option<(String, Vec<ReadyWorkSummary>)>> {
        self.read(|conn| {
            // SQLite starts this unchecked transaction as DEFERRED. The first SELECT pins
            // its WAL snapshot, which all subsequent policy, actor and queue reads share.
            let tx = conn.unchecked_transaction()?;
            let Some(grant) = read_grant(&tx)? else {
                tx.commit()?;
                return Ok(None);
            };
            let now = self.now();
            if grant.generation != generation {
                tx.commit()?;
                return Ok(None);
            }
            actor_for_read(&tx, proof, now)?;
            let rows = ready_work_in(
                &tx,
                self.node_id(),
                now,
                Some(&grant.scope),
                NATIVE_READY_PAGE_LIMIT,
            )?;
            tx.commit()?;
            Ok(Some((grant.scope, rows)))
        })
    }
}

#[cfg(test)]
mod tests {
    use crate::{AdmitItem, Clock, ProposeItem, QueueCaller, QueueKind, QueuePriority, Store};

    fn ready(store: &Store, title: &str, scope: &str) {
        let proposal = store
            .queue_propose(
                &QueueCaller::Owner,
                ProposeItem {
                    title: title.into(),
                    body: "private body".into(),
                    scope: Some(scope.into()),
                    done_when: Some("the read is tested".into()),
                    kind: QueueKind::Work,
                },
            )
            .unwrap();
        store
            .queue_admit(
                &QueueCaller::Owner,
                &proposal.label,
                AdmitItem {
                    priority: Some(QueuePriority::Normal),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    #[test]
    fn grant_is_idempotent_revocable_and_scope_bound_across_handles() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let first = Store::open(&home).unwrap();
        let second = Store::open(&home).unwrap();
        let participant = first.enroll_participant().unwrap();
        let actor = first
            .register_actor(&participant, "codex-native", "codex", None)
            .unwrap();
        ready(&first, "same-scope task", "M6");
        ready(&first, "unrelated-scope task", "M5");

        let grant = first.enable_native_ready("M6").unwrap();
        assert_eq!(
            second.enable_native_ready("M6").unwrap().generation,
            grant.generation
        );
        assert!(second.enable_native_ready("M5").is_err());
        let before_events = first.events(500).unwrap().len();
        let (scope, rows) = second
            .native_ready_page(&actor.proof, &grant.generation)
            .unwrap()
            .unwrap();
        assert_eq!(scope, "M6");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "same-scope task");
        assert_eq!(rows[0].scope.as_deref(), Some("M6"));
        assert_eq!(first.events(500).unwrap().len(), before_events);
        assert!(first
            .native_ready_page(&actor.proof, "stale-generation")
            .unwrap()
            .is_none());

        let removed = second.disable_native_ready().unwrap().unwrap();
        assert_eq!(removed.scope, "M6");
        assert_eq!(removed.generation, grant.generation);
        assert!(first.native_ready_grant().unwrap().is_none());
        assert!(first
            .native_ready_page(&actor.proof, &grant.generation)
            .unwrap()
            .is_none());

        let renewed = first.enable_native_ready("M6").unwrap();
        assert_ne!(renewed.generation, grant.generation);
        assert!(first
            .native_ready_page(&actor.proof, &grant.generation)
            .unwrap()
            .is_none());
        assert!(first
            .native_ready_page(&actor.proof, &renewed.generation)
            .unwrap()
            .is_some());
        assert_eq!(first.events(500).unwrap().len(), before_events);
    }

    #[test]
    fn ended_actor_cannot_read_native_ready_work() {
        let (clock, _) = Clock::manual(1_800_000_000_000);
        let store = Store::open_in_memory(clock).unwrap();
        let participant = store.enroll_participant().unwrap();
        let actor = store
            .register_actor(&participant, "claude-native", "claude", None)
            .unwrap();
        ready(&store, "scoped task", "M6");
        let grant = store.enable_native_ready("M6").unwrap();
        assert!(store
            .native_ready_page(&actor.proof, &grant.generation)
            .unwrap()
            .is_some());
        store
            .end_actor_session(&actor.proof, "native-ready-test-session-end")
            .unwrap();
        assert!(store
            .native_ready_page(&actor.proof, &grant.generation)
            .is_err());
    }
}
