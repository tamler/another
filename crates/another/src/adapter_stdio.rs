//! A bounded, process-scoped stdio adapter for harnesses without native hooks.
//!
//! One invocation owns one root actor. The actor proof stays in this process and is
//! never part of the NDJSON protocol. This is not child-process identity or an edit
//! guard for writes outside Another's operations.

use std::io::{BufRead, BufReader, BufWriter, Read, Write};

use another_core::{
    AgentOperation, CompatibilityAction, InboxQuery, LeaseRef, QueueFilter, QueueState,
    RegisteredActor, Store,
};
use anyhow::{anyhow, bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

const PROTOCOL: &str = "another.adapter-stdio/1";
const MAX_REQUEST_BYTES: usize = 64 * 1024;
const MAX_RESPONSE_BYTES: usize = 2 * 1024 * 1024;
const DEFAULT_INBOX_LIMIT: u32 = 20;
const MAX_INBOX_LIMIT: u32 = 100;
const DEFAULT_READY_LIMIT: u32 = 50;
const MAX_READY_LIMIT: u32 = 100;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    major: u32,
    minor: u32,
    request_id: String,
    operation: Operation,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Operation {
    Heartbeat {},
    Status {
        status: String,
    },
    Work {
        work: Option<String>,
    },
    Progress {},
    Inbox {
        limit: Option<u32>,
        unread_only: Option<bool>,
    },
    Ready {
        limit: Option<u32>,
    },
    Send {
        to: String,
        subject: String,
        body: String,
    },
    Acknowledge {
        message_id: String,
    },
    Next {
        ttl_seconds: Option<i64>,
    },
    Done {
        item: String,
        summary: String,
        commit: String,
        lease: ExactLeaseRef,
    },
    Renew {
        lease: ExactLeaseRef,
    },
    Release {
        lease: ExactLeaseRef,
    },
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ExactLeaseRef {
    lease_id: String,
    generation: i64,
}

impl From<ExactLeaseRef> for LeaseRef {
    fn from(value: ExactLeaseRef) -> Self {
        Self {
            lease_id: value.lease_id,
            generation: value.generation,
        }
    }
}

#[derive(Serialize)]
struct Response<'a> {
    protocol: &'static str,
    major: u32,
    minor: u32,
    request_id: Option<&'a str>,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<Value>,
}

pub(crate) struct Session {
    store: Store,
    actor: RegisteredActor,
    end_id: String,
}

impl Session {
    pub(crate) fn open(store: Store, label: &str) -> Result<Self> {
        if label.is_empty()
            || label.len() > 64
            || !label
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            bail!("label must be 1-64 ASCII letters, digits, '-', '_' or '.'");
        }
        let end_id = format!("stdio-{}", another_core::crypto::request_nonce()?);
        let actor = store.join_actor(label)?;
        Ok(Self {
            store,
            actor,
            end_id,
        })
    }

    pub(crate) fn identity(&self) -> Value {
        json!({
            "id": self.actor.actor.actor_id,
            "name": self.actor.actor.name,
        })
    }

    fn hello(&self) -> Value {
        json!({
            "protocol": PROTOCOL,
            "major": 1,
            "minor": 0,
            "actor": self.identity(),
            "scope": "one process root; child actors are not inferred",
            "capabilities": [
                "inbox",
                "acknowledge",
                "ready",
                "send",
                "heartbeat",
                "status",
                "work",
                "progress",
                "queue_next",
                "queue_done",
                "lease_renew",
                "lease_release",
            ],
            "ordering": {
                "inbox": "newest first",
                "ready": "queue priority and admission order",
            },
            "recipient": "exact local canonical address; closed contract actors are refused; messages are never forwarded to replacement sessions",
            "reads": "live snapshots; request_id is correlation only",
            "limits": {
                "request_bytes": MAX_REQUEST_BYTES,
                "response_bytes": MAX_RESPONSE_BYTES,
                "inbox_items": {"default": DEFAULT_INBOX_LIMIT, "maximum": MAX_INBOX_LIMIT},
                "ready_items": {"default": DEFAULT_READY_LIMIT, "maximum": MAX_READY_LIMIT},
                "write_request_ids": "durable actor-contract receipts",
                "oversize_read": "response_too_large; retry with a smaller inbox or ready limit; the actor stays connected",
            }
        })
    }

    fn validate(&self, request: &Request) -> std::result::Result<(), ProtocolFailure> {
        if request.major != 1 || request.minor != 0 {
            return Err(ProtocolFailure(
                "unsupported protocol version; expected 1.0",
            ));
        }
        if !valid_request_id(&request.request_id) {
            return Err(ProtocolFailure(
                "request_id must be 1-128 visible ASCII letters, digits, '-', '_', '.', or ':'",
            ));
        }
        Ok(())
    }

    pub(crate) fn execute(&self, request_id: &str, operation: Operation) -> Result<Value> {
        let actor = &self.actor.proof;
        match operation {
            Operation::Heartbeat {} => self.contract(
                request_id,
                AgentOperation::Heartbeat {
                    actor: actor.clone(),
                },
            ),
            Operation::Status { status } => self.contract(
                request_id,
                AgentOperation::SetStatus {
                    actor: actor.clone(),
                    status,
                },
            ),
            Operation::Work { work } => self.contract(
                request_id,
                AgentOperation::SetWork {
                    actor: actor.clone(),
                    work,
                },
            ),
            Operation::Progress {} => self.contract(
                request_id,
                AgentOperation::Progress {
                    actor: actor.clone(),
                },
            ),
            Operation::Inbox { limit, unread_only } => {
                let limit = bounded_limit(limit, DEFAULT_INBOX_LIMIT, MAX_INBOX_LIMIT)?;
                Ok(serde_json::to_value(self.store.actor_inbox(
                    actor,
                    InboxQuery {
                        limit,
                        unread_only: unread_only.unwrap_or(false),
                        ..Default::default()
                    },
                )?)?)
            }
            Operation::Ready { limit } => {
                let limit = bounded_limit(limit, DEFAULT_READY_LIMIT, MAX_READY_LIMIT)?;
                Ok(serde_json::to_value(self.store.queue_list(
                    QueueFilter {
                        state: Some(QueueState::Ready),
                        limit,
                        ..Default::default()
                    },
                )?)?)
            }
            Operation::Acknowledge { message_id } => {
                self.compatibility(request_id, CompatibilityAction::Acknowledge { message_id })
            }
            Operation::Send { to, subject, body } => {
                let target = self.store.agent(&to).map_err(|_| {
                    anyhow!("to must be an exact canonical actor name returned by stdio hello")
                })?;
                if target.address != to || target.node_id != self.store.node_id() {
                    bail!("to must be an exact canonical actor name returned by stdio hello");
                }
                if self
                    .store
                    .contract_actor_closed(&target.agent_id)?
                    .unwrap_or(false)
                {
                    bail!("destination actor is closed; start a new adapter process and use its current hello address");
                }
                self.compatibility(
                    request_id,
                    CompatibilityAction::Send {
                        to: vec![to],
                        subject,
                        body,
                        create_request: false,
                        due_in_seconds: None,
                    },
                )
            }
            Operation::Next { ttl_seconds } => {
                self.compatibility(request_id, CompatibilityAction::Next { ttl_seconds })
            }
            Operation::Done {
                item,
                summary,
                commit,
                lease,
            } => self.compatibility(
                request_id,
                CompatibilityAction::Done {
                    item,
                    summary,
                    commit,
                    lease: lease.into(),
                },
            ),
            Operation::Renew { lease } => self.contract(
                request_id,
                AgentOperation::Renew {
                    actor: actor.clone(),
                    lease: lease.into(),
                },
            ),
            Operation::Release { lease } => self.contract(
                request_id,
                AgentOperation::Release {
                    actor: actor.clone(),
                    lease: lease.into(),
                },
            ),
        }
    }

    fn compatibility(&self, request_id: &str, action: CompatibilityAction) -> Result<Value> {
        let keep_queue_lease = matches!(action, CompatibilityAction::Next { .. });
        let mut response = self.contract(
            request_id,
            AgentOperation::Compatibility {
                actor: self.actor.proof.clone(),
                action,
            },
        )?;
        compact_compatibility_response(&mut response, keep_queue_lease);
        Ok(response)
    }

    fn contract(&self, request_id: &str, operation: AgentOperation) -> Result<Value> {
        Ok(self.store.agent_contract(another_core::AgentEnvelope {
            major: 1,
            minor: 0,
            request_id: request_id.to_owned(),
            required_features: vec![],
            operation,
        })?)
    }

    pub(crate) fn close(&self) -> Result<()> {
        self.store
            .end_actor_session(&self.actor.proof, &self.end_id)?;
        Ok(())
    }
}

fn compact_compatibility_response(response: &mut Value, keep_queue_lease: bool) {
    let Some(payload) = response.get_mut("result").and_then(Value::as_object_mut) else {
        return;
    };
    let Some(projection) = payload.remove("projection") else {
        return;
    };
    let leases = match payload.remove("leases") {
        Some(Value::Array(leases)) => leases,
        _ => Vec::new(),
    };
    let selected_lease = if keep_queue_lease {
        projection
            .get("claimed")
            .and_then(|claimed| claimed.get("item_id"))
            .and_then(Value::as_str)
            .map(str::to_owned)
            .and_then(|subject_key| {
                leases.into_iter().find(|lease| {
                    lease.get("subject_kind").and_then(Value::as_str) == Some("queue")
                        && lease.get("subject_key").and_then(Value::as_str)
                            == Some(subject_key.as_str())
                })
            })
    } else {
        None
    };
    payload.insert("projection".into(), projection);
    payload.insert(
        "leases".into(),
        Value::Array(selected_lease.into_iter().collect()),
    );
}

#[derive(Debug)]
struct ProtocolFailure(&'static str);

pub(crate) fn valid_request_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
}

fn bounded_limit(value: Option<u32>, default: u32, maximum: u32) -> Result<u32> {
    let value = value.unwrap_or(default);
    if value == 0 || value > maximum {
        bail!("limit must be between 1 and {maximum}");
    }
    Ok(value)
}

/// Serve one process-scoped adapter. Every exit after registration closes its actor,
/// including EOF, malformed input, and a broken output pipe.
pub(crate) fn run(store: Store, label: &str) -> Result<()> {
    let session = Session::open(store, label)?;
    let result = serve(&session);
    let closed = session.close();
    result.and(closed)
}

fn serve(session: &Session) -> Result<()> {
    let stdout = std::io::stdout();
    let mut output = BufWriter::new(stdout.lock());
    write_json_line(&mut output, &session.hello())?;

    let stdin = std::io::stdin();
    let mut input = BufReader::new(stdin.lock());
    loop {
        let line = match read_bounded_line(&mut input) {
            Ok(Some(line)) => line,
            Ok(None) => return Ok(()),
            Err(_) => {
                write_error(
                    &mut output,
                    None,
                    "protocol_input_error",
                    "request exceeds the protocol input limit or is not newline terminated",
                )?;
                bail!("protocol input error");
            }
        };
        let request = match serde_json::from_slice::<Request>(&line) {
            Ok(request) => request,
            Err(_) => {
                write_error(
                    &mut output,
                    None,
                    "invalid_request",
                    "invalid NDJSON request",
                )?;
                bail!("invalid stdio request");
            }
        };
        let is_read = matches!(
            &request.operation,
            Operation::Inbox { .. } | Operation::Ready { .. }
        );
        if let Err(error) = session.validate(&request) {
            write_error(
                &mut output,
                Some(&request.request_id),
                "protocol_error",
                error.0,
            )?;
            return Err(anyhow!("{}", error.0));
        }
        match session.execute(&request.request_id, request.operation) {
            Ok(result) => match write_response(
                &mut output,
                Some(&request.request_id),
                true,
                Some(result),
                None,
            )? {
                ResponseWrite::Sent => {}
                ResponseWrite::TooLarge if is_read => write_error(
                    &mut output,
                    Some(&request.request_id),
                    "response_too_large",
                    "Retry the same read with a smaller limit. The actor session remains open.",
                )?,
                ResponseWrite::TooLarge => write_error(
                    &mut output,
                    Some(&request.request_id),
                    "response_too_large",
                    "The result may have committed. Retry the identical operation with this same request_id to retrieve its durable actor-contract receipt; do not start a new write.",
                )?,
            },
            Err(error) => {
                write_error(
                    &mut output,
                    Some(&request.request_id),
                    "request_refused",
                    &safe_error(&error),
                )?;
            }
        }
    }
}

fn safe_error(error: &anyhow::Error) -> String {
    let message = error.to_string();
    if message.len() > 512 {
        "request refused".into()
    } else {
        message
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponseWrite {
    Sent,
    TooLarge,
}

fn write_response(
    output: &mut impl Write,
    request_id: Option<&str>,
    ok: bool,
    result: Option<Value>,
    error: Option<Value>,
) -> Result<ResponseWrite> {
    let bytes = serde_json::to_vec(&Response {
        protocol: PROTOCOL,
        major: 1,
        minor: 0,
        request_id,
        ok,
        result,
        error,
    })?;
    if bytes.len().saturating_add(1) > MAX_RESPONSE_BYTES {
        return Ok(ResponseWrite::TooLarge);
    }
    output.write_all(&bytes)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(ResponseWrite::Sent)
}

fn write_json_line(output: &mut impl Write, value: &Value) -> Result<()> {
    let bytes = serde_json::to_vec(value)?;
    if bytes.len().saturating_add(1) > MAX_RESPONSE_BYTES {
        bail!("response exceeds the protocol output limit");
    }
    output.write_all(&bytes)?;
    output.write_all(b"\n")?;
    output.flush()?;
    Ok(())
}

fn write_error(
    output: &mut impl Write,
    request_id: Option<&str>,
    code: &str,
    message: &str,
) -> Result<()> {
    let error = json!({"code":code, "message":message});
    match write_response(output, request_id, false, None, Some(error))? {
        ResponseWrite::Sent => Ok(()),
        ResponseWrite::TooLarge => bail!("protocol error response exceeds output limit"),
    }
}

fn read_bounded_line(input: &mut impl BufRead) -> Result<Option<Vec<u8>>> {
    let mut limited = (&mut *input).take((MAX_REQUEST_BYTES + 1) as u64);
    let mut line = Vec::new();
    limited.read_until(b'\n', &mut line)?;
    if line.is_empty() {
        return Ok(None);
    }
    if line.len() > MAX_REQUEST_BYTES {
        return Err(anyhow!("request exceeds the protocol input limit"));
    }
    if !line.ends_with(b"\n") {
        return Err(anyhow!("request must be newline terminated"));
    }
    line.pop();
    if line.ends_with(b"\r") {
        line.pop();
    }
    Ok(Some(line))
}
