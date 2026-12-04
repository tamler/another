use std::cell::RefCell;
use std::sync::{
    atomic::{AtomicI64, Ordering},
    Arc, Barrier,
};

use another_core::{
    ActorProof, Clock, EditOutcome, InboxQuery, OutboxSubmission, RegisteredActor, Store,
};

struct Submission<'a> {
    grant: &'a str,
    native_call: &'a str,
    admission_id: &'a str,
    draft_id: &'a str,
    path: &'a str,
    subject: &'a str,
    body: &'a str,
}

struct Fixture {
    store: Store,
    now: Arc<AtomicI64>,
    sender: RegisteredActor,
    recipient: RegisteredActor,
    other: RegisteredActor,
    path: String,
    other_path: String,
    _files: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        let (clock, now) = Clock::manual(1_800_000_000_000);
        let store = Store::open_in_memory(clock).unwrap();
        let participant = store.enroll_participant().unwrap();
        let sender = store
            .register_actor(&participant, "outbox-sender", "sender", None)
            .unwrap();
        let recipient = store
            .register_actor(&participant, "outbox-recipient", "recipient", None)
            .unwrap();
        let other = store
            .register_actor(&participant, "outbox-other", "other", None)
            .unwrap();
        let files = tempfile::tempdir().unwrap();
        let path = files
            .path()
            .join("draft.json")
            .to_string_lossy()
            .into_owned();
        let other_path = files
            .path()
            .join("other-draft.json")
            .to_string_lossy()
            .into_owned();
        Self {
            store,
            now,
            sender,
            recipient,
            other,
            path,
            other_path,
            _files: files,
        }
    }

    fn grant(&self) -> String {
        self.store
            .allow_native_outbox(&self.sender.actor.name, &self.recipient.actor.name, |_| {
                Ok(())
            })
            .unwrap()
    }

    fn admission(&self, proof: &ActorProof, id: &str, path: &str) {
        let receipt = self
            .store
            .begin_actor_edit(proof, id, &[path.to_owned()], None)
            .unwrap();
        assert_eq!(receipt.targets.len(), 1);
        let completed = self
            .store
            .complete_actor_edit(proof, id, EditOutcome::Success)
            .unwrap();
        assert_eq!(completed.outcome, Some(EditOutcome::Success));
    }

    fn submit(
        &self,
        proof: &ActorProof,
        submission: &Submission<'_>,
    ) -> another_core::Result<String> {
        self.store.submit_native_outbox(
            proof,
            OutboxSubmission {
                grant_id: submission.grant,
                native_call: submission.native_call,
                admission_id: submission.admission_id,
                submit_path: submission.path,
                draft_id: submission.draft_id,
                digest: "sha256:synthetic-draft-digest",
                subject: submission.subject,
                body: submission.body,
            },
        )
    }

    fn unread_count(&self) -> usize {
        self.store
            .actor_inbox(
                &self.recipient.proof,
                InboxQuery {
                    unread_only: true,
                    ..Default::default()
                },
            )
            .unwrap()
            .messages
            .len()
    }
}

#[test]
fn concurrent_call_and_logical_draft_retries_commit_one_message() {
    let f = Fixture::new();
    let grant = f.grant();
    let sender = f.sender.clone();
    f.admission(&sender.proof, "admission-1", &f.path);

    let barrier = Arc::new(Barrier::new(3));
    let handles = (0..2)
        .map(|_| {
            let store = f.store.clone();
            let proof = sender.proof.clone();
            let grant = grant.clone();
            let barrier = barrier.clone();
            let path = f.path.clone();
            std::thread::spawn(move || {
                barrier.wait();
                store
                    .submit_native_outbox(
                        &proof,
                        OutboxSubmission {
                            grant_id: &grant,
                            native_call: "native-call-1",
                            admission_id: "admission-1",
                            submit_path: &path,
                            draft_id: "draft-1",
                            digest: "sha256:synthetic-draft-digest",
                            subject: "synthetic subject",
                            body: "synthetic body",
                        },
                    )
                    .unwrap()
            })
        })
        .collect::<Vec<_>>();
    barrier.wait();
    let ids = handles
        .into_iter()
        .map(|handle| handle.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(ids[0], ids[1]);

    f.admission(&sender.proof, "admission-2", &f.path);
    let logical_retry = f
        .submit(
            &sender.proof,
            &Submission {
                grant: &grant,
                native_call: "native-call-2",
                admission_id: "admission-2",
                draft_id: "draft-1",
                path: &f.path,
                subject: "synthetic subject",
                body: "synthetic body",
            },
        )
        .unwrap();
    assert_eq!(ids[0], logical_retry);
    assert_eq!(f.unread_count(), 1);
}

#[test]
fn native_call_replay_with_altered_draft_id_conflicts() {
    let f = Fixture::new();
    let grant = f.grant();
    f.store
        .check_native_outbox(&f.sender.proof, &grant)
        .unwrap();
    f.admission(&f.sender.proof, "admission-1", &f.path);
    f.submit(
        &f.sender.proof,
        &Submission {
            grant: &grant,
            native_call: "native-call-1",
            admission_id: "admission-1",
            draft_id: "draft-1",
            path: &f.path,
            subject: "subject",
            body: "body",
        },
    )
    .unwrap();
    assert!(f
        .submit(
            &f.sender.proof,
            &Submission {
                grant: &grant,
                native_call: "native-call-1",
                admission_id: "admission-1",
                draft_id: "draft-2",
                path: &f.path,
                subject: "subject",
                body: "body",
            },
        )
        .is_err());
    assert_eq!(f.unread_count(), 1);
}

#[test]
fn grant_setup_is_idempotent_and_revocation_invalidates_pending_submissions() {
    let f = Fixture::new();
    let first = f.grant();
    let second = f.grant();
    assert_eq!(first, second, "same endpoint epochs reuse their grant");

    f.admission(&f.sender.proof, "admission-pending", &f.path);
    assert!(f.store.revoke_native_outbox(&first).unwrap());
    let replacement = f.grant();
    assert_ne!(first, replacement);
    assert!(f
        .submit(
            &f.sender.proof,
            &Submission {
                grant: &first,
                native_call: "call-pending",
                admission_id: "admission-pending",
                draft_id: "draft-pending",
                path: &f.path,
                subject: "subject",
                body: "body",
            },
        )
        .is_err());
    assert_eq!(f.unread_count(), 0);
}

#[test]
fn grant_setup_callback_failure_does_not_leave_a_grant() {
    let f = Fixture::new();
    let captured_grant = RefCell::new(None);
    let failed =
        f.store
            .allow_native_outbox(&f.sender.actor.name, &f.recipient.actor.name, |grant_id| {
                *captured_grant.borrow_mut() = Some(grant_id.to_owned());
                Err(another_core::Error::Invalid(
                    "injected setup failure".into(),
                ))
            });
    assert!(failed.is_err());
    let failed_grant = captured_grant
        .into_inner()
        .expect("callback receives proposed grant ID");
    assert!(f
        .store
        .check_native_outbox(&f.sender.proof, &failed_grant)
        .is_err());

    let grant = f.grant();
    assert_ne!(grant, failed_grant);
    f.store
        .check_native_outbox(&f.sender.proof, &grant)
        .unwrap();
}

#[test]
fn grant_requires_exact_live_target_and_live_actor_epochs() {
    let f = Fixture::new();
    assert!(f
        .store
        .allow_native_outbox(&f.sender.actor.name, &f.other.actor.name, |_| Ok(()))
        .is_ok());
    assert!(f
        .store
        .allow_native_outbox(&f.sender.actor.name, "recipient", |_| Ok(()))
        .is_err());

    let grant = f.grant();
    f.store
        .end_actor_session(&f.recipient.proof, "recipient-end")
        .unwrap();
    assert!(f
        .store
        .check_native_outbox(&f.sender.proof, &grant)
        .is_err());
    let resumed = f.store.resume_actor(&f.recipient.proof, None).unwrap();
    assert!(f
        .store
        .check_native_outbox(&f.sender.proof, &grant)
        .is_err());

    let sender_grant = f
        .store
        .allow_native_outbox(&f.sender.actor.name, &resumed.actor.name, |_| Ok(()))
        .unwrap();
    f.store
        .end_actor_session(&f.sender.proof, "sender-end")
        .unwrap();
    let new_sender = f.store.resume_actor(&f.sender.proof, None).unwrap();
    assert!(f
        .store
        .check_native_outbox(&new_sender.proof, &sender_grant)
        .is_err());
}

#[test]
fn wrong_admission_generation_and_revoked_grant_cannot_submit() {
    let f = Fixture::new();
    let grant = f.grant();

    f.admission(&f.sender.proof, "admission-revoked", &f.path);
    assert!(f.store.revoke_native_outbox(&grant).unwrap());
    assert!(!f.store.revoke_native_outbox(&grant).unwrap());
    let replacement = f.grant();
    assert_ne!(grant, replacement);
    assert!(f
        .submit(
            &f.sender.proof,
            &Submission {
                grant: &grant,
                native_call: "call-revoked",
                admission_id: "admission-revoked",
                draft_id: "draft-revoked",
                path: &f.path,
                subject: "subject",
                body: "body",
            },
        )
        .is_err());

    f.admission(&f.sender.proof, "admission-wrong-path", &f.other_path);
    assert!(f
        .submit(
            &f.sender.proof,
            &Submission {
                grant: &replacement,
                native_call: "call-wrong-path",
                admission_id: "admission-wrong-path",
                draft_id: "draft-wrong-path",
                path: &f.path,
                subject: "subject",
                body: "body",
            },
        )
        .is_err());
    f.submit(
        &f.sender.proof,
        &Submission {
            grant: &replacement,
            native_call: "call-correct-path",
            admission_id: "admission-wrong-path",
            draft_id: "draft-correct-path",
            path: &f.other_path,
            subject: "subject",
            body: "body",
        },
    )
    .unwrap();
    assert_eq!(f.unread_count(), 1);

    f.admission(&f.sender.proof, "admission-expired", &f.path);
    f.now.fetch_add(121_000, Ordering::SeqCst);
    let replacement_lease = f
        .store
        .checkout_right(
            &f.other.proof,
            "replace-expired-file",
            another_core::CheckoutRight {
                subject_kind: another_core::SubjectKind::File,
                subject_key: f.path.clone(),
                ttl_seconds: None,
            },
        )
        .unwrap();
    assert!(f
        .submit(
            &f.sender.proof,
            &Submission {
                grant: &replacement,
                native_call: "call-expired",
                admission_id: "admission-expired",
                draft_id: "draft-expired",
                path: &f.path,
                subject: "subject",
                body: "body",
            },
        )
        .is_err());

    f.store
        .release_right(
            &f.other.proof,
            "release-replacement-file",
            another_core::LeaseRef::from(&replacement_lease),
        )
        .unwrap();
    f.admission(&f.sender.proof, "admission-after-expiry", &f.path);
    f.submit(
        &f.sender.proof,
        &Submission {
            grant: &replacement,
            native_call: "call-after-expiry",
            admission_id: "admission-after-expiry",
            draft_id: "draft-after-expiry",
            path: &f.path,
            subject: "subject",
            body: "body",
        },
    )
    .unwrap();
    assert_eq!(f.unread_count(), 2);
}
