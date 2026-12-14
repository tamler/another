//! Versioned private-channel facade over the actor/lease core. A name, native id,
//! process id or environment selector is never accepted in place of a capability.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::actor_leases::JoinedMutation;
use crate::{
    ActorProof, CheckoutRight, EditOutcome, Error, LeaseRef, ParticipantProof, PresenceClaim,
    Result, Store,
};

#[cfg(test)]
std::thread_local! {
    static FAIL_NEXT_COMPATIBILITY_PROJECTION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
fn fail_next_compatibility_projection() {
    FAIL_NEXT_COMPATIBILITY_PROJECTION.with(|fail| fail.set(true));
}

fn compatibility_effect<T: Serialize>(
    effect_may_have_committed: &mut bool,
    result: Result<T>,
) -> Result<Value> {
    match result {
        Ok(value) => {
            *effect_may_have_committed = true;
            Ok(serde_json::to_value(value)?)
        }
        Err(error) => {
            // Store::write rolls back domain refusals; low-level failures can leave the
            // transaction's commit outcome uncertain and must never authorize a retry.
            if matches!(&error, Error::Db(_) | Error::Io(_) | Error::Json(_)) {
                *effect_may_have_committed = true;
            }
            Err(error)
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgentEnvelope {
    pub major: u32,
    pub minor: u32,
    pub request_id: String,
    #[serde(default)]
    pub required_features: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presence: Option<PresenceClaim>,
    pub operation: AgentOperation,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "operation", rename_all = "snake_case", deny_unknown_fields)]
pub enum AgentOperation {
    Inbox {
        actor: ActorProof,
    },
    Check {
        actor: ActorProof,
        lease: LeaseRef,
    },
    Resolve {
        participant: ParticipantProof,
        native_key: String,
    },
    CheckEdit {
        actor: ActorProof,
        call_id: String,
    },
    Compatibility {
        actor: ActorProof,
        action: CompatibilityAction,
    },
    Register {
        participant: ParticipantProof,
        native_key: String,
        label: String,
        parent: Option<ActorProof>,
    },
    Resume {
        actor: ActorProof,
        parent: Option<ActorProof>,
    },
    Checkout {
        actor: ActorProof,
        checkout: CheckoutRight,
    },
    Renew {
        actor: ActorProof,
        lease: LeaseRef,
    },
    Release {
        actor: ActorProof,
        lease: LeaseRef,
    },
    EditBegin {
        actor: ActorProof,
        targets: Vec<String>,
        ttl_seconds: Option<i64>,
    },
    EditComplete {
        actor: ActorProof,
        call_id: String,
        outcome: EditOutcome,
    },
    Activity {
        actor: ActorProof,
    },
    Heartbeat {
        actor: ActorProof,
    },
    SetStatus {
        actor: ActorProof,
        status: String,
    },
    SetAwayAfter {
        actor: ActorProof,
        seconds: i64,
    },
    SetWork {
        actor: ActorProof,
        work: Option<String>,
    },
    Progress {
        actor: ActorProof,
    },
    SessionEnd {
        actor: ActorProof,
    },
    Status,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum CompatibilityAction {
    Hold {
        project: String,
        paths: Vec<String>,
        ttl_seconds: Option<i64>,
    },
    RenewHolds {
        hold_ids: Vec<String>,
    },
    ReleaseHolds {
        hold_ids: Vec<String>,
    },
    ReleaseHoldPaths {
        base: std::path::PathBuf,
        paths: Vec<String>,
    },
    RegisterResource {
        name: String,
        kind: crate::ResourceKind,
        endpoint: Option<String>,
        ttl_seconds: Option<i64>,
    },
    Borrow {
        resource_id: String,
        ttl_seconds: Option<i64>,
    },
    ReleaseResource {
        resource_id: String,
        lease: LeaseRef,
    },
    Next {
        ttl_seconds: Option<i64>,
    },
    Done {
        item: String,
        summary: String,
        commit: String,
        lease: LeaseRef,
    },
    Send {
        to: Vec<String>,
        subject: String,
        body: String,
        #[serde(default)]
        create_request: bool,
        due_in_seconds: Option<i64>,
    },
    Request {
        request_id: String,
        request_action: crate::RequestAction,
        ttl_seconds: Option<i64>,
        lease: Option<LeaseRef>,
        note: Option<String>,
    },
    Acknowledge {
        message_id: String,
    },
    Reply {
        message_id: String,
        body: String,
    },
    ClaimRequest {
        request_id: String,
    },
}

impl Store {
    /// The caller transports this envelope over a private integration channel. Do
    /// not log it: registration and actor requests contain private capabilities.
    pub fn agent_contract(&self, request: AgentEnvelope) -> Result<Value> {
        if request.major != 1
            || request.required_features.iter().any(|f| {
                !matches!(
                    f.as_str(),
                    "leases" | "session_end" | "exact_targets" | "mail_ack" | "mail_inbox"
                )
            })
        {
            return Err(Error::Invalid(
                "INCOMPATIBLE_VERSION: expected another.agent/1 and supported required features"
                    .into(),
            ));
        }
        if request.request_id.is_empty()
            || request.request_id.len() > 4096
            || request.request_id.contains('\0')
        {
            return Err(Error::Invalid(
                "request_id must be 1-4096 bytes without NUL".into(),
            ));
        }
        let id = &request.request_id;
        let presence = request.presence.clone();
        match &request.operation {
            AgentOperation::Check { actor, .. }
            | AgentOperation::CheckEdit { actor, .. }
            | AgentOperation::Compatibility { actor, .. }
            | AgentOperation::Checkout { actor, .. }
            | AgentOperation::Renew { actor, .. }
            | AgentOperation::Release { actor, .. }
            | AgentOperation::EditBegin { actor, .. }
            | AgentOperation::EditComplete { actor, .. } => {
                self.touch_joined_actor_with_presence(actor, false, presence.as_ref())?;
            }
            _ => {}
        }
        let reminder = match &request.operation {
            AgentOperation::Checkout { actor, .. }
            | AgentOperation::Renew { actor, .. }
            | AgentOperation::Release { actor, .. }
            | AgentOperation::EditBegin { actor, .. } => {
                self.contract_action_activity(actor, id, false)?
            }
            AgentOperation::EditComplete { actor, call_id, .. } => {
                self.contract_action_activity(actor, call_id, true)?
            }
            _ => None,
        };
        let inbox_read = matches!(&request.operation, AgentOperation::Inbox { .. });
        let result = match request.operation {
            AgentOperation::Inbox { actor } => {
                let inbox = self.actor_inbox(
                    &actor,
                    crate::InboxQuery {
                        limit: 1,
                        unread_only: true,
                        ..Default::default()
                    },
                )?;
                let message = inbox.messages.into_iter().next().map(|entry| {
                    let m = entry.message;
                    json!({"message_id": m.message_id, "from": m.from, "subject": m.subject, "body": m.body})
                });
                json!({"agent": inbox.agent, "unread": inbox.unread, "message": message})
            }
            AgentOperation::Check { actor, lease } => {
                serde_json::to_value(self.check_right(&actor, &lease)?)?
            }
            AgentOperation::Resolve {
                participant,
                native_key,
            } => serde_json::to_value(self.resolve_registered_actor(&participant, &native_key)?)?,
            AgentOperation::CheckEdit { actor, call_id } => {
                serde_json::to_value(self.check_actor_edit(&actor, &call_id)?)?
            }
            AgentOperation::Compatibility { actor, action } => {
                let fingerprint = serde_json::to_value(&action)?;
                crate::actor_leases::compatibility_call(
                    self,
                    &actor,
                    id,
                    &fingerprint,
                    |scoped, key, effect_may_have_committed| {
                        // `scoped` carries the typed proof; `key` is the public actor id
                        // selecting it. Every called mutation revalidates proof and epoch
                        // inside its own transaction.
                        let key = key.to_owned();
                        let projection = match action {
                            CompatibilityAction::Hold {
                                project,
                                paths,
                                ttl_seconds,
                            } => compatibility_effect(
                                effect_may_have_committed,
                                scoped.acquire_holds(crate::AcquireHolds {
                                    agent: key,
                                    project,
                                    paths,
                                    ttl_seconds,
                                    exclusive: true,
                                    reason: None,
                                    repo_wide: false,
                                }),
                            )?,
                            CompatibilityAction::RenewHolds { hold_ids } => compatibility_effect(
                                effect_may_have_committed,
                                scoped.renew_holds(&key, &hold_ids),
                            )?,
                            CompatibilityAction::ReleaseHolds { hold_ids } => compatibility_effect(
                                effect_may_have_committed,
                                scoped.release_holds(&key, &hold_ids),
                            )?,
                            CompatibilityAction::ReleaseHoldPaths { base, paths } => {
                                if !base.is_absolute() || paths.is_empty() {
                                    return Err(Error::Invalid(
                                        "release requires an absolute base and at least one path"
                                            .into(),
                                    ));
                                }
                                let paths: Vec<_> = paths
                                    .into_iter()
                                    .map(|shown| crate::ReleasePath {
                                        path: base.join(&shown),
                                        shown,
                                        maybe_id: false,
                                    })
                                    .collect();
                                compatibility_effect(
                                    effect_may_have_committed,
                                    scoped.release_paths(&key, &paths, None),
                                )?
                            }
                            CompatibilityAction::RegisterResource {
                                name,
                                kind,
                                endpoint,
                                ttl_seconds,
                            } => compatibility_effect(
                                effect_may_have_committed,
                                scoped.register_resource(crate::RegisterResource {
                                    agent: key,
                                    name,
                                    kind,
                                    endpoint,
                                    ttl_seconds,
                                    project: None,
                                    port: None,
                                    pid: None,
                                    purpose: None,
                                    mode: crate::LeaseMode::Shared,
                                    metadata: None,
                                }),
                            )?,
                            CompatibilityAction::Borrow {
                                resource_id,
                                ttl_seconds,
                            } => compatibility_effect(
                                effect_may_have_committed,
                                scoped.borrow_resource(
                                    &key,
                                    &crate::ResourceRef::Id(resource_id),
                                    ttl_seconds,
                                ),
                            )?,
                            CompatibilityAction::ReleaseResource { resource_id, lease } => {
                                compatibility_effect(
                                    effect_may_have_committed,
                                    scoped.release_resource_with_lease(
                                        &key,
                                        &crate::ResourceRef::Id(resource_id),
                                        false,
                                        Some(&lease),
                                    ),
                                )?
                            }
                            CompatibilityAction::Next { ttl_seconds } => compatibility_effect(
                                effect_may_have_committed,
                                scoped.queue_next_with_ttl(&key, ttl_seconds),
                            )?,
                            CompatibilityAction::Done {
                                item,
                                summary,
                                commit,
                                lease,
                            } => compatibility_effect(
                                effect_may_have_committed,
                                scoped.queue_done_with_lease(
                                    &key,
                                    &item,
                                    crate::DoneItem {
                                        summary,
                                        pointer_kind: crate::PointerKind::Commit,
                                        pointer: commit,
                                    },
                                    Some(&lease),
                                ),
                            )?,
                            CompatibilityAction::Send {
                                to,
                                subject,
                                body,
                                create_request,
                                due_in_seconds,
                            } => compatibility_effect(
                                effect_may_have_committed,
                                scoped.send_message(crate::SendMessage {
                                    from: key,
                                    to,
                                    subject,
                                    body,
                                    request: create_request
                                        .then_some(crate::NewRequest { due_in_seconds }),
                                    ..Default::default()
                                }),
                            )?,
                            CompatibilityAction::Acknowledge { message_id } => {
                                compatibility_effect(
                                    effect_may_have_committed,
                                    scoped.acknowledge(&key, &[message_id], true),
                                )?
                            }
                            CompatibilityAction::Reply { message_id, body } => {
                                compatibility_effect(
                                    effect_may_have_committed,
                                    scoped.reply(crate::Reply {
                                        from: key,
                                        message_id,
                                        body,
                                        ..Default::default()
                                    }),
                                )?
                            }
                            CompatibilityAction::ClaimRequest { request_id } => {
                                compatibility_effect(
                                    effect_may_have_committed,
                                    scoped.update_request(crate::RequestUpdate {
                                        agent: key,
                                        request_id,
                                        action: crate::RequestAction::Claim,
                                        due_in_seconds: None,
                                        note: None,
                                    }),
                                )?
                            }
                            CompatibilityAction::Request {
                                request_id,
                                request_action,
                                ttl_seconds,
                                lease,
                                note,
                            } => compatibility_effect(
                                effect_may_have_committed,
                                scoped.update_request_with_lease(
                                    crate::RequestUpdate {
                                        agent: key,
                                        request_id,
                                        action: request_action,
                                        note,
                                        due_in_seconds: None,
                                    },
                                    None,
                                    ttl_seconds,
                                    lease.as_ref(),
                                ),
                            )?,
                        };
                        // The actor's live leases only: ended ones are history, and
                        // returning them made every call grow with that history.
                        #[cfg(test)]
                        if FAIL_NEXT_COMPATIBILITY_PROJECTION.with(|fail| fail.replace(false)) {
                            return Err(Error::Db(rusqlite::Error::InvalidQuery));
                        }
                        let leases = self.live_leases_of(&actor.actor_id)?;
                        Ok(json!({"projection":projection, "leases":leases}))
                    },
                )?
            }
            AgentOperation::Register {
                participant,
                native_key,
                label,
                parent,
            } => serde_json::to_value(self.register_actor(
                &participant,
                &native_key,
                &label,
                parent.as_ref(),
            )?)?,
            AgentOperation::Resume { actor, parent } => {
                serde_json::to_value(self.resume_actor(&actor, parent.as_ref())?)?
            }
            AgentOperation::Checkout { actor, checkout } => {
                if !matches!(
                    checkout.subject_kind,
                    crate::SubjectKind::File | crate::SubjectKind::Presence
                ) {
                    return Err(Error::Forbidden("NO_CALL_CONTEXT: business subjects require their authenticated admission/projection operation; unconverted reservation routes refuse".into()));
                }
                serde_json::to_value(self.checkout_right(&actor, id, checkout)?)?
            }
            AgentOperation::Renew { actor, lease } => {
                serde_json::to_value(self.renew_right(&actor, id, lease)?)?
            }
            AgentOperation::Release { actor, lease } => {
                serde_json::to_value(self.release_right(&actor, id, lease)?)?
            }
            AgentOperation::EditBegin {
                actor,
                targets,
                ttl_seconds,
            } => serde_json::to_value(self.begin_actor_edit(&actor, id, &targets, ttl_seconds)?)?,
            AgentOperation::EditComplete {
                actor,
                call_id,
                outcome,
            } => serde_json::to_value(self.complete_actor_edit(&actor, &call_id, outcome)?)?,
            AgentOperation::Activity { actor } => json!({
                "reminder": self.actor_activity_with_presence(&actor, presence.as_ref())?
            }),
            AgentOperation::Heartbeat { actor } => {
                self.apply_joined_mutation(
                    &actor,
                    Some(id),
                    JoinedMutation::Heartbeat,
                    presence.as_ref(),
                )?;
                json!({})
            }
            AgentOperation::SetStatus { actor, status } => {
                self.apply_joined_mutation(
                    &actor,
                    Some(id),
                    JoinedMutation::Status(&status),
                    presence.as_ref(),
                )?;
                json!({})
            }
            AgentOperation::SetAwayAfter { actor, seconds } => {
                self.apply_joined_mutation(
                    &actor,
                    Some(id),
                    JoinedMutation::AwayAfter(seconds),
                    presence.as_ref(),
                )?;
                json!({})
            }
            AgentOperation::SetWork { actor, work } => {
                self.apply_joined_mutation(
                    &actor,
                    Some(id),
                    JoinedMutation::Work(work.as_deref()),
                    presence.as_ref(),
                )?;
                json!({})
            }
            AgentOperation::Progress { actor } => {
                self.apply_joined_mutation(
                    &actor,
                    Some(id),
                    JoinedMutation::Progress,
                    presence.as_ref(),
                )?;
                json!({})
            }
            AgentOperation::SessionEnd { actor } => {
                json!({"released": self.end_actor_session(&actor, id)?})
            }
            AgentOperation::Status => {
                json!({"actors": self.contract_actors()?, "joined_actors": self.joined_actors()?, "leases": self.right_leases()?, "operations": self.actor_operations()?, "cursor": crate::CURSOR_COVERAGE})
            }
        };
        let mut reply = json!({"contract": "another.agent/1", "major": 1, "minor": 0, "request_id": request.request_id, "authority_now": self.now(), "reminder": reminder, "result": result});
        if inbox_read {
            bound_inbox_reply(&mut reply)?;
        }
        Ok(reply)
    }
}

fn bound_inbox_reply(reply: &mut Value) -> Result<()> {
    // Include the newline emitted by the private event transport. Keep the id
    // usable even if an older store has a message larger than today's send limit.
    const LIMIT: usize = 2 * 1024 * 1024;
    if serde_json::to_vec(reply)?.len() >= LIMIT {
        let message = &mut reply["result"]["message"];
        let id = message["message_id"].take();
        *message = json!({"message_id": id, "omitted": "response size limit"});
        if serde_json::to_vec(reply)?.len() >= LIMIT {
            return Err(Error::Invalid(
                "inbox metadata exceeds response limit".into(),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod compatibility_receipt_tests {
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::{Clock, RegisteredActor};

    #[test]
    fn inbox_wire_limit_counts_escaping_and_the_final_newline() {
        const LIMIT: usize = 2 * 1024 * 1024;
        let mut reply = json!({"result":{"message":{"message_id":"id","body":""}}});
        let capacity = LIMIT - serde_json::to_vec(&reply).unwrap().len() - 1;
        reply["result"]["message"]["body"] = Value::String("a".repeat(capacity));
        bound_inbox_reply(&mut reply).unwrap();
        assert_eq!(serde_json::to_vec(&reply).unwrap().len() + 1, LIMIT);

        // A newline needs two bytes on the wire in place of the last 'a'.
        let body = format!("{}\n", "a".repeat(capacity - 1));
        reply["result"]["message"]["body"] = Value::String(body);
        bound_inbox_reply(&mut reply).unwrap();
        assert_eq!(
            reply["result"]["message"],
            json!({"message_id":"id","omitted":"response size limit"})
        );
    }

    fn setup() -> (
        Store,
        RegisteredActor,
        RegisteredActor,
        std::sync::Arc<std::sync::atomic::AtomicI64>,
    ) {
        let (clock, now) = Clock::manual(1_800_000_000_000);
        let store = Store::open_in_memory(clock).unwrap();
        let participant = store.enroll_participant().unwrap();
        let sender = store
            .register_actor(&participant, "sender", "sender", None)
            .unwrap();
        let recipient = store
            .register_actor(&participant, "recipient", "recipient", None)
            .unwrap();
        (store, sender, recipient, now)
    }

    fn send_request(
        sender: &RegisteredActor,
        recipient: &RegisteredActor,
        request_id: &str,
    ) -> AgentEnvelope {
        AgentEnvelope {
            major: 1,
            minor: 0,
            request_id: request_id.into(),
            required_features: Vec::new(),
            presence: None,
            operation: AgentOperation::Compatibility {
                actor: sender.proof.clone(),
                action: CompatibilityAction::Send {
                    to: vec![recipient.actor.name.clone()],
                    subject: "receipt reliability".into(),
                    body: "one durable send".into(),
                    create_request: false,
                    due_in_seconds: None,
                },
            },
        }
    }

    fn assert_one_sent_message(store: &Store) {
        let (messages, sent_events): (i64, i64) = store
            .read(|conn| {
                Ok((
                    conn.query_row("SELECT count(*) FROM messages", [], |row| row.get(0))?,
                    conn.query_row(
                        "SELECT count(*) FROM events WHERE kind = 'message.sent'",
                        [],
                        |row| row.get(0),
                    )?,
                ))
            })
            .unwrap();
        assert_eq!(messages, 1, "message effect must occur exactly once");
        assert_eq!(sent_events, 1, "sent event must occur exactly once");
    }

    #[test]
    fn post_send_projection_failure_interrupts_the_same_request_immediately() {
        let (store, sender, recipient, now) = setup();
        let request = send_request(&sender, &recipient, "projection-failure");
        fail_next_compatibility_projection();

        assert!(matches!(
            store.agent_contract(request.clone()),
            Err(Error::Db(_))
        ));
        assert_one_sent_message(&store);
        for advance in [0, crate::actor_leases::PENDING_ORPHAN_MS + 1] {
            if advance > 0 {
                now.fetch_add(advance, Ordering::SeqCst);
            }
            match store.agent_contract(request.clone()) {
                Err(Error::Conflict(message)) => {
                    assert!(message.starts_with("INTERRUPTED"), "{message}");
                }
                other => panic!("expected interrupted receipt, got {other:?}"),
            }
            assert_one_sent_message(&store);
        }
    }

    #[test]
    fn failed_final_receipt_save_is_unknown_then_interrupted_without_resend() {
        let (store, sender, recipient, now) = setup();
        store
            .write(|tx| {
                tx.execute(
                    "CREATE TRIGGER fail_compatibility_receipt_settlement
                     BEFORE UPDATE ON contract_receipts
                     WHEN NEW.fingerprint NOT LIKE 'pending:%'
                     BEGIN SELECT RAISE(ABORT, 'injected receipt save failure'); END",
                    [],
                )?;
                Ok(())
            })
            .unwrap();
        let request = send_request(&sender, &recipient, "receipt-save-failure");

        assert!(matches!(
            store.agent_contract(request.clone()),
            Err(Error::Db(_))
        ));
        assert_one_sent_message(&store);
        store
            .write(|tx| {
                tx.execute("DROP TRIGGER fail_compatibility_receipt_settlement", [])?;
                Ok(())
            })
            .unwrap();
        match store.agent_contract(request.clone()) {
            Err(Error::Conflict(message)) => {
                assert!(message.starts_with("UNKNOWN_ACK"), "{message}")
            }
            other => panic!("expected unknown acknowledgement, got {other:?}"),
        }
        assert_one_sent_message(&store);

        now.fetch_add(crate::actor_leases::PENDING_ORPHAN_MS + 1, Ordering::SeqCst);
        match store.agent_contract(request) {
            Err(Error::Conflict(message)) => {
                assert!(message.starts_with("INTERRUPTED"), "{message}")
            }
            other => panic!("expected interrupted receipt, got {other:?}"),
        }
        assert_one_sent_message(&store);
    }
}
