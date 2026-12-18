//! External subagent alerting (public beta): subscriptions, emitted facts, the outbox and
//! signed webhook delivery. Every secret here is a throwaway written by the test.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use another_core::alerts::*;
use another_core::*;
use serde_json::Value;

const T0: i64 = 1_800_000_000_000;
const SECRET: &str = "test-secret-0123456789abcdef";

/// One POST as the fake endpoint saw it: URL, headers and body.
type Sent = (String, Vec<(String, String)>, Vec<u8>);

/// A webhook endpoint that answers from a script and records what it was sent.
#[derive(Default)]
struct FakeSender {
    answers: RefCell<VecDeque<PostOutcome>>,
    sent: RefCell<Vec<Sent>>,
    wakes: RefCell<Vec<(String, String)>>,
    wake_answers: RefCell<VecDeque<Tri>>,
}

impl FakeSender {
    fn answering(answers: &[PostOutcome]) -> FakeSender {
        FakeSender {
            answers: RefCell::new(answers.iter().cloned().collect()),
            ..Default::default()
        }
    }

    fn bodies(&self) -> Vec<Value> {
        self.sent
            .borrow()
            .iter()
            .map(|(_, _, b)| serde_json::from_slice(b).unwrap())
            .collect()
    }
}

impl WebhookSender for FakeSender {
    fn wake(&self, _store: &Store, agent: &str, line: &str) -> Tri {
        self.wakes.borrow_mut().push((agent.into(), line.into()));
        self.wake_answers
            .borrow_mut()
            .pop_front()
            .unwrap_or(Tri::Yes)
    }

    fn post(
        &self,
        url: &str,
        headers: &[(&str, String)],
        body: &[u8],
        _timeout: Duration,
    ) -> PostOutcome {
        self.sent.borrow_mut().push((
            url.to_string(),
            headers
                .iter()
                .map(|(k, v)| (k.to_string(), v.clone()))
                .collect(),
            body.to_vec(),
        ));
        self.answers
            .borrow_mut()
            .pop_front()
            .unwrap_or(PostOutcome::Status(200))
    }
}

#[test]
fn native_channels_deliver_once_and_retry_a_down_wake_target() {
    let fx = Fx::new();
    let actor = fx.store.join_actor("alerts").unwrap();
    let sender = FakeSender::default();
    sender.wake_answers.borrow_mut().push_back(Tri::No);
    fx.pass(&sender);
    for label in ["native", "overlap"] {
        fx.store
            .subscribe_with_statuses(
                &fx.home,
                &SubscribeCaller::Owner,
                NewSubscription {
                    label: label.into(),
                    subscriber: Some(actor.actor.name.clone()),
                    events: vec!["queue.done".into()],
                    scopes: vec!["queue:M12".into()],
                    channels: vec![
                        AlertChannel::Inbox,
                        AlertChannel::Hook,
                        AlertChannel::Wake,
                        AlertChannel::Mcp,
                        AlertChannel::Hook,
                    ],
                },
                [(
                    "queue.done".into(),
                    vec!["completed".into(), "completed".into()],
                )]
                .into(),
            )
            .unwrap();
    }
    let diagnostic = Dispatcher {
        home: &fx.home,
        sender: &sender,
        policy: RetryPolicy::default(),
        jitter: &|| 0.0,
    };
    assert!(matches!(
        diagnostic.test(&fx.store, "native"),
        Err(Error::Invalid(_))
    ));
    assert!(sender.wakes.borrow().is_empty());
    let rejected = fx.propose("ann", "M12");
    fx.store
        .queue_reject(&QueueCaller::Owner, &rejected.label, "duplicate")
        .unwrap();
    let complete = |scope| {
        let item = fx.propose("ann", scope);
        fx.store
            .queue_admit(&QueueCaller::Owner, &item.label, AdmitItem::default())
            .unwrap();
        let claim = fx.store.queue_next("ann").unwrap().claimed.unwrap();
        fx.store
            .queue_done(
                "ann",
                &claim.label,
                DoneItem {
                    summary: "fixed".into(),
                    pointer_kind: PointerKind::Commit,
                    pointer: "abc1234".into(),
                },
            )
            .unwrap()
    };
    complete("M10");
    let item = complete("M12");
    let first = fx.pass(&sender);
    assert_eq!((first.queued, first.delivered, first.retried), (4, 3, 1));

    let inbox = fx
        .store
        .actor_inbox(&actor.proof, InboxQuery::default())
        .unwrap();
    assert_eq!(inbox.messages.len(), 1);
    let body: Value = serde_json::from_str(&inbox.messages[0].message.body).unwrap();
    assert_eq!(body["item"], item.label);
    assert_eq!(body["status"], "completed");
    fx.store
        .change_subscription(
            &fx.home,
            &SubscribeCaller::Owner,
            "native",
            SubscriptionChange::Pause,
        )
        .unwrap();
    let fallback = find_subscription(&fx.home, "overlap").unwrap();
    assert_eq!(fallback.statuses["queue.done"], ["completed"]);
    let mut expected = body;
    expected["subscription"] = serde_json::json!(fallback.id);
    for channel in [AlertChannel::Hook, AlertChannel::Mcp] {
        let batch = fx
            .store
            .take_actor_alerts(&fx.home, &actor.proof, &channel)
            .unwrap();
        assert_eq!(batch, vec![expected.clone()]);
        assert!(fx
            .store
            .take_actor_alerts(&fx.home, &actor.proof, &channel)
            .unwrap()
            .is_empty());
    }
    fx.advance(6000);
    let resumed = FakeSender::default();
    assert_eq!(fx.pass(&resumed).delivered, 1);
    assert_eq!(fx.pass(&resumed).delivered, 0);
    assert!(fx
        .alerts()
        .log(Some(&fallback.id), 10)
        .unwrap()
        .iter()
        .any(|line| line.channel == "wake" && line.outcome == "delivered"));
    let wakes = resumed.wakes.borrow();
    assert_eq!(wakes.len(), 1);
    assert_eq!(wakes[0].0, actor.actor.name);
    assert!(wakes[0].1.contains(&item.label));
    assert!(sender.sent.borrow().is_empty());
}

#[test]
fn joined_subscription_requires_the_current_private_actor() {
    let fx = Fx::new();
    let actor = fx.store.join_actor("subscriber").unwrap();
    let input = || NewSubscription {
        label: "self".into(),
        subscriber: None,
        events: vec!["agent.done".into()],
        scopes: Vec::new(),
        channels: vec![AlertChannel::Mcp],
    };
    assert!(matches!(
        fx.store.subscribe(
            &fx.home,
            &SubscribeCaller::Agent(actor.actor.name.clone()),
            input()
        ),
        Err(Error::Forbidden(_))
    ));
    let sub = fx
        .store
        .subscribe(&fx.home, &SubscribeCaller::Actor(&actor.proof), input())
        .unwrap();
    assert_eq!(sub.scopes, vec![format!("agent:{}", actor.actor.name)]);
    assert!(sub.wants(&AlertEvent {
        event: "agent.done".into(),
        agent: Some(actor.actor.name.clone()),
        ts_ms: T0,
        ..Default::default()
    }));
    assert!(!sub.wants(&AlertEvent {
        event: "agent.done".into(),
        agent: Some(format!("{}@other", actor.actor.name)),
        ts_ms: T0,
        ..Default::default()
    }));
    fx.store
        .end_actor_session(&actor.proof, "end-alert-fixture")
        .unwrap();
    assert!(matches!(
        fx.store
            .take_actor_alerts(&fx.home, &actor.proof, &AlertChannel::Mcp),
        Err(Error::Forbidden(_))
    ));
}

struct Fx {
    _dir: tempfile::TempDir,
    home: PathBuf,
    store: Store,
    clock: Arc<AtomicI64>,
    secret: PathBuf,
}

impl Fx {
    fn new() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let (clock, handle) = Clock::manual(T0);
        let store = Store::open_with_clock(&home, clock)
            .unwrap()
            .unguarded_repair();
        let project = dir.path().join("shop");
        std::fs::create_dir_all(&project).unwrap();
        for name in ["ann", "bob"] {
            store
                .register_agent(RegisterAgent {
                    name: name.into(),
                    program: Program::Claude,
                    project: Some(project.to_string_lossy().into_owned()),
                    model: None,
                    description: None,
                })
                .unwrap();
        }
        let secret = dir.path().join("hook.secret");
        write_secret(&secret, SECRET, 0o600);
        Fx {
            _dir: dir,
            home,
            store,
            clock: handle,
            secret,
        }
    }

    fn advance(&self, ms: i64) {
        self.clock.fetch_add(ms, Ordering::SeqCst);
    }

    fn webhook(&self) -> AlertChannel {
        AlertChannel::Webhook {
            url: "https://hooks.example.test/another".into(),
            secret_file: self.secret.clone(),
        }
    }

    fn owner_sub(&self, label: &str, events: &[&str], scopes: &[&str]) -> Subscription {
        self.store
            .subscribe(
                &self.home,
                &SubscribeCaller::Owner,
                NewSubscription {
                    label: label.into(),
                    subscriber: Some("fleshapron".into()),
                    events: events.iter().map(|s| s.to_string()).collect(),
                    scopes: scopes.iter().map(|s| s.to_string()).collect(),
                    channels: vec![self.webhook()],
                },
            )
            .unwrap()
    }

    fn pass(&self, sender: &FakeSender) -> PassReport {
        self.pass_with(sender, 0.0)
    }

    fn pass_with(&self, sender: &FakeSender, jitter: f64) -> PassReport {
        let jitter = move || jitter;
        Dispatcher {
            home: &self.home,
            sender,
            policy: RetryPolicy::default(),
            jitter: &jitter,
        }
        .pass(&self.store)
        .unwrap()
    }

    fn pass_with_sender(&self, sender: &dyn WebhookSender) -> PassReport {
        let jitter = || 0.0;
        Dispatcher {
            home: &self.home,
            sender,
            policy: RetryPolicy::default(),
            jitter: &jitter,
        }
        .pass(&self.store)
        .unwrap()
    }

    fn propose(&self, who: &str, scope: &str) -> QueueItem {
        self.store
            .queue_propose(
                &QueueCaller::Agent {
                    agent: who.into(),
                    admit_key: None,
                },
                ProposeItem {
                    title: "Fix it".into(),
                    scope: Some(scope.into()),
                    done_when: Some("tests pass".into()),
                    ..Default::default()
                },
            )
            .unwrap()
    }

    fn events(&self, kind: &str) -> Vec<Event> {
        self.store
            .events(10_000)
            .unwrap()
            .into_iter()
            .filter(|e| e.kind == kind)
            .collect()
    }

    fn alerts(&self) -> AlertStore {
        AlertStore::open(&self.home).unwrap()
    }
}

fn write_secret(path: &Path, text: &str, mode: u32) {
    std::fs::write(path, format!("{text}\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    #[cfg(not(unix))]
    let _ = mode;
}

fn header<'a>(headers: &'a [(String, String)], name: &str) -> &'a str {
    headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
        .unwrap_or_default()
}

#[test]
fn signature_matches_a_known_vector() {
    // printf '%s' '{"event":"lane.done","lane":"lane-a"}' | openssl dgst -sha256 -hmac 'test-secret-0123456789abcdef'
    assert_eq!(
        signature_header(
            SECRET.as_bytes(),
            br#"{"event":"lane.done","lane":"lane-a"}"#
        ),
        "sha256=f01b8dd1171f3c3c20b03788e12ae101864c7e35520b92729d22a65a5d8a5ba3"
    );
}

#[test]
fn a_delivery_is_signed_over_the_exact_body_with_every_field() {
    let fx = Fx::new();
    let sub = fx.owner_sub("ci", &["queue.proposed"], &["queue:M7"]);
    fx.pass(&FakeSender::default()); // starts the cursor at the end of the log
    let item = fx.propose("ann", "M7");
    let sender = FakeSender::default();
    let report = fx.pass(&sender);
    assert_eq!((report.queued, report.delivered), (1, 1), "{report:?}");
    let sent = sender.sent.borrow();
    let (url, headers, body) = &sent[0];
    assert_eq!(url, "https://hooks.example.test/another");
    assert_eq!(header(headers, "content-type"), "application/json");
    assert_eq!(
        header(headers, "x-hub-signature-256"),
        signature_header(SECRET.as_bytes(), body)
    );
    let v: Value = serde_json::from_slice(body).unwrap();
    for key in [
        "event",
        "lane",
        "pane",
        "pr",
        "head_sha",
        "status",
        "receipt_path",
        "ts",
        "subscription",
        "event_id",
    ] {
        assert!(v.get(key).is_some(), "missing {key} in {v}");
    }
    assert_eq!(v["event"], "queue.proposed");
    assert_eq!(v["subscription"], sub.id.as_str());
    assert_eq!(v["item"], item.label.as_str());
    assert_eq!(v["scope"], "M7");
    assert_eq!(v["pr"], Value::Null);
    assert!(v["agent"].as_str().unwrap().starts_with("ann"));
    // No body, title or secret of the item travels.
    let text = String::from_utf8_lossy(body);
    assert!(!text.contains("Fix it") && !text.contains(SECRET), "{text}");
}

#[test]
fn fleshapron_gets_decisions_and_failures_but_only_the_job_owner_gets_completion() {
    let fx = Fx::new();
    let worker = fx.store.join_actor("worker").unwrap();
    let coordinator = fx.store.join_actor("fleshapron").unwrap();
    let owner = fx.store.join_actor("build-bot").unwrap();
    let subscribe = |label: &str, subscriber: &str, event: &str, scope: &str| {
        fx.store
            .subscribe(
                &fx.home,
                &SubscribeCaller::Owner,
                NewSubscription {
                    label: label.into(),
                    subscriber: Some(subscriber.into()),
                    events: vec![event.into()],
                    scopes: vec![scope.into()],
                    channels: vec![AlertChannel::Inbox],
                },
            )
            .unwrap();
    };
    subscribe(
        "questions",
        &coordinator.actor.name,
        "decision.requested",
        &format!("agent:{}", coordinator.actor.name),
    );
    subscribe("failures", &coordinator.actor.name, "lane.failed", "all");
    subscribe("builds", &owner.actor.name, "lane.done", "agent:build-42@");
    let sender = FakeSender::default();
    fx.pass(&sender);
    fx.store
        .set_actor_work(&worker.proof, Some("Build"))
        .unwrap();
    fx.store.actor_progress(&worker.proof).unwrap();
    fx.store.set_actor_status(&worker.proof, "Halfway").unwrap();
    let emit = |event: &str, lane: &str| {
        fx.store
            .emit_external(
                &fx.home,
                &EmitCaller::Owner,
                event,
                ExternalFact {
                    lane: Some(lane.into()),
                    ..Default::default()
                },
            )
            .unwrap();
    };
    emit("lane.blocked", "build-42");
    emit("lane.done", "build-43");
    assert_eq!(fx.pass(&sender).delivered, 0);

    let request = fx
        .store
        .ask_decision(
            &worker.proof,
            &coordinator.actor.name,
            "Which target?",
            None,
            None,
        )
        .unwrap();
    emit("lane.failed", "build-41");
    emit("lane.done", "build-42");
    assert_eq!(fx.pass(&sender).delivered, 3);
    assert_eq!(fx.pass(&sender).delivered, 0);
    let inbox = |proof: &ActorProof| {
        fx.store
            .actor_inbox(proof, InboxQuery::default())
            .unwrap()
            .messages
    };
    let alerts = |proof: &ActorProof| {
        inbox(proof)
            .into_iter()
            .filter(|m| m.message.request_id.is_none())
            .map(|m| serde_json::from_str::<Value>(&m.message.body).unwrap())
            .collect::<Vec<_>>()
    };
    let received = alerts(&coordinator.proof);
    assert_eq!(received.len(), 2);
    assert!(received
        .iter()
        .any(|a| a["event"] == "decision.requested" && a["item"] == request.request_id));
    assert!(received
        .iter()
        .any(|a| a["event"] == "lane.failed" && a["lane"] == "build-41"));
    let done = alerts(&owner.proof);
    assert_eq!(done.len(), 1);
    assert_eq!(done[0]["event"], "lane.done");
    assert_eq!(done[0]["lane"], "build-42");
    assert!(inbox(&worker.proof).is_empty());
    assert!(sender.wakes.borrow().is_empty());
}

#[test]
fn owner_request_and_timeout_alert_reach_both_scopes_once() {
    let fx = Fx::new();
    let worker = fx.store.join_actor("worker").unwrap();
    fx.owner_sub("owner-request", &["decision.requested"], &["agent:owner"]);
    let owner_timeout = fx.owner_sub("owner-timeout", &["decision.timed_out"], &["agent:owner"]);
    let worker_timeout = fx.owner_sub("worker-timeout", &["decision.timed_out"], &["agent:worker"]);
    let sender = FakeSender::default();
    fx.pass(&sender);

    let request = fx
        .store
        .ask_decision(
            &worker.proof,
            "owner",
            "Approve this change?",
            Some("hold"),
            Some(1),
        )
        .unwrap();
    fx.pass(&sender);
    fx.advance(1_000);
    fx.pass(&sender);
    fx.pass(&sender);

    let bodies = sender.bodies();
    assert_eq!(bodies.len(), 3, "{bodies:?}");
    let requested = bodies
        .iter()
        .filter(|b| b["event"] == "decision.requested")
        .collect::<Vec<_>>();
    assert_eq!(requested.len(), 1);
    assert_eq!(requested[0]["agent"], "owner");
    assert!(requested[0].get("worker").is_none());
    let timed_out = bodies
        .iter()
        .filter(|b| b["event"] == "decision.timed_out")
        .collect::<Vec<_>>();
    assert_eq!(timed_out.len(), 2);
    assert!(timed_out.iter().all(|b| b["status"] == "timed_out"));
    assert!(timed_out.iter().all(|b| b["item"] == request.request_id));
    assert!(timed_out
        .iter()
        .any(|b| b["subscription"] == owner_timeout.id));
    assert!(timed_out
        .iter()
        .any(|b| b["subscription"] == worker_timeout.id));
    assert!(timed_out
        .iter()
        .all(|b| b["agent"] == "owner" && b["worker"] == worker.actor.name));
    assert_eq!(fx.store.expire_decisions().unwrap(), 0);
}

#[test]
fn decision_answer_alert_reaches_worker_and_rejects_other_or_late_answers() {
    let fx = Fx::new();
    let worker = fx.store.join_actor("worker").unwrap();
    let owner_bot = fx.store.join_actor("owner-bot").unwrap();
    let other = fx.store.join_actor("other").unwrap();
    fx.owner_sub("worker-answer", &["decision.answered"], &["agent:worker"]);
    let sender = FakeSender::default();
    fx.pass(&sender);

    let request = fx
        .store
        .ask_decision(
            &worker.proof,
            &owner_bot.actor.name,
            "Proceed?",
            Some("pause"),
            Some(60),
        )
        .unwrap();
    fx.pass(&sender);
    assert!(fx
        .store
        .answer_decision(Some(&other.proof), &request.request_id, "yes")
        .is_err());
    fx.store
        .answer_decision(Some(&owner_bot.proof), &request.request_id, "yes")
        .unwrap();
    assert!(fx
        .store
        .answer_decision(Some(&owner_bot.proof), &request.request_id, "again")
        .is_err());
    fx.pass(&sender);
    fx.pass(&sender);

    let bodies = sender.bodies();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert_eq!(bodies[0]["event"], "decision.answered");
    assert_eq!(bodies[0]["status"], "answered");
    assert_eq!(bodies[0]["agent"], worker.actor.name);
    assert_eq!(bodies[0]["item"], request.request_id);
    assert_eq!(
        fx.store
            .actor_inbox(&worker.proof, InboxQuery::default())
            .unwrap()
            .messages
            .len(),
        1
    );
}

#[test]
fn alerts_status_filters_select_only_actionable_events() {
    let fx = Fx::new();
    let legacy = fx.owner_sub(
        "quiet",
        &[
            "queue.done",
            "agent.stale",
            "agent.hung",
            "agent.blocked",
            "decision.requested",
            "decision.answered",
            "decision.timed_out",
            "lane.failed",
        ],
        &["project:shop"],
    );
    let mut config = serde_json::to_value(&legacy).unwrap();
    assert!(config.get("statuses").is_none());
    config["statuses"] = serde_json::json!({
        "queue.done": ["completed"],
        "agent.stale": ["raised"],
        "agent.hung": ["raised"],
        "decision.requested": ["requested"],
        "decision.answered": ["answered"],
        "decision.timed_out": ["timed_out"],
        "lane.failed": ["failed"]
    });
    let mut sub: Subscription = serde_json::from_value(config).unwrap();
    sub.validate().unwrap();
    for (event, values) in [
        ("queue.done", vec![]),
        ("queue.done", vec!["completed", "raised"]),
        ("agent.hung", vec!["typo"]),
        ("decision.requested", vec!["answered"]),
        ("decision.timed_out", vec![]),
        ("queue.released", vec!["handoff"]),
        ("lane.failed", vec!["Bad"]),
        ("alert.test", vec!["test"]),
    ] {
        let mut invalid = sub.clone();
        invalid
            .statuses
            .insert(event.into(), values.into_iter().map(String::from).collect());
        assert!(invalid.validate().is_err(), "{event}");
    }
    let stream = [
        ("queue.admitted", None),
        ("queue.claimed", None),
        ("queue.done", Some("completed")),
        ("queue.done", Some("rejected")),
        ("queue.done", None),
        ("queue.done", Some("future")),
        ("agent.stale", Some("raised")),
        ("agent.stale", Some("cleared")),
        ("agent.stale", Some("ended")),
        ("agent.hung", Some("raised")),
        ("agent.hung", Some("cleared")),
        ("agent.blocked", Some("blocked")),
        ("decision.requested", Some("requested")),
        ("decision.requested", Some("answered")),
        ("decision.requested", None),
        ("decision.answered", Some("answered")),
        ("decision.answered", Some("requested")),
        ("decision.timed_out", Some("timed_out")),
        ("decision.timed_out", None),
        ("lane.failed", Some("failed")),
        ("lane.failed", Some("blocked")),
        ("alert.test", Some("test")),
    ];
    let selected = |s: &Subscription, project: &str| {
        stream
            .iter()
            .enumerate()
            .filter_map(|(i, &(event, status))| {
                s.wants(&AlertEvent {
                    event: event.into(),
                    project: Some(project.into()),
                    status: status.map(String::from),
                    ts_ms: T0 + 1000,
                    ..Default::default()
                })
                .then_some(i)
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(selected(&legacy, "shop"), (2..21).collect::<Vec<_>>());
    assert_eq!(selected(&sub, "shop"), [2, 6, 9, 11, 12, 15, 17, 19]);
    assert!(selected(&sub, "elsewhere").is_empty());
    sub.paused = true;
    assert!(selected(&sub, "shop").is_empty());
}

#[test]
fn only_the_subscribed_types_and_scopes_are_delivered() {
    let fx = Fx::new();
    fx.owner_sub("proposals", &["queue.proposed"], &["queue:M7"]);
    fx.pass(&FakeSender::default());
    let item = fx.propose("ann", "M7");
    fx.propose("ann", "M9"); // another scope
    fx.store
        .queue_admit(&QueueCaller::Owner, &item.label, AdmitItem::default())
        .unwrap(); // another type
    let sender = FakeSender::default();
    fx.pass(&sender);
    let bodies = sender.bodies();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert_eq!(bodies[0]["event"], "queue.proposed");
    assert_eq!(bodies[0]["scope"], "M7");
}

#[test]
fn turning_alerting_on_does_not_replay_history_and_new_subscriptions_start_now() {
    let fx = Fx::new();
    fx.propose("ann", "M7");
    fx.owner_sub("late", &["queue.proposed"], &["all"]);
    let sender = FakeSender::default();
    fx.pass(&sender);
    assert!(sender.sent.borrow().is_empty());
}

#[test]
fn an_event_is_delivered_once_per_subscription() {
    let fx = Fx::new();
    // Two scopes that both match the same event.
    fx.owner_sub("twice", &["queue.proposed"], &["queue:M7", "agent:ann"]);
    fx.pass(&FakeSender::default());
    fx.propose("ann", "M7");
    let sender = FakeSender::default();
    fx.pass(&sender);
    fx.pass(&sender);
    assert_eq!(sender.sent.borrow().len(), 1);
    // Re-reading the log from the start queues nothing new: (subscription, event) is unique.
    let alerts = fx.alerts();
    let row = &alerts.outbox(10).unwrap()[0];
    let ev = AlertEvent {
        event: row.event.clone(),
        event_id: row.event_id.clone(),
        ..Default::default()
    };
    assert!(!alerts
        .enqueue(&row.sub_id, &ev, "webhook", b"{}", T0)
        .unwrap());
}

#[test]
fn an_agent_may_subscribe_only_to_what_it_may_read() {
    let fx = Fx::new();
    let ann = fx.store.agent("ann").unwrap();
    let project = ann.project.clone().unwrap();
    let try_sub = |scopes: &[&str]| {
        fx.store.subscribe(
            &fx.home,
            &SubscribeCaller::Agent("ann".into()),
            NewSubscription {
                label: format!("s{}", scopes.join("").len()),
                subscriber: None,
                events: vec!["agent.done".into()],
                scopes: scopes.iter().map(|s| s.to_string()).collect(),
                channels: vec![fx.webhook()],
            },
        )
    };
    for refused in [
        vec!["all"],
        vec!["agent:bob"],
        vec!["project:elsewhere"],
        vec![&*format!("agent:{}", ann.address), "agent:bob"],
    ] {
        let err = try_sub(&refused).unwrap_err();
        assert!(matches!(err, Error::Forbidden(_)), "{refused:?}: {err}");
    }
    assert!(alerts::load_subscriptions(&fx.home).unwrap().is_empty());
    let own = try_sub(&[]).unwrap();
    assert_eq!(own.scopes, vec![format!("agent:{}", ann.address)]);
    assert_eq!(own.created_by, ann.address);
    assert_eq!(own.subscriber, ann.address);
    fx.store
        .subscribe(
            &fx.home,
            &SubscribeCaller::Agent("ann".into()),
            NewSubscription {
                label: "mine".into(),
                subscriber: None,
                events: vec!["queue.done".into()],
                scopes: vec![
                    format!("project:{project}"),
                    "queue:M7".into(),
                    "pr:tamler/another#1".into(),
                ],
                channels: vec![fx.webhook()],
            },
        )
        .unwrap();
    // Another agent cannot remove or pause ann's subscription; the owner can.
    let err = fx
        .store
        .change_subscription(
            &fx.home,
            &SubscribeCaller::Agent("bob".into()),
            "mine",
            SubscriptionChange::Remove,
        )
        .unwrap_err();
    assert!(matches!(err, Error::Forbidden(_)), "{err}");
    fx.store
        .change_subscription(
            &fx.home,
            &SubscribeCaller::Owner,
            "mine",
            SubscriptionChange::Remove,
        )
        .unwrap();
}

#[test]
fn owner_scope_matches_only_the_literal_owner_address() {
    let fx = Fx::new();
    let sub = fx.owner_sub("owner-decision", &["decision.requested"], &["agent:owner"]);
    assert!(sub.wants(&AlertEvent {
        event: "decision.requested".into(),
        ts_ms: fx.store.now(),
        agent: Some("owner".into()),
        ..Default::default()
    }));
    assert!(!sub.wants(&AlertEvent {
        event: "decision.requested".into(),
        ts_ms: fx.store.now(),
        agent: Some("owner@project".into()),
        ..Default::default()
    }));
}

#[test]
fn bad_subscriptions_are_refused_before_anything_is_saved() {
    let fx = Fx::new();
    let base = NewSubscription {
        label: "x".into(),
        subscriber: None,
        events: vec!["queue.done".into()],
        scopes: vec!["all".into()],
        channels: vec![fx.webhook()],
    };
    let sub = |f: &dyn Fn(&mut NewSubscription)| {
        let mut input = base.clone();
        f(&mut input);
        fx.store.subscribe(&fx.home, &SubscribeCaller::Owner, input)
    };
    let webhook = |url: &str| AlertChannel::Webhook {
        url: url.into(),
        secret_file: fx.secret.clone(),
    };
    for (what, result) in [
        (
            "unknown type",
            sub(&|i| i.events = vec!["queue.exploded".into()]),
        ),
        ("test type", sub(&|i| i.events = vec!["alert.test".into()])),
        ("bad scope", sub(&|i| i.scopes = vec!["galaxy:7".into()])),
        ("no scope", sub(&|i| i.scopes = vec![])),
        (
            "http",
            sub(&|i| i.channels = vec![webhook("http://example.test/h")]),
        ),
        (
            "userinfo",
            sub(&|i| i.channels = vec![webhook("https://u:p@example.test/h")]),
        ),
        (
            "ftp",
            sub(&|i| i.channels = vec![webhook("ftp://example.test/h")]),
        ),
        ("bad label", sub(&|i| i.label = "has space".into())),
        (
            "relative secret",
            sub(&|i| {
                i.channels = vec![AlertChannel::Webhook {
                    url: "https://example.test/h".into(),
                    secret_file: "hook.secret".into(),
                }]
            }),
        ),
    ] {
        assert!(result.is_err(), "{what} was accepted");
    }
    assert!(alerts::load_subscriptions(&fx.home).unwrap().is_empty());
    // Plain http to loopback is allowed, for a local subscriber.
    sub(&|i| i.channels = vec![webhook("http://127.0.0.1:9/h")]).unwrap();
    let dup = sub(&|i| i.channels = vec![webhook("http://[::1]:9/h")]).unwrap_err();
    assert!(matches!(dup, Error::Conflict(_)), "{dup}");
}

#[cfg(unix)]
#[test]
fn a_secret_file_others_can_read_is_refused_and_never_quoted() {
    let fx = Fx::new();
    write_secret(&fx.secret, SECRET, 0o644);
    let err = fx
        .store
        .subscribe(
            &fx.home,
            &SubscribeCaller::Owner,
            NewSubscription {
                label: "loose".into(),
                subscriber: None,
                events: vec!["queue.done".into()],
                scopes: vec!["all".into()],
                channels: vec![fx.webhook()],
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::Forbidden(_)), "{err}");
    assert!(err.to_string().contains("644") && !err.to_string().contains(SECRET));

    // Loosened after subscribing: the delivery fails and is retried, the secret unread,
    // and doctor's inspection names the file.
    write_secret(&fx.secret, SECRET, 0o600);
    fx.owner_sub("later", &["queue.proposed"], &["all"]);
    fx.pass(&FakeSender::default());
    write_secret(&fx.secret, SECRET, 0o640);
    fx.propose("ann", "M7");
    let sender = FakeSender::default();
    let report = fx.pass(&sender);
    assert_eq!((report.retried, report.delivered), (1, 0), "{report:?}");
    assert!(sender.sent.borrow().is_empty());
    let found = alerts::inspect(&fx.home, T0).unwrap();
    assert_eq!(found.secret_problems.len(), 1, "{found:?}");
    assert_eq!(found.secret_problems[0].0, "later");
    let out = format!("{found:?}");
    assert!(!out.contains(SECRET));
}

#[test]
fn failures_back_off_exponentially_with_a_cap_then_fail_once_as_an_event() {
    let policy = RetryPolicy::default();
    assert_eq!(policy.backoff(1, 1.0), 5_000);
    assert_eq!(policy.backoff(1, 0.0), 2_500);
    assert_eq!(policy.backoff(2, 1.0), 10_000);
    assert_eq!(policy.backoff(7, 1.0), 300_000);
    assert_eq!(policy.backoff(30, 1.0), 300_000, "capped at five minutes");
    let jittered = policy.backoff(3, 0.5);
    assert!((10_000..=20_000).contains(&jittered), "{jittered}");

    let fx = Fx::new();
    fx.owner_sub("down", &["queue.proposed"], &["all"]);
    fx.pass(&FakeSender::default());
    fx.propose("ann", "M7");
    let sender = FakeSender::answering(&vec![PostOutcome::Status(503); 20]);
    let mut waits = Vec::new();
    for _ in 0..policy.max_attempts {
        let report = fx.pass_with(&sender, 1.0);
        let pending = fx.alerts().outbox(1).unwrap().remove(0);
        if report.failed == 1 {
            assert_eq!(pending.state, "failed");
            break;
        }
        assert_eq!(report.retried, 1, "{report:?}");
        let next = another_core::parse_ts(&pending.next_at).unwrap();
        let now = fx.store.now();
        waits.push(next - now);
        // Not due yet: a pass now sends nothing.
        let before = sender.sent.borrow().len();
        fx.pass(&sender);
        assert_eq!(sender.sent.borrow().len(), before);
        fx.advance(next - now);
    }
    assert_eq!(
        waits,
        vec![5_000, 10_000, 20_000, 40_000, 80_000, 160_000, 300_000]
    );
    assert_eq!(sender.sent.borrow().len() as i64, policy.max_attempts);
    let failed = fx.events(DELIVERY_FAILED_KIND);
    assert_eq!(failed.len(), 1);
    assert_eq!(failed[0].payload["http_status"], 503);
    assert_eq!(failed[0].payload["label"], "down");
    // Nothing more is tried.
    fx.advance(3_600_000);
    fx.pass(&sender);
    assert_eq!(sender.sent.borrow().len() as i64, policy.max_attempts);
    let log = fx.alerts().log(None, 100).unwrap();
    assert_eq!(log.len() as i64, policy.max_attempts);
    assert_eq!(log[0].outcome, "failed");
    assert_eq!(log[0].http_status, Some(503));
}

#[test]
fn a_redirect_is_refused_and_not_retried() {
    let fx = Fx::new();
    fx.owner_sub("moved", &["queue.proposed"], &["all"]);
    fx.pass(&FakeSender::default());
    fx.propose("ann", "M7");
    let sender = FakeSender::answering(&[PostOutcome::Status(302)]);
    let report = fx.pass(&sender);
    assert_eq!(report.failed, 1, "{report:?}");
    let row = fx.alerts().outbox(1).unwrap().remove(0);
    assert_eq!(row.state, "failed");
    assert!(row.last_error.unwrap().contains("redirect"));
    assert_eq!(fx.events(DELIVERY_FAILED_KIND).len(), 1);
}

#[test]
fn a_client_error_is_not_retried_but_a_timeout_is() {
    let fx = Fx::new();
    fx.owner_sub("c", &["queue.proposed"], &["all"]);
    fx.pass(&FakeSender::default());
    fx.propose("ann", "M7");
    fx.propose("ann", "M8");
    let sender = FakeSender::answering(&[
        PostOutcome::Status(401),
        PostOutcome::Error("timed out".into()),
    ]);
    let report = fx.pass(&sender);
    assert_eq!((report.failed, report.retried), (1, 1), "{report:?}");
}

#[test]
fn the_outbox_survives_a_restart() {
    let fx = Fx::new();
    fx.owner_sub("durable", &["queue.proposed"], &["all"]);
    fx.pass(&FakeSender::default());
    fx.propose("ann", "M7");
    let down = FakeSender::answering(&[PostOutcome::Error("connection refused".into())]);
    assert_eq!(fx.pass(&down).retried, 1);
    // A new process: a fresh store and dispatcher over the same home.
    let home = fx.home.clone();
    let (clock, _handle) = Clock::manual(T0 + 3_600_000);
    let reopened = Store::open_with_clock(&home, clock).unwrap();
    let up = FakeSender::default();
    let jitter = || 0.0;
    let report = Dispatcher {
        home: &home,
        sender: &up,
        policy: RetryPolicy::default(),
        jitter: &jitter,
    }
    .pass(&reopened)
    .unwrap();
    assert_eq!(report.delivered, 1, "{report:?}");
    assert_eq!(up.bodies()[0]["event"], "queue.proposed");
}

#[test]
fn rate_caps_defer_and_do_not_drop() {
    let fx = Fx::new();
    fx.owner_sub("busy", &["queue.proposed"], &["all"]);
    fx.pass(&FakeSender::default());
    for i in 0..(RATE_PER_SUBSCRIPTION + 5) {
        fx.propose("ann", &format!("M{i}"));
    }
    let sender = FakeSender::default();
    // One pass delivers at most DELIVERIES_PER_PASS (50); the cap is 30 a minute.
    let report = fx.pass(&sender);
    assert_eq!(report.delivered as u32, RATE_PER_SUBSCRIPTION, "{report:?}");
    assert_eq!(report.deferred, 5);
    fx.advance(61_000);
    let report = fx.pass(&sender);
    assert_eq!(report.delivered, 5, "{report:?}");
    assert_eq!(sender.sent.borrow().len() as u32, RATE_PER_SUBSCRIPTION + 5);
}

#[test]
fn a_paused_subscription_queues_nothing_until_resumed() {
    let fx = Fx::new();
    fx.owner_sub("p", &["queue.proposed"], &["all"]);
    fx.pass(&FakeSender::default());
    fx.store
        .change_subscription(
            &fx.home,
            &SubscribeCaller::Owner,
            "p",
            SubscriptionChange::Pause,
        )
        .unwrap();
    fx.propose("ann", "M7");
    let sender = FakeSender::default();
    fx.pass(&sender);
    fx.store
        .change_subscription(
            &fx.home,
            &SubscribeCaller::Owner,
            "p",
            SubscriptionChange::Resume,
        )
        .unwrap();
    fx.propose("ann", "M8");
    fx.pass(&sender);
    let bodies = sender.bodies();
    assert_eq!(bodies.len(), 1);
    assert_eq!(bodies[0]["scope"], "M8");
}

#[test]
fn delivery_never_blocks_the_command_that_caused_the_event() {
    let fx = Fx::new();
    fx.owner_sub("broken", &["queue.proposed"], &["all"]);
    // The subscription file is broken by hand and the secret is gone.
    std::fs::remove_file(&fx.secret).unwrap();
    std::fs::write(alerts::subscriptions_path(&fx.home), "{ not json").unwrap();
    // The originating command does not read alerting state at all.
    fx.propose("ann", "M7");
    let report = fx.pass(&FakeSender::default());
    assert_eq!(report.problems.len(), 1, "{report:?}");
    let found = alerts::inspect(&fx.home, T0).unwrap();
    assert!(found.file_problem.is_some());
}

#[test]
fn emitted_facts_are_attributed_validated_and_cannot_forge_internal_events() {
    let fx = Fx::new();
    let fact = || ExternalFact {
        lane: Some("lane-a".into()),
        pr: Some("tamler/another#336".into()),
        head_sha: Some("5B04C2E0".into()),
        status: Some("success".into()),
        receipt_path: Some("/tmp/lane-a/DONE.md".into()),
        ..Default::default()
    };
    // Another's own types cannot be emitted.
    for ty in [
        "queue.done",
        "agent.done",
        "agent.blocked",
        "alert.test",
        "message.sent",
    ] {
        let err = fx
            .store
            .emit_external(&fx.home, &EmitCaller::Owner, ty, fact())
            .unwrap_err();
        assert!(matches!(err, Error::Forbidden(_)), "{ty}: {err}");
    }
    // A key that was never minted is refused.
    let err = fx
        .store
        .emit_external(
            &fx.home,
            &EmitCaller::Key("aek_nope".into()),
            "pr.ci_changed",
            fact(),
        )
        .unwrap_err();
    assert!(matches!(err, Error::Forbidden(_)), "{err}");
    // Bad values are refused.
    let mut long = fact();
    long.receipt_path = Some("x".repeat(5000));
    assert!(fx
        .store
        .emit_external(&fx.home, &EmitCaller::Owner, "lane.done", long)
        .is_err());
    let mut ctl = fact();
    ctl.lane = Some("lane\u{1b}[2J".into());
    assert!(fx
        .store
        .emit_external(&fx.home, &EmitCaller::Owner, "lane.done", ctl)
        .is_err());
    let mut no_pr = fact();
    no_pr.pr = None;
    assert!(fx
        .store
        .emit_external(&fx.home, &EmitCaller::Owner, "pr.mergeable", no_pr)
        .is_err());

    let key = fx.alerts().add_emitter("ci-watch", T0).unwrap();
    fx.owner_sub("prs", &["pr.ci_changed"], &["pr:#336"]);
    fx.pass(&FakeSender::default());
    fx.store
        .emit_external(
            &fx.home,
            &EmitCaller::Key(key.key.clone()),
            "pr.ci_changed",
            fact(),
        )
        .unwrap();
    let emitted = fx.events("external.pr.ci_changed");
    assert_eq!(emitted.len(), 1);
    assert_eq!(emitted[0].actor, "emitter:ci-watch");
    let sender = FakeSender::default();
    fx.pass(&sender);
    let bodies = sender.bodies();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    let b = &bodies[0];
    assert_eq!(b["event"], "pr.ci_changed");
    assert_eq!(b["pr"], "tamler/another#336");
    assert_eq!(b["head_sha"], "5b04c2e0");
    assert_eq!(b["status"], "success");
    assert_eq!(b["lane"], "lane-a");
    assert_eq!(b["receipt_path"], "/tmp/lane-a/DONE.md");
    assert_eq!(b["source"], "external");
    assert_eq!(b["emitted_by"], "emitter:ci-watch");

    // The key stops working once removed.
    fx.alerts().remove_emitter("ci-watch").unwrap();
    assert!(fx
        .store
        .emit_external(&fx.home, &EmitCaller::Key(key.key), "pr.ci_changed", fact())
        .is_err());
}

#[test]
fn a_forged_external_row_of_an_internal_type_is_ignored() {
    let fx = Fx::new();
    fx.owner_sub("all", &["queue.done", "agent.done", "lane.done"], &["all"]);
    fx.pass(&FakeSender::default());
    // A row written straight into the log, as a changed build or a hand edit could.
    let db = rusqlite::Connection::open(fx.home.join(DB_FILE)).unwrap();
    let node: String = db
        .query_row("SELECT node_id FROM nodes WHERE is_local = 1", [], |r| {
            r.get(0)
        })
        .unwrap();
    for (id, kind) in [
        ("01ARZ3NDEKTSV4RRFFQ69G5FAV", "external.queue.done"),
        ("01ARZ3NDEKTSV4RRFFQ69G5FAW", "external.agent.done"),
    ] {
        db.execute(
            "INSERT INTO events (event_id, node_id, ts, actor, kind, payload, prev_id, sig)
             VALUES (?1, ?2, ?3, 'emitter:x', ?4, '{}', NULL, 'x')",
            rusqlite::params![id, node, T0, kind],
        )
        .unwrap();
    }
    // An emittable type, but written by a peer node: emitted facts are local-only.
    db.execute(
        "INSERT INTO nodes (node_id, display_name, created_at) VALUES ('peer1', 'peer', 0)",
        [],
    )
    .unwrap();
    db.execute(
        "INSERT INTO events (event_id, node_id, ts, actor, kind, payload, prev_id, sig)
         VALUES ('01ARZ3NDEKTSV4RRFFQ69G5FAX', 'peer1', ?1, 'emitter:x', 'external.lane.done', '{\"lane\":\"l\"}', NULL, 'x')",
        [T0],
    )
    .unwrap();
    let sender = FakeSender::default();
    let report = fx.pass(&sender);
    assert_eq!(report.events_read, 3);
    assert!(sender.sent.borrow().is_empty());
}

#[test]
fn a_session_needing_someone_alerts_once_per_episode() {
    let fx = Fx::new();
    fx.owner_sub(
        "stuck",
        &["agent.blocked", "agent.needs_owner"],
        &["agent:ann"],
    );
    fx.store
        .stamp_transport_session("ann", "s1", "herdr", "w1:p2", "claude", "/tmp")
        .unwrap();
    fx.pass(&FakeSender::default());
    let db = rusqlite::Connection::open(fx.home.join(DB_FILE)).unwrap();
    let set_state = |state: Option<&str>| {
        db.execute(
            "UPDATE transport_sessions SET state = ?1, state_since = ?2, matched = 1",
            rusqlite::params![state, T0],
        )
        .unwrap();
    };
    set_state(Some("blocked"));
    let sender = FakeSender::default();
    fx.pass(&sender);
    fx.pass(&sender);
    let bodies = sender.bodies();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert_eq!(bodies[0]["event"], "agent.blocked");
    assert_eq!(bodies[0]["status"], "blocked");
    assert_eq!(bodies[0]["pane"], "herdr w1:p2");
    // Answered, then blocked again: a new episode, a new alert.
    set_state(Some("working"));
    fx.pass(&sender);
    fx.advance(1_000);
    db.execute(
        "UPDATE transport_sessions SET state = 'blocked', state_since = ?1, attention_since = ?1",
        [T0 + 1_000],
    )
    .unwrap();
    fx.pass(&sender);
    assert_eq!(sender.sent.borrow().len(), 2);
}

#[test]
fn a_session_end_is_agent_done() {
    let fx = Fx::new();
    fx.owner_sub("done", &["agent.done"], &["agent:bob"]);
    fx.pass(&FakeSender::default());
    fx.store.heartbeat("bob", true).unwrap();
    let sender = FakeSender::default();
    fx.pass(&sender);
    let bodies = sender.bodies();
    assert_eq!(bodies.len(), 1, "{bodies:?}");
    assert_eq!(bodies[0]["event"], "agent.done");
}

#[test]
fn inspect_reports_failing_stalled_and_backlog() {
    let fx = Fx::new();
    fx.owner_sub("flaky", &["queue.proposed"], &["all"]);
    fx.pass(&FakeSender::default());
    fx.propose("ann", "M7");
    fx.pass(&FakeSender::answering(&[PostOutcome::Status(500)]));
    let found = alerts::inspect(&fx.home, fx.store.now()).unwrap();
    assert_eq!(found.subscriptions, 1);
    assert_eq!(found.backlog, 1);
    assert_eq!(found.failing.len(), 1);
    assert!(found.failing_long.is_empty() && found.stalled.is_empty());
    let later = fx.store.now() + NEEDS_FAILING_MS;
    let found = alerts::inspect(&fx.home, later).unwrap();
    assert_eq!(found.failing_long.len(), 1);
    assert_eq!(found.stalled.len(), 1);
    assert_eq!(found.failing_long[0].0, "flaky");
}

#[cfg(unix)]
#[test]
fn alerting_files_are_private() {
    use std::os::unix::fs::PermissionsExt;
    let fx = Fx::new();
    fx.owner_sub("x", &["queue.done"], &["all"]);
    fx.pass(&FakeSender::default());
    let mode = |p: PathBuf| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(fx.home.join(ALERTS_DIR)), 0o700);
    assert_eq!(mode(alerts::subscriptions_path(&fx.home)), 0o600);
    assert_eq!(mode(fx.home.join(ALERTS_DIR).join(ALERTS_DB)), 0o600);
}

/// A queued delivery, written straight into the outbox.
fn queue_row(fx: &Fx, sub_id: &str, event_id: &str, at: i64) {
    let ev = AlertEvent {
        event: "queue.proposed".into(),
        event_id: event_id.into(),
        ts_ms: at,
        source: "another".into(),
        ..Default::default()
    };
    let body = webhook_body(sub_id, &ev);
    assert!(fx
        .alerts()
        .enqueue(sub_id, &ev, "webhook", &body, at)
        .unwrap());
}

fn outbox_row(fx: &Fx, event_id: &str) -> OutboxRow {
    fx.alerts()
        .outbox(1_000)
        .unwrap()
        .into_iter()
        .find(|r| r.event_id == event_id)
        .unwrap()
}

#[test]
fn alerts_invalid_hand_edited_statuses_stop_delivery_until_repaired() {
    use serde_json::json;

    let fx = Fx::new();
    let sub = fx.owner_sub(
        "quiet",
        &["queue.proposed", "queue.done", "lane.done"],
        &["all"],
    );
    queue_row(&fx, &sub.id, "waiting", T0);
    let path = subscriptions_path(&fx.home);
    let mut file = json!({"subscriptions": [sub]});
    let sender = FakeSender::default();
    for filters in [
        json!({"queue.done": ["complted"]}),
        json!({"queue.done": []}),
        json!({"agent.stale": ["raised"]}),
        json!({"queue.proposed": ["completed"]}),
        json!({"alert.test": ["test"]}),
        json!({"lane.done": ["OK"]}),
        json!({"lane.done": [""]}),
        json!({"lane.done": ["a".repeat(33)]}),
        json!({"lane.done": ["bad\nstatus"]}),
    ] {
        file["subscriptions"][0]["statuses"] = filters;
        std::fs::write(&path, file.to_string()).unwrap();
        let problem = load_subscriptions(&fx.home)
            .expect_err("invalid filter loaded")
            .to_string();
        assert!(
            problem.contains("subscriptions.json") && problem.contains("quiet"),
            "{problem}"
        );
        let report = fx.pass(&sender);
        assert_eq!(report.problems, std::slice::from_ref(&problem));
        assert_eq!(inspect(&fx.home, T0).unwrap().file_problem, Some(problem));
        let row = outbox_row(&fx, "waiting");
        assert_eq!(row.state, "pending");
        assert_eq!(row.attempts, 0);
        assert!(sender.sent.borrow().is_empty());
    }
    file["subscriptions"][0]["statuses"] = json!({"queue.done": ["completed"]});
    std::fs::write(&path, file.to_string()).unwrap();
    assert!(inspect(&fx.home, T0).unwrap().file_problem.is_none());
    assert_eq!(fx.pass(&sender).delivered, 1);
    assert_eq!(fx.pass(&sender).delivered, 0);
}

/// Review P1-1: a subscription file that does not load for a moment must not turn pending
/// deliveries into "subscription removed" failures.
#[test]
fn a_subscription_file_that_does_not_load_settles_nothing() {
    let fx = Fx::new();
    let sub = fx.owner_sub("keep", &["queue.proposed"], &["all"]);
    queue_row(&fx, &sub.id, "ev_keep_1", T0);
    let path = alerts::subscriptions_path(&fx.home);
    let good = std::fs::read(&path).unwrap();
    std::fs::write(&path, "{ half written").unwrap();
    let sender = FakeSender::default();
    let report = fx.pass(&sender);
    assert_eq!(report.problems.len(), 1, "{report:?}");
    assert_eq!(report.failed, 0, "{report:?}");
    let row = outbox_row(&fx, "ev_keep_1");
    assert_eq!(row.state, "pending", "{row:?}");
    assert_eq!(row.attempts, 0, "{row:?}");
    std::fs::write(&path, good).unwrap();
    let report = fx.pass(&sender);
    assert_eq!(report.delivered, 1, "{report:?}");
    assert_eq!(outbox_row(&fx, "ev_keep_1").state, "delivered");
}

/// Review P1-2: older rows of a paused subscription must not fill every batch and starve
/// the due rows of an active one.
#[test]
fn paused_rows_do_not_starve_active_deliveries() {
    let fx = Fx::new();
    let quiet = fx.owner_sub("quiet", &["queue.proposed"], &["all"]);
    let live = fx.owner_sub("live", &["queue.proposed"], &["all"]);
    for i in 0..60 {
        queue_row(&fx, &quiet.id, &format!("ev_quiet_{i:02}"), T0 - 10_000 + i);
    }
    queue_row(&fx, &live.id, "ev_live", T0);
    fx.store
        .change_subscription(
            &fx.home,
            &SubscribeCaller::Owner,
            "quiet",
            SubscriptionChange::Pause,
        )
        .unwrap();
    let sender = FakeSender::default();
    let report = fx.pass(&sender);
    assert_eq!(report.delivered, 1, "{report:?}");
    assert_eq!(sender.bodies()[0]["subscription"], live.id.as_str());
    assert_eq!(outbox_row(&fx, "ev_quiet_00").state, "pending");
}

/// An endpoint that, while answering its first request, lets a second dispatcher run a
/// whole pass over the same home: two dispatchers at once.
struct Overlapping<'a> {
    fx: &'a Fx,
    outer: FakeSender,
    inner: FakeSender,
    nested: std::cell::Cell<bool>,
}

impl WebhookSender for Overlapping<'_> {
    fn post(&self, url: &str, headers: &[(&str, String)], body: &[u8], t: Duration) -> PostOutcome {
        if !self.nested.replace(true) {
            let inner = self.fx.pass(&self.inner);
            assert_eq!(
                inner.delivered + inner.retried + inner.failed,
                0,
                "{inner:?}"
            );
        }
        self.outer.post(url, headers, body, t)
    }
}

/// Review P1-3: a row one dispatcher is sending is claimed; a second dispatcher neither
/// sends it again nor reopens it.
#[test]
fn two_dispatchers_never_send_the_same_row() {
    let fx = Fx::new();
    let sub = fx.owner_sub("once", &["queue.proposed"], &["all"]);
    queue_row(&fx, &sub.id, "ev_once", T0);
    let sender = Overlapping {
        fx: &fx,
        outer: FakeSender::answering(&[PostOutcome::Status(204)]),
        inner: FakeSender::answering(&[PostOutcome::Status(503)]),
        nested: std::cell::Cell::new(false),
    };
    let jitter = || 0.0;
    let report = Dispatcher {
        home: &fx.home,
        sender: &sender,
        policy: RetryPolicy::default(),
        jitter: &jitter,
    }
    .pass(&fx.store)
    .unwrap();
    assert_eq!(report.delivered, 1, "{report:?}");
    assert!(sender.inner.sent.borrow().is_empty(), "sent twice");
    let row = outbox_row(&fx, "ev_once");
    assert_eq!(
        (row.state.as_str(), row.attempts),
        ("delivered", 1),
        "{row:?}"
    );
    assert_eq!(fx.alerts().log(None, 10).unwrap().len(), 1);
}

/// Review P1-3: settlement belongs to the claim. A claim that ran past its deadline was
/// taken over; the late answer of the first sender changes nothing.
#[test]
fn a_late_answer_after_the_claim_lapsed_changes_nothing() {
    let fx = Fx::new();
    let sub = fx.owner_sub("slow", &["queue.proposed"], &["all"]);
    queue_row(&fx, &sub.id, "ev_slow", T0);
    struct Slow<'a> {
        fx: &'a Fx,
        nested: std::cell::Cell<bool>,
        inner: FakeSender,
    }
    impl WebhookSender for Slow<'_> {
        fn post(&self, url: &str, h: &[(&str, String)], b: &[u8], t: Duration) -> PostOutcome {
            if !self.nested.replace(true) {
                // The first request hangs past the claim deadline; another pass takes over.
                self.fx.advance(10 * 60_000);
                assert_eq!(self.fx.pass(&self.inner).delivered, 1);
                return PostOutcome::Status(503);
            }
            self.inner.post(url, h, b, t)
        }
    }
    let sender = Slow {
        fx: &fx,
        nested: std::cell::Cell::new(false),
        inner: FakeSender::default(),
    };
    fx.pass_with_sender(&sender);
    let row = outbox_row(&fx, "ev_slow");
    assert_eq!(
        (row.state.as_str(), row.attempts),
        ("delivered", 1),
        "{row:?}"
    );
    let log = fx.alerts().log(None, 10).unwrap();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0].outcome, "delivered");
}

/// Review P1-4: a credential in a webhook URL never reaches the outbox, the pass report or
/// doctor, even when the URL does not parse.
#[test]
fn a_url_credential_is_never_stored_or_reported() {
    let fx = Fx::new();
    let sub = fx.owner_sub("leaky", &["queue.proposed"], &["all"]);
    let path = alerts::subscriptions_path(&fx.home);
    let text = std::fs::read_to_string(&path).unwrap().replace(
        "https://hooks.example.test/another",
        "https://hooks example.test/a?token=SYNTHETIC-CRED-41",
    );
    std::fs::write(&path, text).unwrap();
    queue_row(&fx, &sub.id, "ev_leak", T0);
    let report = fx.pass(&FakeSender::default());
    let row = outbox_row(&fx, "ev_leak");
    let found = alerts::inspect(&fx.home, T0).unwrap();
    for shown in [
        format!("{report:?}"),
        format!("{row:?}"),
        format!("{found:?}"),
    ] {
        assert!(!shown.contains("SYNTHETIC-CRED"), "{shown}");
    }
    assert!(row.last_error.is_some(), "{row:?}");
    let err = check_webhook_url("https://u:SYNTHETIC-CRED-42@h st/").unwrap_err();
    assert!(!err.to_string().contains("SYNTHETIC-CRED"), "{err}");
    for url in [
        "https://user:SYNTHETIC-CRED-43@hooks.example.test:8443/a/b?token=x",
        "http://SYNTHETIC-CRED-44@127.0.0.1:9/",
    ] {
        let shown = alerts::display_url(url);
        assert!(!shown.contains("SYNTHETIC-CRED"), "{shown}");
        assert!(!shown.contains("token"), "{shown}");
    }
    // Only scheme, host and port: a path can carry a token as well as a query.
    for (url, shown) in [
        (
            "https://user:pw@hooks.example.test:8443/a/b?token=x",
            "https://hooks.example.test:8443/...",
        ),
        (
            "https://hooks.example.test/t/SYNTHETIC-CRED-45",
            "https://hooks.example.test/...",
        ),
        ("https://hooks.example.test/", "https://hooks.example.test/"),
        ("http://127.0.0.1:8787", "http://127.0.0.1:8787/"),
        ("http://[::1]:9/x", "http://[::1]:9/..."),
    ] {
        assert_eq!(alerts::display_url(url), shown, "{url}");
    }
}

/// An alerts database from the first beta build (schema v1, no claim columns) is upgraded
/// in place and its waiting deliveries still go out.
#[test]
fn a_v1_alerts_database_is_upgraded() {
    let fx = Fx::new();
    let sub = fx.owner_sub("old", &["queue.proposed"], &["all"]);
    queue_row(&fx, &sub.id, "ev_old", T0);
    let db = rusqlite::Connection::open(fx.home.join(ALERTS_DIR).join(ALERTS_DB)).unwrap();
    db.execute_batch(
        "ALTER TABLE outbox DROP COLUMN claim_token;
         ALTER TABLE outbox DROP COLUMN claimed_until;
         PRAGMA user_version = 1;",
    )
    .unwrap();
    drop(db);
    let report = fx.pass(&FakeSender::default());
    assert_eq!(report.delivered, 1, "{report:?}");
    let db = rusqlite::Connection::open(fx.home.join(ALERTS_DIR).join(ALERTS_DB)).unwrap();
    let v: i64 = db
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(v, 3);
}

/// Review rv2 P1-2: a subscription file that is missing for a moment, while deliveries
/// wait, settles nothing. A subscription removed from a file that is there still fails
/// its waiting rows as removed.
#[test]
fn a_missing_subscription_file_with_waiting_rows_settles_nothing() {
    let fx = Fx::new();
    let keep = fx.owner_sub("keep", &["queue.proposed"], &["all"]);
    let gone = fx.owner_sub("gone", &["queue.proposed"], &["all"]);
    queue_row(&fx, &keep.id, "ev_wait", T0);
    let path = alerts::subscriptions_path(&fx.home);
    let aside = path.with_extension("aside");
    std::fs::rename(&path, &aside).unwrap();
    let sender = FakeSender::default();
    let report = fx.pass(&sender);
    assert_eq!(report.failed, 0, "{report:?}");
    assert_eq!(report.problems.len(), 1, "{report:?}");
    let row = outbox_row(&fx, "ev_wait");
    assert_eq!(
        (row.state.as_str(), row.attempts),
        ("pending", 0),
        "{row:?}"
    );
    std::fs::rename(&aside, &path).unwrap();
    assert_eq!(fx.pass(&sender).delivered, 1);
    assert_eq!(outbox_row(&fx, "ev_wait").state, "delivered");

    queue_row(&fx, &gone.id, "ev_gone", T0);
    fx.store
        .change_subscription(
            &fx.home,
            &SubscribeCaller::Owner,
            "gone",
            SubscriptionChange::Remove,
        )
        .unwrap();
    let report = fx.pass(&sender);
    assert_eq!(report.failed, 1, "{report:?}");
    let row = outbox_row(&fx, "ev_gone");
    assert_eq!(
        row.last_error.as_deref(),
        Some("subscription removed"),
        "{row:?}"
    );
}

/// Review rv2 P1-3: a v1 to v2 upgrade that stopped after its first column is finished
/// on the next open instead of failing on a duplicate column.
#[test]
fn a_half_done_v2_upgrade_is_finished() {
    let fx = Fx::new();
    let sub = fx.owner_sub("half", &["queue.proposed"], &["all"]);
    queue_row(&fx, &sub.id, "ev_half", T0);
    let db = rusqlite::Connection::open(fx.home.join(ALERTS_DIR).join(ALERTS_DB)).unwrap();
    db.execute_batch(
        "ALTER TABLE outbox DROP COLUMN claimed_until;
         PRAGMA user_version = 1;",
    )
    .unwrap();
    drop(db);
    let report = fx.pass(&FakeSender::default());
    assert_eq!(report.delivered, 1, "{report:?}");
    let db = rusqlite::Connection::open(fx.home.join(ALERTS_DIR).join(ALERTS_DB)).unwrap();
    let v: i64 = db
        .pragma_query_value(None, "user_version", |r| r.get(0))
        .unwrap();
    assert_eq!(v, 3);
}

/// Review rv2 P2: `subscribe test` takes a slot under the same caps as delivery, global
/// cap included, and sends nothing over it.
#[test]
fn a_manual_test_respects_the_global_cap() {
    let fx = Fx::new();
    fx.owner_sub("probe", &["queue.proposed"], &["all"]);
    fx.alerts();
    let db = rusqlite::Connection::open(fx.home.join(ALERTS_DIR).join(ALERTS_DB)).unwrap();
    for i in 0..RATE_GLOBAL {
        db.execute(
            "INSERT INTO delivery_log (at, sub_id, event_id, event, channel, attempt, outcome, http_status)
             VALUES (?1, 'sub_other', ?2, 'queue.done', 'webhook', 1, 'delivered', 204)",
            rusqlite::params![T0 - 1_000, format!("ev_{i}")],
        )
        .unwrap();
    }
    drop(db);
    let sender = FakeSender::default();
    let jitter = || 0.0;
    let got = Dispatcher {
        home: &fx.home,
        sender: &sender,
        policy: RetryPolicy::default(),
        jitter: &jitter,
    }
    .test(&fx.store, "probe");
    assert!(matches!(got, Err(Error::Conflict(_))), "{got:?}");
    assert!(sender.sent.borrow().is_empty());
}

/// An endpoint that runs `during` while it answers its first request, as if the owner
/// edited the subscriptions while a delivery was in flight.
struct EditsWhileSending<'a> {
    during: Box<dyn Fn() + 'a>,
    first: std::cell::Cell<bool>,
    inner: FakeSender,
}

impl<'a> EditsWhileSending<'a> {
    fn new(during: impl Fn() + 'a) -> Self {
        EditsWhileSending {
            during: Box::new(during),
            first: std::cell::Cell::new(true),
            inner: FakeSender::default(),
        }
    }
}

impl WebhookSender for EditsWhileSending<'_> {
    fn post(&self, url: &str, h: &[(&str, String)], b: &[u8], t: Duration) -> PostOutcome {
        if self.first.replace(false) {
            (self.during)();
        }
        self.inner.post(url, h, b, t)
    }
}

/// Review rv3 P1-2: a subscription added, and its row queued, while a pass is sending is
/// delivered, not failed as removed against the pass's old copy of the file.
#[test]
fn a_subscription_added_during_a_pass_is_delivered_not_failed() {
    let fx = Fx::new();
    let first = fx.owner_sub("first", &["queue.proposed"], &["all"]);
    queue_row(&fx, &first.id, "ev_first", T0 - 1);
    let sender = EditsWhileSending::new(|| {
        let late = fx.owner_sub("late", &["queue.proposed"], &["all"]);
        queue_row(&fx, &late.id, "ev_late", T0);
    });
    let report = fx.pass_with_sender(&sender);
    assert_eq!(report.failed, 0, "{report:?}");
    assert_eq!(report.delivered, 2, "{report:?}");
    let row = outbox_row(&fx, "ev_late");
    assert_eq!(row.state, "delivered", "{row:?}");
}

/// Review rv3 P1-2: a subscription removed while a pass is sending gets nothing more from
/// that pass; its queued row fails as removed without a request.
#[test]
fn a_subscription_removed_during_a_pass_gets_nothing_more() {
    let fx = Fx::new();
    let keep = fx.owner_sub("keep", &["queue.proposed"], &["all"]);
    let gone = fx.owner_sub("gone", &["queue.proposed"], &["all"]);
    queue_row(&fx, &keep.id, "ev_keep", T0 - 1);
    queue_row(&fx, &gone.id, "ev_gone", T0);
    let sender = EditsWhileSending::new(|| {
        fx.store
            .change_subscription(
                &fx.home,
                &SubscribeCaller::Owner,
                "gone",
                SubscriptionChange::Remove,
            )
            .unwrap();
    });
    let report = fx.pass_with_sender(&sender);
    assert_eq!(sender.inner.sent.borrow().len(), 1, "sent after removal");
    assert_eq!(report.failed, 1, "{report:?}");
    let row = outbox_row(&fx, "ev_gone");
    assert_eq!(
        (row.state.as_str(), row.last_error.as_deref()),
        ("failed", Some("subscription removed")),
        "{row:?}"
    );
}

/// Review rv3 P1-2: a subscription paused while a pass is sending gets nothing more from
/// that pass, and its row keeps waiting.
#[test]
fn a_subscription_paused_during_a_pass_gets_nothing_more() {
    let fx = Fx::new();
    let keep = fx.owner_sub("keep", &["queue.proposed"], &["all"]);
    let hush = fx.owner_sub("hush", &["queue.proposed"], &["all"]);
    queue_row(&fx, &keep.id, "ev_keep", T0 - 1);
    queue_row(&fx, &hush.id, "ev_hush", T0);
    let sender = EditsWhileSending::new(|| {
        fx.store
            .change_subscription(
                &fx.home,
                &SubscribeCaller::Owner,
                "hush",
                SubscriptionChange::Pause,
            )
            .unwrap();
    });
    let report = fx.pass_with_sender(&sender);
    assert_eq!(sender.inner.sent.borrow().len(), 1, "sent after pause");
    assert_eq!(report.failed, 0, "{report:?}");
    let row = outbox_row(&fx, "ev_hush");
    assert_eq!(
        (row.state.as_str(), row.attempts),
        ("pending", 0),
        "{row:?}"
    );
}

/// Review rv3 P2: doctor and needs see what the dispatcher sees. A missing subscriptions
/// file while deliveries wait is a problem, not "0 subscriptions".
#[test]
fn inspect_reports_a_missing_file_while_deliveries_wait() {
    let fx = Fx::new();
    let sub = fx.owner_sub("keep", &["queue.proposed"], &["all"]);
    queue_row(&fx, &sub.id, "ev_wait", T0);
    let path = alerts::subscriptions_path(&fx.home);
    std::fs::rename(&path, path.with_extension("aside")).unwrap();
    let found = alerts::inspect(&fx.home, fx.store.now()).unwrap();
    let problem = found.file_problem.expect("missing file not reported");
    assert!(problem.contains("missing"), "{problem}");
    std::fs::rename(path.with_extension("aside"), &path).unwrap();
    assert!(alerts::inspect(&fx.home, fx.store.now())
        .unwrap()
        .file_problem
        .is_none());
}

/// Review rv4 P2: a subscription missing from the file when its row is claimed takes no
/// slot of the rate caps. If the file lists it, active, by the time the row is decided,
/// the row must not be sent on that claim: over the global cap nothing goes out.
/// The subscription file is a named pipe here, so each read sees what the test says.
#[cfg(unix)]
#[test]
fn a_subscription_that_appears_after_the_claim_still_respects_the_caps() {
    use std::io::Write;
    use std::sync::atomic::AtomicBool;
    let fx = Fx::new();
    let late = fx.owner_sub("late", &["queue.proposed"], &["all"]);
    let path = alerts::subscriptions_path(&fx.home);
    let with_late = std::fs::read_to_string(&path).unwrap();
    let without = r#"{"subscriptions": []}"#.to_string();
    queue_row(&fx, &late.id, "ev_late", T0);
    let db = rusqlite::Connection::open(fx.home.join(ALERTS_DIR).join(ALERTS_DB)).unwrap();
    for i in 0..RATE_GLOBAL {
        db.execute(
            "INSERT INTO delivery_log (at, sub_id, event_id, event, channel, attempt, outcome, http_status)
             VALUES (?1, 'sub_other', ?2, 'queue.done', 'webhook', 1, 'delivered', 204)",
            rusqlite::params![T0 - 1_000, format!("ev_{i}")],
        )
        .unwrap();
    }
    drop(db);
    std::fs::remove_file(&path).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&path)
        .status()
        .unwrap();
    assert!(made.success());
    // Read 1 is the pass's own, read 2 is the one before the claim: neither lists the
    // subscription. Every later read lists it, active.
    let stop = Arc::new(AtomicBool::new(false));
    let writer = {
        let (path, stop) = (path.clone(), stop.clone());
        std::thread::spawn(move || {
            let mut reads = 0;
            while !stop.load(Ordering::SeqCst) {
                let Ok(mut pipe) = std::fs::OpenOptions::new().write(true).open(&path) else {
                    return;
                };
                reads += 1;
                let text = if reads <= 2 { &without } else { &with_late };
                let _ = pipe.write_all(text.as_bytes());
            }
        })
    };
    let sender = FakeSender::default();
    let report = fx.pass(&sender);
    stop.store(true, Ordering::SeqCst);
    // Keep a reader open while joining the writer. Opening read-only would block
    // if the writer saw the stop flag before opening the pipe again.
    let _reader = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&path)
        .unwrap();
    writer.join().unwrap();
    assert!(sender.sent.borrow().is_empty(), "sent over the global cap");
    assert_eq!(report.delivered, 0, "{report:?}");
    let row = outbox_row(&fx, "ev_late");
    assert_eq!(
        (row.state.as_str(), row.attempts),
        ("pending", 0),
        "{row:?}"
    );
}
