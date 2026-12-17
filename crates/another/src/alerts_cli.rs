//! `another subscribe` and `another event`: external subagent alerting (public beta,
//! docs/ALERTS.md). The core is in [`another_core::alerts`]; this file is the command line,
//! the HTTP sender and the daemon's dispatcher task.
//!
//! Who may change subscriptions: the owner at a terminal (`--owner`, then a typed yes), or
//! the owner by editing `alerts/subscriptions.json`. An agent name is not authority: an
//! agent may subscribe itself only under `--unguarded-repair`, and then only to what it may
//! read. Facts from outside are emitted by the owner or with an emitter key the owner
//! minted, read from `$ANOTHER_EMIT_KEY` only.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use another_core::alerts::{
    self, AlertChannel, AlertStore, Dispatcher, EmitCaller, ExternalFact, NewSubscription,
    PostOutcome, RetryPolicy, SubscribeCaller, Subscription, SubscriptionChange, WebhookSender,
};
use another_core::{Error, Store};
use clap::{Args, Subcommand};
use tokio_util::sync::CancellationToken;

use crate::cli::emit;

/// The variable an emitter key is read from. Never a flag, so it stays out of argv.
pub const EMIT_KEY_VAR: &str = "ANOTHER_EMIT_KEY";

/// Who acts: an agent (only with --unguarded-repair), or the owner in person.
#[derive(Debug, Args)]
pub struct SubscribeWho {
    /// Act as this agent: name or name@project (default: $ANOTHER_AGENT). A name is
    /// authority only under --unguarded-repair.
    #[arg(long, short = 'a', env = "ANOTHER_AGENT")]
    agent: Option<String>,
    /// Act as the owner. Needs a terminal and a typed yes; ignores --agent.
    #[arg(long)]
    owner: bool,
}

#[derive(Debug, Subcommand)]
pub enum SubscribeCmd {
    /// Subscribe to events through a signed webhook or local channels.
    Add {
        #[command(flatten)]
        who: SubscribeWho,
        /// Short unique name for the subscription.
        #[arg(long)]
        label: String,
        /// Who the alerts are for (a label, default: the caller).
        #[arg(long)]
        subscriber: Option<String>,
        /// Event type (repeat or comma-separate; see `another subscribe types`).
        #[arg(long = "event", short = 'e', value_delimiter = ',', required = true)]
        events: Vec<String>,
        /// Allow a status for one subscribed event (repeat for alternatives).
        #[arg(long = "status", value_name = "EVENT=STATUS")]
        statuses: Vec<String>,
        /// all, agent:NAME, project:SLUG, queue:SCOPE_ID or pr:OWNER/REPO#N (repeat or
        /// comma-separate). An agent defaults to itself.
        #[arg(long = "scope", value_delimiter = ',')]
        scopes: Vec<String>,
        /// Webhook URL: https, or http to a loopback host.
        #[arg(long, requires = "secret_file")]
        webhook: Option<String>,
        /// File holding the HMAC secret (owner-only permissions; never printed).
        #[arg(long, requires = "webhook")]
        secret_file: Option<PathBuf>,
        /// Local delivery channel (repeat or comma-separate).
        #[arg(long = "channel", value_delimiter = ',')]
        native: Vec<NativeChannel>,
    },
    /// List subscriptions with how their deliveries are doing.
    List,
    /// Show one subscription by id or label.
    Show { which: String },
    /// Remove a subscription. Its waiting deliveries are dropped.
    Remove {
        which: String,
        #[command(flatten)]
        who: SubscribeWho,
    },
    /// Stop queueing alerts for a subscription until it is resumed.
    Pause {
        which: String,
        #[command(flatten)]
        who: SubscribeWho,
    },
    /// Start queueing alerts for a paused subscription again.
    Resume {
        which: String,
        #[command(flatten)]
        who: SubscribeWho,
    },
    /// Send one signed `alert.test` to a subscription now and print the outcome.
    Test { which: String },
    /// The delivery log, newest first: time, subscription, event, channel, outcome and
    /// HTTP status. Never a body, URL or secret.
    Log {
        /// Only this subscription (id or label).
        #[arg(long)]
        subscription: Option<String>,
        /// Lines to show (1 to 1000).
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(u32).range(1..=1000))]
        limit: u32,
    },
    /// Run one dispatcher pass now: read new events, queue and deliver what is due. The
    /// daemon does this every few seconds; use it where no daemon runs.
    Flush,
    /// List the event types a subscription may name.
    Types,
}

#[derive(Debug, Clone, Copy, clap::ValueEnum, serde::Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum NativeChannel {
    Inbox,
    Hook,
    Wake,
    Mcp,
}

impl From<NativeChannel> for AlertChannel {
    fn from(channel: NativeChannel) -> Self {
        match channel {
            NativeChannel::Inbox => Self::Inbox,
            NativeChannel::Hook => Self::Hook,
            NativeChannel::Wake => Self::Wake,
            NativeChannel::Mcp => Self::Mcp,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum EventCmd {
    /// Record a fact from outside Another (a lane receipt, a review verdict, a pull
    /// request's CI) so subscriptions can be told. Needs --owner, or an emitter key in
    /// $ANOTHER_EMIT_KEY.
    Emit {
        /// lane.done, lane.failed, lane.blocked, lane.needs_input, review.verdict,
        /// pr.ci_changed or pr.mergeable.
        #[arg(value_name = "TYPE")]
        ty: String,
        #[arg(long)]
        lane: Option<String>,
        #[arg(long)]
        pane: Option<String>,
        /// OWNER/REPO#N, #N or N.
        #[arg(long)]
        pr: Option<String>,
        #[arg(long)]
        head_sha: Option<String>,
        /// One lowercase word, for example success, failure, approve or mergeable.
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        receipt_path: Option<String>,
        /// Emit as the owner (needs a terminal and a typed yes).
        #[arg(long)]
        owner: bool,
    },
    /// Emitter keys: who may emit facts without a terminal.
    #[command(subcommand)]
    Emitter(EmitterCmd),
}

#[derive(Debug, Subcommand)]
pub enum EmitterCmd {
    /// Mint a key for an emitter and print it once (--owner only).
    Add {
        name: String,
        #[arg(long)]
        owner: bool,
    },
    /// List emitters (names only).
    List,
    /// Remove an emitter; its key stops working (--owner only).
    Remove {
        name: String,
        #[arg(long)]
        owner: bool,
    },
}

/// The sender the daemon and the command line use: the shared HTTP client policy, which
/// refuses redirects.
pub struct HttpSender {
    wake: bool,
}

impl WebhookSender for HttpSender {
    fn wake_enabled(&self) -> bool {
        self.wake
    }

    fn wake(&self, store: &Store, agent: &str, line: &str) -> another_core::Tri {
        crate::wake::wake_alert(store, agent, line)
    }

    fn post(
        &self,
        url: &str,
        headers: &[(&str, String)],
        body: &[u8],
        _timeout: Duration,
    ) -> PostOutcome {
        let direct = url
            .parse::<ureq::http::Uri>()
            .ok()
            .and_then(|u| u.host().map(str::to_string))
            .is_some_and(|h| {
                let h = h.trim_start_matches('[').trim_end_matches(']').to_string();
                h.eq_ignore_ascii_case("localhost")
                    || h.parse::<std::net::IpAddr>()
                        .is_ok_and(|ip| ip.is_loopback())
            });
        let agent = ureq::Agent::new_with_config(
            crate::http_client::HttpClient::Webhook { direct }.config(),
        );
        let mut request = agent.post(url);
        for (k, v) in headers {
            request = request.header(*k, v);
        }
        match request.send(body) {
            Ok(resp) => PostOutcome::Status(resp.status().as_u16()),
            // The error text of the HTTP client can name the URL; keep only its kind.
            Err(e) => PostOutcome::Error(error_kind(&e).to_string()),
        }
    }
}

fn error_kind(e: &ureq::Error) -> &'static str {
    match e {
        ureq::Error::Timeout(_) => "timed out",
        ureq::Error::Io(_) => "connection failed",
        ureq::Error::HostNotFound => "host not found",
        ureq::Error::ConnectionFailed => "connection failed",
        ureq::Error::TooManyRedirects | ureq::Error::RedirectFailed => "redirect refused",
        _ => "request failed",
    }
}

fn dispatcher<'a>(home: &'a Path, sender: &'a HttpSender) -> Dispatcher<'a> {
    Dispatcher {
        home,
        sender,
        policy: RetryPolicy::default(),
        jitter: &alerts::system_jitter,
    }
}

/// Whether the command needs an actor: a change made with --agent and not --owner.
pub(crate) fn requires_actor(cmd: &SubscribeCmd) -> bool {
    match cmd {
        SubscribeCmd::Add { who, .. }
        | SubscribeCmd::Remove { who, .. }
        | SubscribeCmd::Pause { who, .. }
        | SubscribeCmd::Resume { who, .. } => !who.owner,
        _ => false,
    }
}

fn caller(
    who: SubscribeWho,
    what: impl FnOnce() -> String,
) -> anyhow::Result<SubscribeCaller<'static>> {
    if who.owner {
        crate::queue_cli::owner_terminal()?;
        crate::queue_cli::owner_confirm(&what())?;
        return Ok(SubscribeCaller::Owner);
    }
    let agent = who.agent.ok_or_else(|| {
        crate::templates::UsageError("no agent: act as the owner with --owner at a terminal".into())
    })?;
    Ok(SubscribeCaller::Agent(agent))
}

fn sub_line(s: &Subscription, health: Option<&alerts::SubscriptionHealth>) -> String {
    let channels: Vec<String> = s
        .channels
        .iter()
        .map(|c| match c {
            AlertChannel::Webhook { url, .. } => {
                format!("webhook {}", another_core::alerts::display_url(url))
            }
            native => native.name().into(),
        })
        .collect();
    let mut line = format!(
        "{}  {}{}  for {}  events {}  scopes {}  {}",
        s.label,
        s.id,
        if s.paused { "  (paused)" } else { "" },
        s.subscriber,
        s.events.join(","),
        s.scopes.join(","),
        channels.join(", ")
    );
    for (event, statuses) in &s.statuses {
        line.push_str(&format!("\n    {event} statuses {}", statuses.join(",")));
    }
    if let Some(h) = health {
        line.push_str(&format!(
            "\n    delivered {}  waiting {}  failed {}",
            h.delivered, h.pending, h.failed
        ));
        if let Some(since) = &h.failing_since {
            line.push_str(&format!("  failing since {since}"));
        }
    }
    line
}

/// A subscription as `list --json` and `show --json` give it: the query of a URL is hidden.
fn public(s: &Subscription) -> Subscription {
    let mut s = s.clone();
    for c in &mut s.channels {
        if let AlertChannel::Webhook { url, .. } = c {
            *url = another_core::alerts::display_url(url);
        }
    }
    s
}

pub fn run_subscribe(
    store: &Store,
    home: &Path,
    cmd: SubscribeCmd,
    json: bool,
) -> anyhow::Result<ExitCode> {
    Ok(match cmd {
        SubscribeCmd::Add {
            who,
            label,
            subscriber,
            events,
            statuses,
            scopes,
            webhook,
            secret_file,
            native,
        } => {
            let mut channels = Vec::new();
            if let (Some(url), Some(secret_file)) = (webhook, secret_file) {
                let secret_file = if secret_file.is_absolute() {
                    secret_file
                } else {
                    std::env::current_dir()?.join(secret_file)
                };
                channels.push(AlertChannel::Webhook { url, secret_file });
            }
            channels.extend(native.into_iter().map(AlertChannel::from));
            if channels.is_empty() {
                return Err(crate::templates::UsageError(
                    "select at least one --channel or --webhook".into(),
                )
                .into());
            }
            let mut filters = BTreeMap::<String, Vec<String>>::new();
            for pair in &statuses {
                let (event, status) = pair.split_once('=').ok_or_else(|| {
                    crate::templates::UsageError("expected --status EVENT=STATUS".into())
                })?;
                let allowed = filters.entry(event.into()).or_default();
                if !allowed.iter().any(|s| s == status) {
                    allowed.push(status.into());
                }
            }
            let input = NewSubscription {
                label,
                subscriber,
                events,
                scopes,
                channels,
            };
            let mut shown = format!(
                "Subscribe as the owner:\n  label    {}\n  events   {}\n  scopes   {}\n  recipient {}\n  channels {}",
                input.label,
                input.events.join(","),
                input.scopes.join(","),
                input.subscriber.as_deref().unwrap_or("owner"),
                input
                    .channels
                    .iter()
                    .map(|c| match c {
                        AlertChannel::Webhook { url, .. } => another_core::alerts::display_url(url),
                        native => native.name().to_owned(),
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            if !filters.is_empty() {
                let summary = filters
                    .iter()
                    .map(|(event, allowed)| {
                        format!(
                            "{}={}",
                            event.escape_default(),
                            allowed.join(",").escape_default()
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                shown.push_str(&format!("\n  statuses {summary}"));
            }
            let caller = caller(who, || shown)?;
            let sub = store.subscribe_with_statuses(home, &caller, input, filters)?;
            emit(json, &public(&sub), |s| {
                format!(
                    "subscribed {} ({}); the daemon delivers, or run another subscribe flush",
                    s.label, s.id
                )
            })
        }
        SubscribeCmd::List => {
            let subs = alerts::load_subscriptions(home)?;
            let health = AlertStore::open_read_only(home)?
                .map(|a| a.health())
                .transpose()?
                .unwrap_or_default();
            if json {
                let rows: Vec<serde_json::Value> = subs
                    .iter()
                    .map(|s| {
                        serde_json::json!({
                            "subscription": public(s),
                            "health": health.get(&s.id).cloned().unwrap_or_default(),
                        })
                    })
                    .collect();
                emit(true, &rows, |_| String::new())
            } else {
                emit(false, &subs, |subs| {
                    if subs.is_empty() {
                        return "no subscriptions (docs/ALERTS.md)".into();
                    }
                    subs.iter()
                        .map(|s| sub_line(s, health.get(&s.id)))
                        .collect::<Vec<_>>()
                        .join("\n")
                })
            }
        }
        SubscribeCmd::Show { which } => {
            let sub = alerts::find_subscription(home, &which)?;
            emit(json, &public(&sub), |s| sub_line(s, None))
        }
        SubscribeCmd::Remove { which, who } => {
            change(store, home, which, who, SubscriptionChange::Remove, json)?
        }
        SubscribeCmd::Pause { which, who } => {
            change(store, home, which, who, SubscriptionChange::Pause, json)?
        }
        SubscribeCmd::Resume { which, who } => {
            change(store, home, which, who, SubscriptionChange::Resume, json)?
        }
        SubscribeCmd::Test { which } => {
            let sender = HttpSender { wake: true };
            let line = dispatcher(home, &sender).test(store, &which)?;
            let ok = line.outcome == "delivered";
            let _printed = emit(json, &line, |l| {
                format!(
                    "{}  {}  HTTP {}",
                    l.subscription,
                    l.outcome,
                    l.http_status.map_or("-".to_string(), |s| s.to_string())
                )
            });
            if ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        SubscribeCmd::Log {
            subscription,
            limit,
        } => {
            // A removed subscription's lines are still readable by id.
            let id = subscription.map(|which| {
                alerts::find_subscription(home, &which)
                    .map(|s| s.id)
                    .unwrap_or(which)
            });
            let lines = match AlertStore::open_read_only(home)? {
                Some(a) => a.log(id.as_deref(), limit)?,
                None => Vec::new(),
            };
            emit(json, &lines, |lines| {
                lines
                    .iter()
                    .map(|l| {
                        format!(
                            "{}  {}  {}  {}  {}  attempt {}  {}  HTTP {}",
                            l.at,
                            l.subscription,
                            l.event,
                            l.event_id,
                            l.channel,
                            l.attempt,
                            l.outcome,
                            l.http_status.map_or("-".to_string(), |s| s.to_string())
                        )
                    })
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        }
        SubscribeCmd::Flush => {
            let sender = HttpSender { wake: true };
            let report = dispatcher(home, &sender).pass(store)?;
            emit(json, &report, |r| {
                let mut text = format!(
                    "read {} events, queued {}, delivered {}, retrying {}, failed {}, deferred {}",
                    r.events_read, r.queued, r.delivered, r.retried, r.failed, r.deferred
                );
                for p in &r.problems {
                    text.push_str(&format!("\nproblem: {p}"));
                }
                text
            })
        }
        SubscribeCmd::Types => {
            let types: Vec<serde_json::Value> = alerts::ALERT_TYPES
                .iter()
                .map(|(t, d)| {
                    serde_json::json!({
                        "type": t,
                        "meaning": d,
                        "emittable": alerts::EMIT_TYPES.contains(t),
                    })
                })
                .collect();
            emit(json, &types, |_| {
                alerts::ALERT_TYPES
                    .iter()
                    .map(|(t, d)| format!("{t:<18} {d}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        }
    })
}

fn change(
    store: &Store,
    home: &Path,
    which: String,
    who: SubscribeWho,
    change: SubscriptionChange,
    json: bool,
) -> anyhow::Result<ExitCode> {
    let verb = match change {
        SubscriptionChange::Remove => "Remove",
        SubscriptionChange::Pause => "Pause",
        SubscriptionChange::Resume => "Resume",
    };
    let caller = caller(who, || {
        format!("{verb} the subscription {which} as the owner")
    })?;
    let sub = store.change_subscription(home, &caller, &which, change)?;
    Ok(emit(json, &public(&sub), |s| {
        format!("{} {} ({})", change.as_str(), s.label, s.id)
    }))
}

pub fn run_event(
    store: &Store,
    home: &Path,
    cmd: EventCmd,
    json: bool,
) -> anyhow::Result<ExitCode> {
    Ok(match cmd {
        EventCmd::Emit {
            ty,
            lane,
            pane,
            pr,
            head_sha,
            status,
            receipt_path,
            owner,
        } => {
            let fact = ExternalFact {
                lane,
                pane,
                pr,
                head_sha,
                status,
                receipt_path,
            };
            let caller = if owner {
                crate::queue_cli::owner_terminal()?;
                crate::queue_cli::owner_confirm(&format!("Emit {ty} as the owner"))?;
                EmitCaller::Owner
            } else {
                match std::env::var(EMIT_KEY_VAR) {
                    Ok(key) if !key.trim().is_empty() => EmitCaller::Key(key),
                    _ => {
                        return Err(Error::Forbidden(format!(
                            "no emitter key: set {EMIT_KEY_VAR} to a key from `another event emitter add NAME --owner`, or emit as the owner with --owner at a terminal"
                        ))
                        .into())
                    }
                }
            };
            let event_id = store.emit_external(home, &caller, &ty, fact)?;
            emit(
                json,
                &serde_json::json!({"event_id": event_id, "type": ty}),
                |v| {
                    format!(
                        "emitted {} ({})",
                        v["type"].as_str().unwrap_or(""),
                        v["event_id"].as_str().unwrap_or("")
                    )
                },
            )
        }
        EventCmd::Emitter(EmitterCmd::Add { name, owner }) => {
            owner_only(owner, &format!("Mint an emitter key for {name}"))?;
            let key = AlertStore::open(home)?.add_emitter(&name, store.now())?;
            emit(json, &key, |k| {
                format!(
                    "emitter {} added. Its key, shown once:\n{}\nGive it to the emitter in {EMIT_KEY_VAR}; never put it in argv or a log.",
                    k.name, k.key
                )
            })
        }
        EventCmd::Emitter(EmitterCmd::List) => {
            let list = match AlertStore::open_read_only(home)? {
                Some(a) => a.emitters()?,
                None => Vec::new(),
            };
            let rows: Vec<serde_json::Value> = list
                .iter()
                .map(|(n, at)| serde_json::json!({"name": n, "created_at": at}))
                .collect();
            emit(json, &rows, |_| {
                if list.is_empty() {
                    return "no emitters".into();
                }
                list.iter()
                    .map(|(n, at)| format!("{n}  added {at}"))
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        }
        EventCmd::Emitter(EmitterCmd::Remove { name, owner }) => {
            owner_only(
                owner,
                &format!("Remove the emitter {name}; its key stops working"),
            )?;
            AlertStore::open(home)?.remove_emitter(&name)?;
            emit(json, &serde_json::json!({"removed": name}), |_| {
                format!("emitter {name} removed")
            })
        }
    })
}

fn owner_only(owner: bool, what: &str) -> anyhow::Result<()> {
    if !owner {
        return Err(Error::Forbidden(
            "emitter keys are the owner's alone: run the command with --owner at a terminal".into(),
        )
        .into());
    }
    crate::queue_cli::owner_terminal()?;
    crate::queue_cli::owner_confirm(what)
}

/// Run the dispatcher every `every` until cancelled, on the blocking pool. A pass that
/// fails is logged and the next one runs; delivery never touches a command's own work.
pub fn spawn_alerter(
    store: Store,
    home: PathBuf,
    every: Duration,
    ct: CancellationToken,
    wake: bool,
) {
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(every);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = ct.cancelled() => break,
                _ = tick.tick() => {
                    let store = store.clone();
                    let home = home.clone();
                    let pass = tokio::task::spawn_blocking(move || {
                        let sender = HttpSender { wake };
                        dispatcher(&home, &sender).pass(&store)
                    })
                    .await;
                    match pass {
                        Ok(Ok(r)) => {
                            if r.delivered + r.failed + r.retried > 0 {
                                tracing::info!(
                                    delivered = r.delivered,
                                    retrying = r.retried,
                                    failed = r.failed,
                                    deferred = r.deferred,
                                    "alerts"
                                );
                            }
                            for p in r.problems {
                                tracing::warn!(problem = %p, "alerts");
                            }
                        }
                        Ok(Err(e)) => tracing::warn!(error = %format!("{e:#}"), "alert pass failed"),
                        Err(e) => {
                            tracing::warn!(error = %e, "alert task failed; alert delivery stopped");
                            break;
                        }
                    }
                }
            }
        }
    });
}
