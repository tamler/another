use super::*;

use crate::mail::{inbox_page, ActorInbox, InboxQuery};
use crate::queue::{ready_work_in, ReadyWorkSummary};

const POLICY_SLOT: i64 = 1;
const NATIVE_CALL_RECEIPT: &str = "codex-inbox-call/";
const ADMISSION_RECEIPT: &str = "codex-inbox-admission/";
const READY_PATCH_PREFIX: &str = "ready-patch/";

#[derive(Clone, Copy)]
enum NativeReadKind<'a> {
    Inbox,
    Ready { generation: &'a str },
}

enum NativeReadResult {
    Inbox(ActorInbox),
    Ready(String, Vec<ReadyWorkSummary>),
}

fn validate_admission_kind(kind: NativeReadKind<'_>, admission: &str) -> Result<()> {
    match kind {
        NativeReadKind::Inbox if admission.starts_with(READY_PATCH_PREFIX) => Err(Error::Invalid(
            "Codex inbox admission cannot use a ready-patch id".into(),
        )),
        NativeReadKind::Ready { .. } if !admission.starts_with(READY_PATCH_PREFIX) => Err(
            Error::Invalid("Codex ready-work admission must use a ready-patch id".into()),
        ),
        _ => Ok(()),
    }
}

fn native_read_fingerprints(
    kind: NativeReadKind<'_>,
    inbox_generation: &str,
    native_call: &str,
    admission: &str,
    path: &str,
) -> Result<(String, String)> {
    match kind {
        NativeReadKind::Inbox => Ok((
            fingerprint("codex.inbox.pre", &(inbox_generation, admission, path))?,
            fingerprint(
                "codex.inbox.admission",
                &(inbox_generation, native_call, path),
            )?,
        )),
        NativeReadKind::Ready { generation } => Ok((
            fingerprint(
                "codex.ready.pre",
                &(inbox_generation, generation, admission, path),
            )?,
            fingerprint(
                "codex.ready.admission",
                &(inbox_generation, generation, native_call, path),
            )?,
        )),
    }
}

fn receipt_matches(
    conn: &Connection,
    actor: &ActorView,
    request: &str,
    expected: &str,
) -> Result<bool> {
    let saved: Option<String> = conn
        .query_row(
            "SELECT fingerprint FROM contract_receipts
             WHERE actor_id = ?1 AND session_epoch = ?2 AND request_id = ?3",
            params![actor.actor_id, actor.session_epoch, request],
            |row| row.get(0),
        )
        .optional()?;
    Ok(saved.as_deref() == Some(expected))
}

fn require_ready_generation(conn: &Connection, generation: &str) -> Result<()> {
    if crate::native_ready::read_codex_grant(conn)?
        .is_some_and(|grant| grant.generation == generation)
    {
        Ok(())
    } else {
        Err(Error::Forbidden(
            "Codex native ready-work is disabled or its generation is stale".into(),
        ))
    }
}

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
        self.begin_native_read_edit(
            proof,
            generation,
            NativeReadKind::Inbox,
            native_call,
            admission,
            path,
        )
    }

    /// Admit a Codex file edit as a potential native ready-work read. Both the inbox and
    /// ready-work opt-ins must be active when the edit is admitted.
    pub fn begin_codex_ready_edit(
        &self,
        proof: &ActorProof,
        inbox_generation: &str,
        ready_generation: &str,
        native_call: &str,
        admission: &str,
        path: &str,
    ) -> Result<EditReceipt> {
        self.begin_native_read_edit(
            proof,
            inbox_generation,
            NativeReadKind::Ready {
                generation: ready_generation,
            },
            native_call,
            admission,
            path,
        )
    }

    fn begin_native_read_edit(
        &self,
        proof: &ActorProof,
        inbox_generation: &str,
        kind: NativeReadKind<'_>,
        native_call: &str,
        admission: &str,
        path: &str,
    ) -> Result<EditReceipt> {
        valid_call_id(native_call)?;
        valid_call_id(admission)?;
        validate_admission_kind(kind, admission)?;
        self.write(|tx| {
            let actor = check_actor(tx, proof, tx.now, true)?;
            require_generation(tx, inbox_generation)?;
            if let NativeReadKind::Ready { generation } = kind {
                require_ready_generation(tx, generation)?;
            }

            let (call_hash, admission_hash) =
                native_read_fingerprints(kind, inbox_generation, native_call, admission, path)?;
            let call_request = call_receipt_id(NATIVE_CALL_RECEIPT, native_call);
            if let Some(saved) = replay(tx, &actor, &call_request, &call_hash)? {
                return Ok(saved);
            }

            let admission_request = call_receipt_id(ADMISSION_RECEIPT, admission);
            if replay::<EditReceipt>(tx, &actor, &admission_request, &admission_hash)?.is_some() {
                return Err(Error::Conflict(
                    match kind {
                        NativeReadKind::Inbox => {
                            "Codex inbox admission reused by another native call"
                        }
                        NativeReadKind::Ready { .. } => {
                            "Codex ready-work admission reused by another native call"
                        }
                    }
                    .into(),
                ));
            }

            if matches!(kind, NativeReadKind::Ready { .. }) {
                let existing_operation: bool = tx.query_row(
                    "SELECT EXISTS(
                       SELECT 1 FROM actor_operations
                       WHERE actor_id = ?1 AND session_epoch = ?2 AND call_id = ?3
                     )",
                    params![actor.actor_id, actor.session_epoch, admission],
                    |row| row.get(0),
                )?;
                if existing_operation {
                    return Err(Error::Conflict(
                        "Codex ready-work admission already belongs to another edit".into(),
                    ));
                }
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
                    inbox_generation,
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
        match self.consume_native_read(
            proof,
            generation,
            NativeReadKind::Inbox,
            native_call,
            admission,
            path,
        )? {
            Some(NativeReadResult::Inbox(inbox)) => Ok(Some(inbox)),
            _ => Ok(None),
        }
    }

    /// Consume the latest successful edit as one bounded, scope-filtered ready-work read.
    /// Inbox and ready-work opt-ins, actor proof, edit result, lease and query share one
    /// transaction; disabling either grant prevents disclosure.
    pub fn consume_codex_ready(
        &self,
        proof: &ActorProof,
        inbox_generation: &str,
        ready_generation: &str,
        native_call: &str,
        admission: &str,
        path: &str,
    ) -> Result<Option<(String, Vec<ReadyWorkSummary>)>> {
        match self.consume_native_read(
            proof,
            inbox_generation,
            NativeReadKind::Ready {
                generation: ready_generation,
            },
            native_call,
            admission,
            path,
        )? {
            Some(NativeReadResult::Ready(scope, items)) => Ok(Some((scope, items))),
            _ => Ok(None),
        }
    }

    fn consume_native_read(
        &self,
        proof: &ActorProof,
        inbox_generation: &str,
        kind: NativeReadKind<'_>,
        native_call: &str,
        admission: &str,
        path: &str,
    ) -> Result<Option<NativeReadResult>> {
        valid_call_id(native_call)?;
        valid_call_id(admission)?;
        validate_admission_kind(kind, admission)?;
        self.write(|tx| {
            let actor = check_actor(tx, proof, tx.now, true)?;
            if policy_generation(tx)?.as_deref() != Some(inbox_generation) {
                return Ok(None);
            }
            let ready_grant = match kind {
                NativeReadKind::Inbox => None,
                NativeReadKind::Ready { generation } => {
                    let Some(grant) = crate::native_ready::read_codex_grant(tx)? else {
                        return Ok(None);
                    };
                    if grant.generation != generation {
                        return Ok(None);
                    }
                    Some(grant)
                }
            };

            let (call_hash, admission_hash) =
                native_read_fingerprints(kind, inbox_generation, native_call, admission, path)?;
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
            if latest_generation != inbox_generation
                || latest_call != native_call
                || latest_admission != admission
                || consumed
            {
                return Ok(None);
            }

            let call_request = call_receipt_id(NATIVE_CALL_RECEIPT, native_call);
            let admission_request = call_receipt_id(ADMISSION_RECEIPT, admission);
            if !receipt_matches(tx, &actor, &call_request, &call_hash)?
                || !receipt_matches(tx, &actor, &admission_request, &admission_hash)?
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
                    inbox_generation,
                    native_call,
                    admission
                ],
            )?;
            if consumed_count != 1 {
                return Ok(None);
            }

            match ready_grant {
                None => Ok(Some(NativeReadResult::Inbox(inbox_page(
                    tx,
                    &actor.actor_id,
                    &actor.name,
                    InboxQuery {
                        unread_only: true,
                        limit: 5,
                        ..Default::default()
                    },
                    false,
                )?))),
                Some(grant) => Ok(Some(NativeReadResult::Ready(
                    grant.scope.clone(),
                    ready_work_in(tx, tx.node_id, tx.now, Some(&grant.scope), 6)?,
                ))),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Barrier};

    use crate::{
        AdmitItem, Clock, NativeReadyGrant, Program, ProposeItem, QueueCaller, QueueKind,
        QueuePriority, RegisterAgent, SendMessage,
    };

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

        fn enable_ready(&self) -> NativeReadyGrant {
            enable_codex_ready(&self.store, "M6")
        }

        fn admit_ready(
            &self,
            ready_generation: &str,
            native_call: &str,
            admission: &str,
        ) -> EditReceipt {
            self.store
                .begin_codex_ready_edit(
                    &self.child.proof,
                    &self.generation,
                    ready_generation,
                    native_call,
                    admission,
                    &self.path,
                )
                .unwrap()
        }

        fn consume_ready(
            &self,
            ready_generation: &str,
            native_call: &str,
            admission: &str,
        ) -> Result<Option<(String, Vec<ReadyWorkSummary>)>> {
            self.store.consume_codex_ready(
                &self.child.proof,
                &self.generation,
                ready_generation,
                native_call,
                admission,
                &self.path,
            )
        }
    }

    fn admit_work(store: &Store, title: &str, scope: &str) {
        let proposed = store
            .queue_propose(
                &QueueCaller::Owner,
                ProposeItem {
                    title: title.into(),
                    body: "private task body".into(),
                    scope: Some(scope.into()),
                    done_when: Some("the test completes".into()),
                    kind: QueueKind::Work,
                },
            )
            .unwrap();
        store
            .queue_admit(
                &QueueCaller::Owner,
                &proposed.label,
                AdmitItem {
                    priority: Some(QueuePriority::Normal),
                    ..Default::default()
                },
            )
            .unwrap();
    }

    fn enable_codex_ready(store: &Store, scope: &str) -> NativeReadyGrant {
        let grant = store.enable_native_ready(scope).unwrap();
        store.allow_codex_native_ready(&grant).unwrap();
        grant
    }

    #[test]
    fn inbox_fingerprints_remain_frozen_and_ready_hashes_bind_both_generations() {
        assert_eq!(
            native_read_fingerprints(
                NativeReadKind::Inbox,
                "inbox-generation",
                "native-call",
                "inbox-patch/read",
                "/tmp/marker",
            )
            .unwrap(),
            (
                "558fcd839a3590997b7875268cfa8118a5756b837e48c26f9f247c3f232382b3".into(),
                "3fd9521b72675252247bb21b7a6e86b618c9e63ad8b033754fe4bb0077b4ecf4".into(),
            )
        );
        assert_eq!(
            native_read_fingerprints(
                NativeReadKind::Ready {
                    generation: "ready-generation",
                },
                "inbox-generation",
                "native-call",
                "ready-patch/read",
                "/tmp/marker",
            )
            .unwrap(),
            (
                "9204847ae521999012fa3bbd29de5777c15aad21d86019bbc54145f12f2aeb80".into(),
                "80ad07c218cbbe918b3fc7eeebf0786c5a421c50d6eee8590e0a14482a1866be".into(),
            )
        );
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

    #[test]
    fn inbox_ready_inbox_reads_use_only_their_own_data() {
        let f = Fixture::new();
        f.send_unread("private inbox body must stay out of ready results");
        admit_work(&f.store, "task in granted scope", "M6");
        admit_work(&f.store, "task outside granted scope", "M5");
        let ready_grant = f.enable_ready();

        f.admit("first-inbox-call", "inbox-patch/first-inbox");
        f.complete("inbox-patch/first-inbox");
        let ready_receipt = f.admit_ready(
            &ready_grant.generation,
            "ready-call",
            "ready-patch/ready-attempt",
        );
        assert!(f
            .consume("first-inbox-call", "inbox-patch/first-inbox")
            .unwrap()
            .is_none());
        f.complete("ready-patch/ready-attempt");
        let (scope, rows) = f
            .consume_ready(
                &ready_grant.generation,
                "ready-call",
                "ready-patch/ready-attempt",
            )
            .unwrap()
            .expect("the confirmed ready edit returns ready work");
        assert_eq!(scope, "M6");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].title, "task in granted scope");
        assert_eq!(rows[0].scope.as_deref(), Some("M6"));
        assert!(!serde_json::to_string(&ready_receipt)
            .unwrap()
            .contains("private inbox body"));
        let inbox = f
            .store
            .actor_inbox(
                &f.child.proof,
                InboxQuery {
                    unread_only: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(inbox.unread, 1);
        assert_eq!(
            inbox.messages[0].message.body,
            "private inbox body must stay out of ready results"
        );
        assert!(inbox.messages[0].read_at.is_none());
        assert!(inbox.messages[0].acked_at.is_none());

        f.admit("second-inbox-call", "inbox-patch/second-inbox");
        f.complete("inbox-patch/second-inbox");
        let inbox = f
            .consume("second-inbox-call", "inbox-patch/second-inbox")
            .unwrap()
            .expect("inbox remains usable with ready-work enabled");
        assert_eq!(
            inbox.messages[0].message.body,
            "private inbox body must stay out of ready results"
        );
    }

    #[test]
    fn native_call_cannot_be_reused_across_types_or_adopt_a_generic_edit() {
        let f = Fixture::new();
        f.send_unread("still private");
        let ready_grant = f.enable_ready();
        f.admit("shared-native-call", "inbox-patch/first");
        f.complete("inbox-patch/first");

        assert!(f
            .store
            .begin_codex_ready_edit(
                &f.child.proof,
                &f.generation,
                &ready_grant.generation,
                "shared-native-call",
                "ready-patch/second",
                &f.path,
            )
            .is_err());
        assert!(f
            .consume_ready(
                &ready_grant.generation,
                "shared-native-call",
                "ready-patch/second",
            )
            .unwrap()
            .is_none());
        assert!(f
            .consume("shared-native-call", "inbox-patch/first")
            .unwrap()
            .is_some());

        f.store
            .begin_actor_edit(
                &f.child.proof,
                "ready-patch/generic-edit",
                std::slice::from_ref(&f.path),
                None,
            )
            .unwrap();
        assert!(f
            .store
            .begin_codex_ready_edit(
                &f.child.proof,
                &f.generation,
                &ready_grant.generation,
                "new-native-call",
                "ready-patch/generic-edit",
                &f.path,
            )
            .is_err());
    }

    #[test]
    fn codex_needs_its_own_matching_ready_opt_in() {
        let f = Fixture::new();
        let claude_grant = f.store.enable_native_ready("M6").unwrap();
        assert!(f.store.codex_native_ready_grant().unwrap().is_none());
        assert!(f
            .store
            .begin_codex_ready_edit(
                &f.child.proof,
                &f.generation,
                &claude_grant.generation,
                "claude-only-call",
                "ready-patch/claude-only",
                &f.path,
            )
            .is_err());

        let codex_grant = enable_codex_ready(&f.store, "M6");
        assert_eq!(codex_grant.generation, claude_grant.generation);
        assert_eq!(
            f.store.codex_native_ready_grant().unwrap().unwrap().scope,
            "M6"
        );
        f.store
            .write(|tx| {
                tx.execute("UPDATE native_ready_policy SET scope='M5' WHERE slot=2", [])?;
                Ok(())
            })
            .unwrap();
        assert!(f.store.codex_native_ready_grant().unwrap().is_none());
        assert!(f
            .store
            .begin_codex_ready_edit(
                &f.child.proof,
                &f.generation,
                &codex_grant.generation,
                "scope-mismatch-call",
                "ready-patch/scope-mismatch",
                &f.path,
            )
            .is_err());
        f.store.allow_codex_native_ready(&codex_grant).unwrap();

        let admission = "ready-patch/generation-mismatch";
        f.admit_ready(
            &codex_grant.generation,
            "generation-mismatch-call",
            admission,
        );
        f.complete(admission);
        f.store
            .write(|tx| {
                tx.execute(
                    "UPDATE native_ready_policy SET generation='stale' WHERE slot=2",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        assert!(f
            .consume_ready(
                &codex_grant.generation,
                "generation-mismatch-call",
                admission,
            )
            .unwrap()
            .is_none());
        f.store.allow_codex_native_ready(&codex_grant).unwrap();
        assert!(f
            .consume_ready(
                &codex_grant.generation,
                "generation-mismatch-call",
                admission,
            )
            .unwrap()
            .is_some());

        // Simulate an older binary deleting only the primary slot, then recreating it.
        f.store
            .write(|tx| {
                tx.execute("DELETE FROM native_ready_policy WHERE slot=1", [])?;
                Ok(())
            })
            .unwrap();
        let recreated = f.store.enable_native_ready("M6").unwrap();
        assert_ne!(recreated.generation, codex_grant.generation);
        assert!(f.store.allow_codex_native_ready(&codex_grant).is_err());
        assert!(f.store.codex_native_ready_grant().unwrap().is_none());
    }

    #[test]
    fn forged_ready_posts_leave_the_legitimate_read_pending() {
        let f = Fixture::new();
        let ready_grant = f.enable_ready();
        let admission = "ready-patch/forged-posts";
        f.admit_ready(&ready_grant.generation, "real-native-call", admission);
        f.complete(admission);

        for (inbox_generation, ready_generation, native_call, posted_path) in [
            (
                f.generation.as_str(),
                ready_grant.generation.as_str(),
                "wrong-native-call",
                f.path.as_str(),
            ),
            (
                f.generation.as_str(),
                "wrong-ready-generation",
                "real-native-call",
                f.path.as_str(),
            ),
            (
                "wrong-inbox-generation",
                ready_grant.generation.as_str(),
                "real-native-call",
                f.path.as_str(),
            ),
            (
                f.generation.as_str(),
                ready_grant.generation.as_str(),
                "real-native-call",
                "wrong-path",
            ),
        ] {
            assert!(f
                .store
                .consume_codex_ready(
                    &f.child.proof,
                    inbox_generation,
                    ready_generation,
                    native_call,
                    admission,
                    posted_path,
                )
                .unwrap()
                .is_none());
        }
        assert!(f
            .store
            .consume_codex_inbox(
                &f.child.proof,
                &f.generation,
                "real-native-call",
                admission,
                &f.path,
            )
            .is_err());
        assert!(f
            .consume_ready(&ready_grant.generation, "real-native-call", admission)
            .unwrap()
            .is_some());
    }

    #[test]
    fn revoking_ready_policy_between_pre_and_post_is_atomic_across_handles() {
        let files = tempfile::tempdir().unwrap();
        let home = files.path().join("another-home");
        let first = Store::open(&home).unwrap();
        let second = Store::open(&home).unwrap();
        let participant = first.enroll_participant().unwrap();
        let actor = first
            .register_actor(&participant, "codex-ready-revoke", "codex", None)
            .unwrap();
        let path = files
            .path()
            .join("ready-marker.txt")
            .to_string_lossy()
            .into_owned();
        let inbox_generation = first.enable_codex_inbox().unwrap();
        let ready_grant = enable_codex_ready(&first, "M6");
        admit_work(&first, "still scoped", "M6");
        let admission = "ready-patch/revoked-before-post";
        first
            .begin_codex_ready_edit(
                &actor.proof,
                &inbox_generation,
                &ready_grant.generation,
                "ready-call-before-revoke",
                admission,
                &path,
            )
            .unwrap();
        first
            .complete_actor_edit(&actor.proof, admission, EditOutcome::Success)
            .unwrap();

        assert_eq!(
            second.disable_native_ready().unwrap().unwrap().generation,
            ready_grant.generation
        );
        assert!(first
            .consume_codex_ready(
                &actor.proof,
                &inbox_generation,
                &ready_grant.generation,
                "ready-call-before-revoke",
                admission,
                &path,
            )
            .unwrap()
            .is_none());
        let replacement = enable_codex_ready(&second, "M6");
        assert_ne!(replacement.generation, ready_grant.generation);
        for generation in [&ready_grant.generation, &replacement.generation] {
            assert!(first
                .consume_codex_ready(
                    &actor.proof,
                    &inbox_generation,
                    generation,
                    "ready-call-before-revoke",
                    admission,
                    &path,
                )
                .unwrap()
                .is_none());
        }

        let inbox_admission = "inbox-patch-after-ready-revoke";
        first
            .begin_codex_inbox_edit(
                &actor.proof,
                &inbox_generation,
                "inbox-call-after-ready-revoke",
                inbox_admission,
                &path,
            )
            .unwrap();
        first
            .complete_actor_edit(&actor.proof, inbox_admission, EditOutcome::Success)
            .unwrap();
        assert!(first
            .consume_codex_inbox(
                &actor.proof,
                &inbox_generation,
                "inbox-call-after-ready-revoke",
                inbox_admission,
                &path,
            )
            .unwrap()
            .is_some());
    }
}
