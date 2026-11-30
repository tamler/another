use super::*;

use crate::mail::{inbox_page, ActorInbox, InboxQuery};

const POLICY_SLOT: i64 = 1;
const NATIVE_CALL_RECEIPT: &str = "codex-inbox-call/";
const ADMISSION_RECEIPT: &str = "codex-inbox-admission/";

fn policy_generation(conn: &Connection) -> Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT generation FROM native_codex_inbox_policy WHERE slot=?1",
            [POLICY_SLOT],
            |row| row.get(0),
        )
        .optional()?)
}

fn require_generation(conn: &Connection, generation: &str) -> Result<()> {
    if policy_generation(conn)?.as_deref() == Some(generation) {
        Ok(())
    } else {
        Err(Error::Forbidden(
            "Codex native inbox is disabled or its generation is stale".into(),
        ))
    }
}

fn call_receipt_id(prefix: &str, value: &str) -> String {
    format!("{prefix}{}", sha256_hex(value.as_bytes()))
}

impl Store {
    /// Enable native Codex inbox delivery for this home. Repeated enables retain the
    /// current generation so running hooks can complete their in-flight reads.
    pub fn enable_codex_inbox(&self) -> Result<String> {
        self.write(|tx| {
            if let Some(generation) = policy_generation(tx)? {
                return Ok(generation);
            }
            let generation = request_nonce()?;
            tx.execute(
                "INSERT INTO native_codex_inbox_policy(slot,generation) VALUES (?1,?2)",
                params![POLICY_SLOT, generation],
            )?;
            Ok(generation)
        })
    }

    /// Disable home-wide native Codex inbox delivery and discard actor latest-call
    /// pointers. Pending callbacks cannot consume after the policy is removed.
    pub fn disable_codex_inbox(&self) -> Result<bool> {
        self.write(|tx| {
            let removed = tx.execute(
                "DELETE FROM native_codex_inbox_policy WHERE slot=?1",
                [POLICY_SLOT],
            )? > 0;
            if removed {
                tx.execute("DELETE FROM native_codex_inbox_latest", [])?;
            }
            Ok(removed)
        })
    }

    /// Return the active home-wide generation, if native Codex inbox delivery is on.
    pub fn codex_inbox_generation(&self) -> Result<Option<String>> {
        self.read(policy_generation)
    }

    /// Admit exactly one file edit as a potential native inbox read.
    ///
    /// The raw native call and the edit admission are separately bound through durable
    /// actor contract receipts. A duplicate Pre replays its receipt without changing the
    /// latest-call pointer; changed input under either identifier conflicts.
    pub fn begin_codex_inbox_edit(
        &self,
        proof: &ActorProof,
        generation: &str,
        native_call: &str,
        admission: &str,
        path: &str,
    ) -> Result<EditReceipt> {
        valid_call_id(native_call)?;
        valid_call_id(admission)?;
        self.write(|tx| {
            let actor = check_actor(tx, proof, tx.now, true)?;
            require_generation(tx, generation)?;

            let call_request = call_receipt_id(NATIVE_CALL_RECEIPT, native_call);
            let call_hash = fingerprint("codex.inbox.pre", &(generation, admission, path))?;
            if let Some(saved) = replay(tx, &actor, &call_request, &call_hash)? {
                return Ok(saved);
            }

            let admission_request = call_receipt_id(ADMISSION_RECEIPT, admission);
            let admission_hash =
                fingerprint("codex.inbox.admission", &(generation, native_call, path))?;
            if replay::<EditReceipt>(tx, &actor, &admission_request, &admission_hash)?.is_some() {
                return Err(Error::Conflict(
                    "Codex inbox admission reused by another native call".into(),
                ));
            }

            let receipt = begin_actor_edit_tx(tx, &actor, admission, &[path.to_owned()], None)?;
            save(tx, &actor, &call_request, &call_hash, &receipt)?;
            save(tx, &actor, &admission_request, &admission_hash, &receipt)?;
            tx.execute(
                "INSERT INTO native_codex_inbox_latest
                    (actor_id,session_epoch,generation,native_call,admission_id,consumed)
                 VALUES (?1,?2,?3,?4,?5,0)
                 ON CONFLICT(actor_id,session_epoch) DO UPDATE SET
                    generation=excluded.generation,
                    native_call=excluded.native_call,
                    admission_id=excluded.admission_id,
                    consumed=0",
                params![
                    actor.actor_id,
                    actor.session_epoch,
                    generation,
                    native_call,
                    admission
                ],
            )?;
            Ok(receipt)
        })
    }

    /// Consume the latest successful, exact-path native read once and return a bounded
    /// unread snapshot. Reading never acknowledges or marks messages as read.
    pub fn consume_codex_inbox(
        &self,
        proof: &ActorProof,
        generation: &str,
        native_call: &str,
        admission: &str,
        path: &str,
    ) -> Result<Option<ActorInbox>> {
        valid_call_id(native_call)?;
        valid_call_id(admission)?;
        self.write(|tx| {
            let actor = check_actor(tx, proof, tx.now, true)?;
            if policy_generation(tx)?.as_deref() != Some(generation) {
                return Ok(None);
            }

            let latest: Option<(String, String, String, bool)> = tx
                .query_row(
                    "SELECT generation,native_call,admission_id,consumed
                     FROM native_codex_inbox_latest WHERE actor_id=?1 AND session_epoch=?2",
                    params![actor.actor_id, actor.session_epoch],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                )
                .optional()?;
            let Some((latest_generation, latest_call, latest_admission, consumed)) = latest else {
                return Ok(None);
            };
            if latest_generation != generation
                || latest_call != native_call
                || latest_admission != admission
                || consumed
            {
                return Ok(None);
            }

            let result: Option<Option<String>> = tx
                .query_row(
                    "SELECT result FROM actor_operations
                     WHERE actor_id=?1 AND session_epoch=?2 AND call_id=?3",
                    params![actor.actor_id, actor.session_epoch, admission],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(Some(result)) = result else {
                return Ok(None);
            };
            let receipt: EditReceipt = serde_json::from_str(&result)?;
            let [target] = receipt.targets.as_slice() else {
                return Ok(None);
            };
            if receipt.outcome != Some(EditOutcome::Success) {
                return Ok(None);
            }
            let lease = match owned_live(tx, &actor, target) {
                Ok(lease) => lease,
                Err(Error::Forbidden(_) | Error::Conflict(_) | Error::NotFound(_)) => {
                    return Ok(None);
                }
                Err(error) => return Err(error),
            };
            if !lease.matches_file(path)? {
                return Ok(None);
            }

            let consumed_count = tx.execute(
                "UPDATE native_codex_inbox_latest SET consumed=1
                 WHERE actor_id=?1 AND session_epoch=?2 AND generation=?3
                   AND native_call=?4 AND admission_id=?5 AND consumed=0",
                params![
                    actor.actor_id,
                    actor.session_epoch,
                    generation,
                    native_call,
                    admission
                ],
            )?;
            if consumed_count != 1 {
                return Ok(None);
            }

            Ok(Some(inbox_page(
                tx,
                &actor.actor_id,
                &actor.name,
                InboxQuery {
                    unread_only: true,
                    limit: 5,
                    ..Default::default()
                },
            )?))
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use crate::{Clock, Program, RegisterAgent, SendMessage};

    use super::*;

    struct Fixture {
        store: Store,
        child: RegisteredActor,
        generation: String,
        path: String,
        _files: tempfile::TempDir,
    }

    impl Fixture {
        fn new() -> Self {
            let store = Store::open_in_memory(Clock::manual(1_800_000_000_000).0).unwrap();
            let participant = store.enroll_participant().unwrap();
            let parent = store
                .register_actor(&participant, "codex-inbox-parent", "parent", None)
                .unwrap();
            let child = store
                .register_actor(
                    &participant,
                    "codex-inbox-child",
                    "child",
                    Some(&parent.proof),
                )
                .unwrap();
            let files = tempfile::tempdir().unwrap();
            let path = files
                .path()
                .join("inbox.txt")
                .to_string_lossy()
                .into_owned();
            let generation = store.enable_codex_inbox().unwrap();
            Self {
                store,
                child,
                generation,
                path,
                _files: files,
            }
        }

        fn send_unread(&self, body: &str) {
            let repair = self.store.clone().unguarded_repair();
            repair
                .register_agent(RegisterAgent {
                    name: "codex-inbox-test-sender".into(),
                    program: Program::Other,
                    project: None,
                    model: None,
                    description: None,
                })
                .unwrap();
            repair
                .send_message(SendMessage {
                    from: "codex-inbox-test-sender".into(),
                    to: vec![self.child.actor.name.clone()],
                    subject: "synthetic Codex inbox message".into(),
                    body: body.into(),
                    ..Default::default()
                })
                .unwrap();
        }

        fn admit(&self, native_call: &str, admission: &str) -> EditReceipt {
            self.store
                .begin_codex_inbox_edit(
                    &self.child.proof,
                    &self.generation,
                    native_call,
                    admission,
                    &self.path,
                )
                .unwrap()
        }

        fn complete(&self, admission: &str) {
            self.store
                .complete_actor_edit(&self.child.proof, admission, EditOutcome::Success)
                .unwrap();
        }

        fn consume(&self, native_call: &str, admission: &str) -> Result<Option<ActorInbox>> {
            self.store.consume_codex_inbox(
                &self.child.proof,
                &self.generation,
                native_call,
                admission,
                &self.path,
            )
        }
    }

    #[test]
    fn superseded_pending_call_cannot_consume() {
        let f = Fixture::new();
        f.send_unread("child-private synthetic payload");
        let old = f.admit("native-old", "admission-old");
        f.admit("native-new", "admission-new");
        assert_eq!(old, f.admit("native-old", "admission-old"));
        assert!(f
            .store
            .begin_codex_inbox_edit(
                &f.child.proof,
                &f.generation,
                "native-old",
                "admission-changed",
                &f.path,
            )
            .is_err());
        f.complete("admission-old");
        f.complete("admission-new");

        assert!(f.consume("native-old", "admission-old").unwrap().is_none());
        let current = f
            .consume("native-new", "admission-new")
            .unwrap()
            .expect("latest successful call may consume");
        assert_eq!(current.messages.len(), 1);
        assert_eq!(
            current.messages[0].message.body,
            "child-private synthetic payload"
        );
    }

    #[test]
    fn duplicate_pre_does_not_repoint_and_consume_is_once_without_ack() {
        let f = Fixture::new();
        f.send_unread("one-shot synthetic payload");
        let first = f.admit("native-one", "admission-one");
        let duplicate = f.admit("native-one", "admission-one");
        assert_eq!(first, duplicate);
        assert!(!serde_json::to_string(&first)
            .unwrap()
            .contains("one-shot synthetic payload"));
        f.complete("admission-one");

        let inbox = f
            .consume("native-one", "admission-one")
            .unwrap()
            .expect("first consume returns the inbox");
        assert!(f.consume("native-one", "admission-one").unwrap().is_none());
        assert_eq!(inbox.unread, 1);
        assert_eq!(inbox.messages.len(), 1);
        assert!(inbox.messages[0].read_at.is_none());
        assert!(inbox.messages[0].acked_at.is_none());
    }

    #[test]
    fn disable_reenable_changes_generation_and_rejects_old_callback() {
        let f = Fixture::new();
        f.send_unread("generation-bound synthetic payload");
        f.admit("native-before-disable", "admission-before-disable");
        f.complete("admission-before-disable");
        assert!(f.store.disable_codex_inbox().unwrap());
        assert!(!f.store.disable_codex_inbox().unwrap());
        assert_eq!(f.store.codex_inbox_generation().unwrap(), None);

        let next = f.store.enable_codex_inbox().unwrap();
        assert_ne!(next, f.generation);
        assert_eq!(f.store.enable_codex_inbox().unwrap(), next);
        assert!(f
            .store
            .consume_codex_inbox(
                &f.child.proof,
                &f.generation,
                "native-before-disable",
                "admission-before-disable",
                &f.path,
            )
            .unwrap()
            .is_none());
        assert!(f
            .store
            .begin_codex_inbox_edit(
                &f.child.proof,
                &f.generation,
                "native-before-disable",
                "admission-before-disable",
                &f.path,
            )
            .is_err());
    }

    #[test]
    fn concurrent_consume_returns_mail_to_exactly_one_caller() {
        let f = Fixture::new();
        f.send_unread("concurrent synthetic payload");
        f.admit("native-concurrent", "admission-concurrent");
        f.complete("admission-concurrent");

        let barrier = Arc::new(Barrier::new(3));
        let handles = (0..2)
            .map(|_| {
                let store = f.store.clone();
                let proof = f.child.proof.clone();
                let generation = f.generation.clone();
                let path = f.path.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    store
                        .consume_codex_inbox(
                            &proof,
                            &generation,
                            "native-concurrent",
                            "admission-concurrent",
                            &path,
                        )
                        .unwrap()
                        .is_some()
                })
            })
            .collect::<Vec<_>>();
        barrier.wait();
        let delivered = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .filter(|delivered| *delivered)
            .count();
        assert_eq!(delivered, 1);
        let still_unread = f
            .store
            .actor_inbox(
                &f.child.proof,
                InboxQuery {
                    unread_only: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(still_unread.unread, 1);
        assert!(still_unread.messages[0].read_at.is_none());
    }
}
