use std::cell::RefCell;
use std::collections::VecDeque;
use std::path::PathBuf;
use std::time::Duration;

use another_core::alerts::{
    AlertChannel, Dispatcher, NewSubscription, PostOutcome, RetryPolicy, SubscribeCaller,
    WebhookSender,
};
use another_core::*;
use serde_json::Value;

const T0: i64 = 1_800_000_000_000;
const SECRET: &str = "plugin-test-secret-0123456789abcdef";

type Sent = (String, Vec<(String, String)>, Vec<u8>);

#[derive(Default)]
struct FakeSender {
    answers: RefCell<VecDeque<PostOutcome>>,
    sent: RefCell<Vec<Sent>>,
    wakes: RefCell<Vec<(String, String)>>,
}

impl WebhookSender for FakeSender {
    fn wake(&self, _store: &Store, agent: &str, line: &str) -> Tri {
        self.wakes.borrow_mut().push((agent.into(), line.into()));
        Tri::Yes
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
                .map(|(key, value)| (key.to_string(), value.clone()))
                .collect(),
            body.to_vec(),
        ));
        self.answers
            .borrow_mut()
            .pop_front()
            .unwrap_or(PostOutcome::Status(200))
    }
}

struct Fx {
    _dir: tempfile::TempDir,
    home: PathBuf,
    store: Store,
    secret: PathBuf,
}

impl Fx {
    fn new() -> Fx {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let (clock, _handle) = Clock::manual(T0);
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
            secret,
        }
    }

    fn webhook(&self) -> AlertChannel {
        AlertChannel::Webhook {
            url: "https://hooks.example.test/another".into(),
            secret_file: self.secret.clone(),
        }
    }

    fn pass(&self, sender: &FakeSender) {
        let jitter = || 0.0;
        Dispatcher {
            home: &self.home,
            sender,
            policy: RetryPolicy::default(),
            jitter: &jitter,
        }
        .pass(&self.store)
        .unwrap();
    }

    fn approve_reader_writer(&self, name: &str) -> ApprovedPlugin {
        self.store
            .approve_plugin(
                &self.home,
                name,
                Some(PluginReadGrant {
                    projects: vec!["shop".into()],
                    projectless: true,
                    events: vec![
                        "lane.done".into(),
                        "queue.proposed".into(),
                        "plugin.report".into(),
                    ],
                    agents: Vec::new(),
                    nodes: vec![self.store.node_id().to_string()],
                    statuses: Vec::new(),
                }),
                Some(PluginPostGrant {
                    projects: vec!["shop".into()],
                    events: vec!["plugin.report".into()],
                    max_body_bytes: 64,
                    max_posts_per_minute: 5,
                }),
            )
            .unwrap()
    }
}

#[cfg(unix)]
fn write_secret(path: &std::path::Path, secret: &str, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, secret).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[cfg(not(unix))]
fn write_secret(path: &std::path::Path, secret: &str, _mode: u32) {
    std::fs::write(path, secret).unwrap();
}

#[test]
fn approval_creates_a_private_credential_and_revocation_stops_it() {
    let fx = Fx::new();
    let approved = fx.approve_reader_writer("lane-watch");
    let credential = PathBuf::from(&approved.credential_path);
    assert!(credential.is_file());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&credential).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let read = fx
        .store
        .plugin_feed_read(
            &fx.home,
            &credential,
            PluginFeedReadRequest {
                replay: Some("latest".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(read.plugin, "lane-watch");
    assert!(read.events.is_empty());

    let revoked = fx.store.revoke_plugin(&fx.home, "lane-watch").unwrap();
    assert_eq!(revoked.name, "lane-watch");
    assert!(!credential.exists());
    let err = fx
        .store
        .plugin_feed_read(
            &fx.home,
            &credential,
            PluginFeedReadRequest {
                replay: Some("latest".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::Forbidden(_)), "{err}");
    assert!(err.to_string().starts_with("UNAUTHENTICATED:"), "{err}");
}

#[test]
fn replay_cursor_and_filters_work_over_the_public_feed() {
    let fx = Fx::new();
    let approved = fx.approve_reader_writer("feed-watch");
    let credential = PathBuf::from(approved.credential_path);

    fx.store
        .emit_external(
            &fx.home,
            &another_core::alerts::EmitCaller::Owner,
            "lane.done",
            another_core::alerts::ExternalFact {
                lane: Some("lane-a".into()),
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
    fx.store
        .queue_propose(
            &QueueCaller::Agent {
                agent: "ann".into(),
                admit_key: None,
            },
            ProposeItem {
                title: "Fix it".into(),
                body: String::new(),
                scope: Some("M7".into()),
                done_when: Some("tests pass".into()),
                kind: QueueKind::Work,
            },
        )
        .unwrap();
    fx.store
        .plugin_feed_post(
            &fx.home,
            &credential,
            PluginPostRequest {
                event: "plugin.report".into(),
                project: Some("shop".into()),
                summary: Some("report ready".into()),
                ..Default::default()
            },
        )
        .unwrap();

    let first = fx
        .store
        .plugin_feed_read(
            &fx.home,
            &credential,
            PluginFeedReadRequest {
                replay: Some("from_start".into()),
                limit: Some(1),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(first.events.len(), 1);
    assert_eq!(first.events[0].event, "lane.done");

    let second = fx
        .store
        .plugin_feed_read(
            &fx.home,
            &credential,
            PluginFeedReadRequest {
                cursor: Some(first.next_cursor.clone()),
                ..Default::default()
            },
        )
        .unwrap();
    let events: Vec<_> = second
        .events
        .iter()
        .map(|event| event.event.as_str())
        .collect();
    assert_eq!(events, vec!["queue.proposed", "plugin.report"]);

    let project_only = fx
        .store
        .plugin_feed_read(
            &fx.home,
            &credential,
            PluginFeedReadRequest {
                replay: Some("from_start".into()),
                projects: vec!["shop".into()],
                ..Default::default()
            },
        )
        .unwrap();
    assert!(project_only
        .events
        .iter()
        .all(|event| event.project.as_deref() == Some("shop")));
    let filtered: Vec<_> = project_only
        .events
        .iter()
        .map(|event| event.event.as_str())
        .collect();
    assert_eq!(filtered, vec!["queue.proposed", "plugin.report"]);
}

#[test]
fn a_source_plugin_fact_reaches_feed_readers_with_its_subject() {
    let fx = Fx::new();
    let approved = fx
        .store
        .approve_plugin(
            &fx.home,
            "ops-view",
            Some(PluginReadGrant {
                projectless: true,
                events: vec!["health.down".into(), "publish.failed".into()],
                nodes: vec![fx.store.node_id().to_string()],
                ..Default::default()
            }),
            None,
        )
        .unwrap();
    fx.store
        .emit_external(
            &fx.home,
            &another_core::alerts::EmitCaller::Owner,
            "publish.failed",
            another_core::alerts::ExternalFact {
                subject: Some("postiz:post-42".into()),
                status: Some("failed".into()),
                summary: Some("channel token expired".into()),
                ..Default::default()
            },
        )
        .unwrap();
    let read = fx
        .store
        .plugin_feed_read(
            &fx.home,
            &PathBuf::from(approved.credential_path),
            PluginFeedReadRequest {
                replay: Some("from_start".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(read.events.len(), 1, "{:?}", read.events);
    let event = &read.events[0];
    assert_eq!(event.event, "publish.failed");
    assert_eq!(event.source, "external");
    assert_eq!(event.emitted_by.as_deref(), Some("owner"));
    assert_eq!(event.subject.as_deref(), Some("postiz:post-42"));
    assert_eq!(event.status.as_deref(), Some("failed"));
    assert_eq!(event.summary.as_deref(), Some("channel token expired"));
    assert_eq!(event.project, None);
}

#[test]
fn projectless_read_permissions_and_filters_stay_fail_closed() {
    let fx = Fx::new();
    let projectless = fx
        .store
        .approve_plugin(
            &fx.home,
            "projectless-only",
            Some(PluginReadGrant {
                projects: Vec::new(),
                projectless: true,
                events: vec!["lane.done".into(), "queue.proposed".into()],
                agents: Vec::new(),
                nodes: Vec::new(),
                statuses: Vec::new(),
            }),
            None,
        )
        .unwrap();
    let mixed = fx
        .store
        .approve_plugin(
            &fx.home,
            "mixed-reader",
            Some(PluginReadGrant {
                projects: vec!["shop".into()],
                projectless: true,
                events: vec!["lane.done".into(), "queue.proposed".into()],
                agents: Vec::new(),
                nodes: Vec::new(),
                statuses: Vec::new(),
            }),
            None,
        )
        .unwrap();

    fx.store
        .emit_external(
            &fx.home,
            &another_core::alerts::EmitCaller::Owner,
            "lane.done",
            another_core::alerts::ExternalFact {
                lane: Some("lane-a".into()),
                status: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap();
    fx.store
        .queue_propose(
            &QueueCaller::Agent {
                agent: "ann".into(),
                admit_key: None,
            },
            ProposeItem {
                title: "Fix it".into(),
                body: String::new(),
                scope: Some("M7".into()),
                done_when: Some("tests pass".into()),
                kind: QueueKind::Work,
            },
        )
        .unwrap();

    let projectless_read = fx
        .store
        .plugin_feed_read(
            &fx.home,
            &PathBuf::from(projectless.credential_path),
            PluginFeedReadRequest {
                replay: Some("from_start".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(projectless_read.events.len(), 1);
    assert_eq!(projectless_read.events[0].event, "lane.done");
    assert_eq!(projectless_read.events[0].project, None);

    let projectless_only = fx
        .store
        .plugin_feed_read(
            &fx.home,
            &PathBuf::from(mixed.credential_path),
            PluginFeedReadRequest {
                replay: Some("from_start".into()),
                projectless: Some(true),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(projectless_only.events.len(), 1);
    assert_eq!(projectless_only.events[0].event, "lane.done");
    assert_eq!(projectless_only.events[0].project, None);
}

#[test]
fn post_validation_limits_and_permissions_are_enforced() {
    let fx = Fx::new();
    let approved = fx
        .store
        .approve_plugin(
            &fx.home,
            "reporter",
            Some(PluginReadGrant {
                projects: vec!["shop".into()],
                projectless: false,
                events: vec!["plugin.report".into()],
                agents: Vec::new(),
                nodes: Vec::new(),
                statuses: Vec::new(),
            }),
            Some(PluginPostGrant {
                projects: vec!["shop".into()],
                events: vec!["plugin.report".into()],
                max_body_bytes: 8,
                max_posts_per_minute: 1,
            }),
        )
        .unwrap();
    let credential = PathBuf::from(approved.credential_path);

    let forbidden = fx
        .store
        .plugin_feed_post(
            &fx.home,
            &credential,
            PluginPostRequest {
                event: "queue.done".into(),
                project: Some("shop".into()),
                summary: Some("no".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(forbidden, Error::Forbidden(_)), "{forbidden}");

    let missing_summary = fx
        .store
        .plugin_feed_post(
            &fx.home,
            &credential,
            PluginPostRequest {
                event: "plugin.report".into(),
                project: Some("shop".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(
        matches!(missing_summary, Error::Invalid(_)),
        "{missing_summary}"
    );

    let too_large = fx
        .store
        .plugin_feed_post(
            &fx.home,
            &credential,
            PluginPostRequest {
                event: "plugin.report".into(),
                project: Some("shop".into()),
                summary: Some("big".into()),
                body: Some("123456789".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(too_large, Error::Invalid(_)), "{too_large}");
    assert!(
        too_large.to_string().starts_with("TOO_LARGE:"),
        "{too_large}"
    );

    let created = fx
        .store
        .plugin_feed_post(
            &fx.home,
            &credential,
            PluginPostRequest {
                event: "plugin.report".into(),
                project: Some("shop".into()),
                summary: Some("ready".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert!(created.created);

    let rate_limited = fx
        .store
        .plugin_feed_post(
            &fx.home,
            &credential,
            PluginPostRequest {
                event: "plugin.report".into(),
                project: Some("shop".into()),
                summary: Some("again".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(
        matches!(rate_limited, Error::Forbidden(_)),
        "{rate_limited}"
    );
    assert!(rate_limited.to_string().starts_with("RATE_LIMITED:"));
}

#[test]
fn post_permissions_refs_and_review_status_stay_fail_closed() {
    let fx = Fx::new();
    let project_denied = fx
        .store
        .approve_plugin(
            &fx.home,
            "deny-projects",
            None,
            Some(PluginPostGrant {
                projects: Vec::new(),
                events: vec!["plugin.report".into(), "lane.done".into()],
                max_body_bytes: 64,
                max_posts_per_minute: 5,
            }),
        )
        .unwrap();
    let project_denied_credential = PathBuf::from(project_denied.credential_path);

    let err = fx
        .store
        .plugin_feed_post(
            &fx.home,
            &project_denied_credential,
            PluginPostRequest {
                event: "plugin.report".into(),
                project: Some("shop".into()),
                summary: Some("report ready".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::Forbidden(_)), "{err}");

    let projectless = fx
        .store
        .plugin_feed_post(
            &fx.home,
            &project_denied_credential,
            PluginPostRequest {
                event: "lane.done".into(),
                lane: Some("lane-a".into()),
                summary: Some("done".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(projectless, Error::Forbidden(_)), "{projectless}");

    let reviewer = fx
        .store
        .approve_plugin(
            &fx.home,
            "reviewer",
            None,
            Some(PluginPostGrant {
                projects: vec!["shop".into()],
                events: vec!["review.verdict".into(), "plugin.report".into()],
                max_body_bytes: 64,
                max_posts_per_minute: 5,
            }),
        )
        .unwrap();
    let reviewer_credential = PathBuf::from(reviewer.credential_path);

    let missing_status = fx
        .store
        .plugin_feed_post(
            &fx.home,
            &reviewer_credential,
            PluginPostRequest {
                event: "review.verdict".into(),
                project: Some("shop".into()),
                pr: Some("392".into()),
                summary: Some("looks good".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(
        matches!(missing_status, Error::Invalid(_)),
        "{missing_status}"
    );
    assert!(
        missing_status
            .to_string()
            .contains("review.verdict needs status"),
        "{missing_status}"
    );

    for reference in [
        PluginRef {
            kind: "url".into(),
            value: "https://example.test/report".into(),
        },
        PluginRef {
            kind: "path".into(),
            value: "..\\secret.txt".into(),
        },
        PluginRef {
            kind: "commit".into(),
            value: "not-a-sha".into(),
        },
    ] {
        let err = fx
            .store
            .plugin_feed_post(
                &fx.home,
                &reviewer_credential,
                PluginPostRequest {
                    event: "plugin.report".into(),
                    project: Some("shop".into()),
                    summary: Some("bad ref".into()),
                    refs: vec![reference],
                    ..Default::default()
                },
            )
            .unwrap_err();
        assert!(matches!(err, Error::Invalid(_)), "{err}");
    }
}

#[test]
fn cursors_are_bounded_and_queue_result_text_stays_out_of_the_feed() {
    let fx = Fx::new();
    let approved = fx
        .store
        .approve_plugin(
            &fx.home,
            "queue-watch",
            Some(PluginReadGrant {
                projects: vec!["shop".into()],
                projectless: true,
                events: vec!["queue.done".into()],
                agents: Vec::new(),
                nodes: Vec::new(),
                statuses: Vec::new(),
            }),
            None,
        )
        .unwrap();
    let credential = PathBuf::from(approved.credential_path);

    let proposed = fx
        .store
        .queue_propose(
            &QueueCaller::Agent {
                agent: "ann".into(),
                admit_key: None,
            },
            ProposeItem {
                title: "Fix it".into(),
                body: String::new(),
                scope: Some("M7".into()),
                done_when: Some("tests pass".into()),
                kind: QueueKind::Work,
            },
        )
        .unwrap();
    fx.store
        .queue_admit(
            &QueueCaller::Owner,
            &proposed.label,
            AdmitItem {
                scope: None,
                done_when: None,
                priority: None,
                for_agent: None,
                reason: None,
            },
        )
        .unwrap();
    let claimed = fx.store.queue_next("ann").unwrap().claimed.unwrap();
    fx.store
        .queue_done(
            "ann",
            &claimed.label,
            DoneItem {
                summary: "secret completion text".into(),
                pointer_kind: PointerKind::Commit,
                pointer: "abc1234".into(),
            },
        )
        .unwrap();

    let negative = fx
        .store
        .plugin_feed_read(
            &fx.home,
            &credential,
            PluginFeedReadRequest {
                cursor: Some("v1:-5".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(negative, Error::Forbidden(_)), "{negative}");
    assert!(
        negative.to_string().starts_with("CURSOR_GONE:"),
        "{negative}"
    );

    let too_new = fx
        .store
        .plugin_feed_read(
            &fx.home,
            &credential,
            PluginFeedReadRequest {
                cursor: Some("v1:999999999".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(too_new, Error::Forbidden(_)), "{too_new}");
    assert!(too_new.to_string().starts_with("CURSOR_GONE:"), "{too_new}");

    let read = fx
        .store
        .plugin_feed_read(
            &fx.home,
            &credential,
            PluginFeedReadRequest {
                replay: Some("from_start".into()),
                ..Default::default()
            },
        )
        .unwrap();
    assert_eq!(read.events.len(), 1);
    assert_eq!(read.events[0].event, "queue.done");
    assert_eq!(read.events[0].summary, None);
}

#[test]
fn invalid_plugin_config_fails_closed_and_reports_to_doctor() {
    let fx = Fx::new();
    let approved = fx.approve_reader_writer("broken");
    let credential = PathBuf::from(approved.credential_path);
    std::fs::write(another_core::plugins_path(&fx.home), "{ not json").unwrap();

    let err = fx
        .store
        .plugin_feed_read(
            &fx.home,
            &credential,
            PluginFeedReadRequest {
                replay: Some("latest".into()),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert!(matches!(err, Error::Forbidden(_)), "{err}");
    assert!(err.to_string().starts_with("UNAVAILABLE:"));

    let report = another_core::inspect_plugins(&fx.home).unwrap();
    assert!(report.file_problem.is_some(), "{report:?}");
}

#[test]
fn plugin_posts_match_subscriptions_and_are_never_delivered_by_wake() {
    let fx = Fx::new();
    let approved = fx.approve_reader_writer("summary-bot");
    let credential = PathBuf::from(approved.credential_path);
    let actor = fx.store.join_actor("wake-test").unwrap();
    fx.store
        .stamp_actor_transport_session(
            &actor.proof,
            "plugin-session",
            "herdr",
            "test:p1",
            "claude",
            "/tmp/plugin-tests",
        )
        .unwrap();
    fx.store
        .subscribe(
            &fx.home,
            &SubscribeCaller::Owner,
            NewSubscription {
                label: "wake".into(),
                subscriber: Some(actor.actor.name.clone()),
                events: vec!["plugin.report".into()],
                scopes: vec!["plugin:summary-bot".into()],
                channels: vec![AlertChannel::Wake],
            },
        )
        .unwrap();
    fx.store
        .subscribe(
            &fx.home,
            &SubscribeCaller::Owner,
            NewSubscription {
                label: "webhook".into(),
                subscriber: Some("owner".into()),
                events: vec!["plugin.report".into()],
                scopes: vec!["plugin:summary-bot".into()],
                channels: vec![fx.webhook()],
            },
        )
        .unwrap();
    let sender = FakeSender::default();
    fx.pass(&sender);

    fx.store
        .plugin_feed_post(
            &fx.home,
            &credential,
            PluginPostRequest {
                event: "plugin.report".into(),
                project: Some("shop".into()),
                summary: Some("hook only".into()),
                ..Default::default()
            },
        )
        .unwrap();
    fx.pass(&sender);
    assert!(
        sender.wakes.borrow().is_empty(),
        "{:?}",
        sender.wakes.borrow()
    );
    assert_eq!(sender.sent.borrow().len(), 1);
    let body: Value = serde_json::from_slice(&sender.sent.borrow()[0].2).unwrap();
    assert_eq!(body["event"], "plugin.report");
    assert_eq!(body["plugin"], "summary-bot");
    assert_eq!(body["summary"], "hook only");
}
