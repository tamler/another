//! MCP surface: a small set of tools over the core store, served by `rmcp`.

use crate::adapter_stdio::{valid_request_id, Operation, Session};
use crate::alerts_cli::NativeChannel;
use crate::reap::{self, OrphanReport, ReapPlan};
use crate::remote::{self, RemotePeer};
use another_core::alerts::{AlertChannel, NewSubscription, SubscribeCaller, Subscription};
use another_core::{
    AckOutcome, AcquireHolds, ActivityFeed, ActivityKind, ActivityQuery, ActivitySummary, Agent,
    AuditRecord, DoneItem, HeartbeatReport, Hold, HoldConflict, HoldFilter, Importance, Inbox,
    InboxQuery, LeaseMode, LeaseOutcome, Message, NewRequest, PointerKind, Program, Project,
    ProposeItem, QueueCaller, QueueFilter, QueueItem, QueueKind, QueueNext, QueueState,
    RegisterAgent, RegisterResource, ReleaseItem, Reply, Request, RequestAction, RequestUpdate,
    Resource, ResourceFilter, ResourceKind, ResourceRef, SendMessage, SessionInfo, SessionPhase,
    Since, Store, Thread, ThreadSummary,
};
use rmcp::handler::server::router::tool::ToolRouter;
use rmcp::handler::server::tool::ToolCallContext;
use rmcp::handler::server::wrapper::Parameters;
use rmcp::model::{CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock};
use rmcp::service::RequestContext;
use rmcp::{tool, tool_handler, tool_router, ErrorData, Json, RoleServer, ServerHandler};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use std::sync::{Arc, Mutex};

#[derive(Clone)]
pub struct AnotherMcp {
    store: Store,
    tool_router: ToolRouter<Self>,
    policy: McpPolicy,
    actor_session: Arc<Mutex<ActorBinding>>,
}

enum ActorBinding {
    Unjoined,
    Joined(Arc<Session>),
    Closed,
}

#[derive(Clone, Debug, Eq, PartialEq)]
enum McpPolicy {
    Guarded,
    ReadyWork { scope: Option<String> },
    Joined,
    Joinable,
    LegacyRepair,
}

impl McpPolicy {
    fn allows(&self, name: &str) -> bool {
        if matches!(name, "another_subscribe" | "another_alerts" | "another_ask") {
            return matches!(self, Self::Joined | Self::Joinable);
        }
        match self {
            Self::Guarded => matches!(name, "another_identity" | "another_lease"),
            Self::ReadyWork { .. } => {
                matches!(name, "another_identity" | "another_lease" | "another_ready")
            }
            Self::Joined => matches!(name, "another_identity" | "another_actor_event"),
            Self::Joinable => matches!(
                name,
                "another_identity" | "another_actor_event" | "another_join" | "another_ping"
            ),
            Self::LegacyRepair => !matches!(
                name,
                "another_ready" | "another_actor_event" | "another_join" | "another_ping"
            ),
        }
    }
}

type ToolResult<T> = Result<Json<T>, String>;

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct AskArgs {
    /// Recipient agent address.
    to: String,
    /// Subject line.
    subject: String,
    /// Question body.
    body: String,
    /// Seconds to wait for the first reply (default 30, clamped to 300).
    wait_seconds: Option<u64>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct SubscribeRequest {
    label: String,
    events: Vec<String>,
    #[serde(default)]
    scopes: Vec<String>,
    /// Defaults to MCP delivery.
    channels: Option<Vec<NativeChannel>>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct ActorEventRequest {
    event: Operation,
    /// Reuse for a retry of the same write. The server generates one if omitted.
    request_id: Option<String>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct JoinArgs {
    name: String,
    away_after: Option<i64>,
}

enum ToolErr {
    Core(another_core::Error),
    SinceCursor(another_core::Error),
    SinceTime(another_core::Error),
}

impl From<another_core::Error> for ToolErr {
    fn from(err: another_core::Error) -> Self {
        Self::Core(err)
    }
}

fn tool_error(e: &ToolErr) -> String {
    let core = match e {
        ToolErr::Core(err) | ToolErr::SinceCursor(err) | ToolErr::SinceTime(err) => err,
    };
    let mut body = serde_json::json!({ "error": core.body() });
    let hint = match e {
        ToolErr::SinceCursor(_) => {
            Some("Pass since as bare seconds like 3600, a duration like 1h or 1d, an RFC 3339 time, or an event id from next_since.")
        }
        ToolErr::SinceTime(_) => {
            Some("Pass since as bare seconds like 3600, a duration like 24h, or an RFC 3339 time.")
        }
        ToolErr::Core(another_core::Error::Ambiguous(_)) => {
            Some("Pass the agent as name@project so it is unambiguous.")
        }
        ToolErr::Core(another_core::Error::NotFound(m))
            if m.contains("agent") || m.contains("no client") =>
        {
            Some("Register the agent with register_agent, or check the name. Hosted grants are approved with `another oauth approve`.")
        }
        // Before the agent hint: "an agent description must be one line" names no address.
        ToolErr::Core(another_core::Error::Invalid(m))
            if m.contains("must be one line of text") || m.contains("text-direction") =>
        {
            Some("Send this field as one line: no line breaks, tabs, other control characters or text-direction characters.")
        }
        ToolErr::Core(another_core::Error::Invalid(m)) if m.contains("agent") => {
            Some("Pass agent as name or name@project. On a hosted connection, omit agent.")
        }
        ToolErr::Core(another_core::Error::Forbidden(_)) => {
            Some("This connection can only act as its own agent, inside its project globs.")
        }
        ToolErr::Core(_) => None,
    };
    if let Some(hint) = hint {
        body["error"]["hint"] = serde_json::json!(hint);
    }
    body.to_string()
}

impl AnotherMcp {
    pub fn new(store: Store) -> Self {
        Self::with_policy(store, false)
    }

    /// Explicit operator repair surface for legacy records, outside guarded participation.
    pub fn legacy_repair(store: Store) -> Self {
        Self::with_policy(store, true)
    }

    pub fn with_policy(store: Store, legacy_repair: bool) -> Self {
        Self::with_surface(
            store,
            if legacy_repair {
                McpPolicy::LegacyRepair
            } else {
                McpPolicy::Guarded
            },
        )
    }

    /// Read-only catalog used only by the explicit local stdio ready-work mode.
    pub(crate) fn ready_work_stdio(store: Store, scope: Option<String>) -> Self {
        Self::with_surface(store, McpPolicy::ReadyWork { scope })
    }

    pub(crate) fn joined_stdio(store: Store, session: Arc<Session>) -> Self {
        let mut service = Self::with_surface(store, McpPolicy::Joined);
        service.actor_session = Arc::new(Mutex::new(ActorBinding::Joined(session)));
        service
    }

    pub(crate) fn joinable_stdio(store: Store) -> Self {
        Self::with_surface(store, McpPolicy::Joinable)
    }

    pub(crate) fn close_joined(&self) -> anyhow::Result<()> {
        let binding = {
            let mut binding = self
                .actor_session
                .lock()
                .map_err(|_| anyhow::anyhow!("actor session lock failed"))?;
            std::mem::replace(&mut *binding, ActorBinding::Closed)
        };
        if let ActorBinding::Joined(session) = binding {
            session.close()?;
        }
        Ok(())
    }

    fn current_actor(&self) -> Result<Option<Arc<Session>>, String> {
        let binding = self
            .actor_session
            .lock()
            .map_err(|_| "actor session lock failed")?;
        match &*binding {
            ActorBinding::Joined(session) => Ok(Some(session.clone())),
            _ => Ok(None),
        }
    }

    fn with_surface(store: Store, policy: McpPolicy) -> Self {
        let mut tool_router = Self::tool_router();
        // Name-selected mutation needs the explicit repair handle in core too.
        let store = if policy == McpPolicy::LegacyRepair {
            store.unguarded_repair()
        } else {
            store
        };
        for tool in tool_router.list_all() {
            if !policy.allows(tool.name.as_ref()) {
                tool_router.disable_route(tool.name);
            }
        }
        Self {
            store,
            tool_router,
            policy,
            actor_session: Arc::new(Mutex::new(ActorBinding::Unjoined)),
        }
    }

    /// Run a store call off the async runtime; errors become structured tool errors.
    async fn run<T, F>(&self, f: F) -> ToolResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Store) -> another_core::Result<T> + Send + 'static,
    {
        self.run_tool(move |s| f(s).map_err(ToolErr::Core)).await
    }

    /// Run a tool handler with typed error context so hints key off the failing parser/field.
    async fn run_tool<T, F>(&self, f: F) -> ToolResult<T>
    where
        T: Send + 'static,
        F: FnOnce(&Store) -> Result<T, ToolErr> + Send + 'static,
    {
        let store = self.store.clone();
        match tokio::task::spawn_blocking(move || f(&store)).await {
            Ok(Ok(v)) => Ok(Json(v)),
            Ok(Err(e)) => Err(tool_error(&e)),
            Err(e) => Err(
                serde_json::json!({ "error": { "code": "internal", "message": e.to_string() } })
                    .to_string(),
            ),
        }
    }
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct EnsureProjectArgs {
    /// Absolute path of the project (repository) root.
    pub path: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct RegisterAgentArgs {
    /// Agent name, unique on this machine (letters, digits, '-', '_', '.').
    pub name: String,
    /// The program running this agent.
    pub program: Program,
    /// Absolute project path; lets the same name exist per project as `name@project`.
    pub project: Option<String>,
    /// Model identifier, if known. One line of at most 200 bytes: no line breaks, tabs or
    /// control characters.
    pub model: Option<String>,
    /// Short description of what this agent is working on. One line of at most 4096 bytes:
    /// no line breaks, tabs or control characters.
    pub description: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct SendMessageArgs {
    /// Sender: your agent name (or `name@project`).
    pub from: String,
    /// Recipients. Optional when replying (defaults to the original sender).
    #[serde(default)]
    pub to: Vec<String>,
    #[serde(default)]
    pub cc: Vec<String>,
    /// Required for new messages; replies default to "Re: <original subject>".
    pub subject: Option<String>,
    pub body: String,
    /// low | normal | high | urgent (default normal).
    pub importance: Option<Importance>,
    /// Ask recipients to explicitly acknowledge.
    #[serde(default)]
    pub ack_required: bool,
    /// Message id to reply to; the reply joins its thread.
    pub reply_to: Option<String>,
    /// When replying without explicit recipients, reply to everyone on the original.
    #[serde(default)]
    pub reply_all: bool,
    /// Also open a request (owned work item) that recipients can claim.
    #[serde(default)]
    pub create_request: bool,
    /// For requests: mark stale if not done within this many seconds.
    pub due_in_seconds: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WhatsNewArgs {
    /// Agent to catch up as (`name` or `name@project`). On a hosted connection, omit this.
    pub agent: Option<String>,
    /// Activity window: bare seconds like `3600`, a duration like `1d`, an RFC 3339 time, or an event id. Default: the last day. Unread mail is included either way.
    pub since: Option<String>,
    /// Maximum items in each section (default 10, at most 20).
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct FetchInboxArgs {
    pub agent: String,
    /// Only unread messages (default true).
    pub unread_only: Option<bool>,
    /// Only high/urgent messages.
    #[serde(default)]
    pub urgent_only: bool,
    /// Maximum messages to return (default 20).
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ThreadsArgs {
    /// Return every message in this thread.
    pub thread_id: Option<String>,
    /// Otherwise list threads this agent is part of.
    pub agent: Option<String>,
    pub limit: Option<u32>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ThreadsOut {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub thread: Option<Thread>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threads: Option<Vec<ThreadSummary>>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct AcknowledgeArgs {
    pub agent: String,
    pub message_ids: Vec<String>,
    /// true: mark read and acknowledged (default); false: mark read without acknowledging.
    /// Both values change delivery state for the acting recipient only.
    pub ack: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ClaimRequestArgs {
    pub agent: String,
    pub request_id: String,
    /// claim (default) | release | complete | cancel.
    pub action: Option<RequestAction>,
    /// Completion or cancellation note of at most 16384 bytes; on completion it is mailed
    /// to the requester.
    pub note: Option<String>,
    /// On claim: new due time, in seconds from now.
    pub due_in_seconds: Option<i64>,
}

#[derive(Debug, Clone, Copy, Default, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum HoldAction {
    #[default]
    Acquire,
    Check,
    Renew,
    Release,
    List,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HoldPathsArgs {
    pub agent: String,
    /// acquire (default) | check | renew | release | list.
    #[serde(default)]
    pub action: HoldAction,
    /// Project absolute path or slug (required for acquire/check and for release with
    /// paths, where it is the directory relative paths start from; filters list).
    pub project: Option<String>,
    /// Paths or globs relative to the project root (acquire/check). With release: the files
    /// or directories you are done with; your holds on them are released. Each is at most
    /// 4096 bytes on acquire.
    #[serde(default)]
    pub paths: Vec<String>,
    /// Renew/release only these holds (default: all of the agent's holds).
    #[serde(default)]
    pub hold_ids: Vec<String>,
    /// Checkout seconds (default 120, clamped to 30..86400).
    pub ttl_seconds: Option<i64>,
    /// Exclusive holds (default) conflict with any overlapping hold; shared ones only with exclusive.
    pub exclusive: Option<bool>,
    /// Why you hold these paths (acquire), shown to other agents. One line of at most 1024
    /// bytes: no line breaks, tabs or control characters.
    pub reason: Option<String>,
    /// Allow a pattern covering the whole project (`**`, the project root, `**/*.rs`).
    /// Refused by default because it blocks every other agent in the checkout.
    #[serde(default)]
    pub repo_wide: bool,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Debug, Default, Serialize, JsonSchema)]
pub struct HoldPathsOut {
    pub granted: Vec<Hold>,
    pub conflicts: Vec<HoldConflict>,
    /// Overlapping holds on other nodes (same project name): warnings, never blocking.
    pub warnings: Vec<HoldConflict>,
    /// Overlapping holds on other nodes found but not listed in `warnings` (it lists ten).
    #[serde(skip_serializing_if = "is_zero")]
    pub warnings_more: u32,
    /// Holds on other nodes that were not compared, by node: that comparison stops at a
    /// fixed amount of work. They may overlap; they never block.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub not_compared: Vec<another_core::NotCompared>,
    pub renewed: Vec<Hold>,
    pub released: Vec<String>,
    pub holds: Vec<Hold>,
    /// Release with paths: why a path released nothing (nothing of yours is held there, or
    /// it lies inside a wider hold of yours).
    pub notes: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct HeartbeatArgs {
    pub agent: String,
    /// Session is starting: records a session.started event.
    #[serde(default)]
    pub start: bool,
    /// Deprecated compatibility field. Session end always releases resource leases.
    #[serde(default)]
    pub keep_resources: bool,
    /// Session is ending: release all holds and mark the agent offline.
    #[serde(default)]
    pub end: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ActivityFeedArgs {
    /// Start point: duration (bare seconds, 30m, 2h, 1d), RFC 3339 time, or an event id cursor.
    /// Omit for the most recent items.
    pub since: Option<String>,
    /// Maximum items (default 50, max 500).
    pub limit: Option<u32>,
    /// Only these categories.
    #[serde(default)]
    pub kinds: Vec<ActivityKind>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ActivitySummarizeArgs {
    /// Window start: duration (bare seconds, 30m, 2h, 1d), RFC 3339 time, or event id. Default 1h.
    pub since: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct WorkBoardArgs {
    /// Only this project (slug or absolute path) and sibling checkouts of its repository.
    /// Required on a remote or hosted connection, and must be inside its project globs.
    pub project: Option<String>,
    /// Window for recent and stopped edits: bare seconds like `3600`, a duration like `24h` or an RFC 3339 time.
    /// Default: the last 24 hours.
    pub since: Option<String>,
    /// Items per list (default 20, at most 200).
    pub limit: Option<u32>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResourceRegisterArgs {
    pub agent: String,
    pub kind: ResourceKind,
    /// Identity on this machine, e.g. `ollama@11434`, `vite@5173`, `tcp:127.0.0.1:5432`,
    /// `metal:0`. One line: no line breaks, tabs or control characters.
    pub name: String,
    /// How to reach it, e.g. `http://127.0.0.1:11434`. One line: no line breaks, tabs or
    /// control characters. At most 2 KiB.
    pub endpoint: Option<String>,
    /// Listening port (derived from name/endpoint when omitted).
    pub port: Option<u16>,
    /// Process id (enables orphan matching and human-approved reaping).
    pub pid: Option<u32>,
    /// Project absolute path or slug.
    pub project: Option<String>,
    /// What it is for, shown to other agents. One line: no line breaks, tabs or control
    /// characters. At most 1 KiB.
    pub purpose: Option<String>,
    /// Exclusive resources cannot be borrowed by others (default: shared).
    #[serde(default)]
    pub exclusive: bool,
    /// Checkout seconds (default 120, clamped to 30..86400); renew exact subjects explicitly.
    pub ttl_seconds: Option<i64>,
    /// Free-form object: model, backend (metal|mlx|cpu|cuda), estimated_bytes, cmdline, ...
    /// At most 64 KiB as JSON.
    pub metadata: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResourceFindArgs {
    pub kind: Option<ResourceKind>,
    /// Case-insensitive substring of name, endpoint or purpose (e.g. `ollama`, `5173`).
    pub query: Option<String>,
    /// Project absolute path or slug.
    pub project: Option<String>,
    #[serde(default)]
    pub include_released: bool,
    /// Only resources owned by this node (default includes other nodes' resources).
    #[serde(default)]
    pub local_only: bool,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ResourcesOut {
    pub resources: Vec<Resource>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResourceBorrowArgs {
    pub agent: String,
    /// Resource id, or `kind:name` such as `model_server:ollama@11434`.
    pub resource: String,
    pub ttl_seconds: Option<i64>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResourceReleaseArgs {
    pub agent: String,
    /// Resource id, or `kind:name`.
    pub resource: String,
    /// Owner only: the resource has been shut down; end every lease and mark it released.
    #[serde(default)]
    pub stopped: bool,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResourceHeartbeatArgs {
    pub agent: String,
    /// Renew only these (ids or `kind:name`); default: all of the agent's leases.
    #[serde(default)]
    pub resources: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct OrphansListArgs {
    /// Also scan for listening processes no registered resource accounts for (default true).
    pub scan: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct ResourceReapArgs {
    pub agent: String,
    /// Resource id, `kind:name`, or `pid:N` for an unregistered listener.
    pub target: String,
    /// Why it should be reaped (shown to the human).
    pub reason: Option<String>,
    /// Grace period to evaluate against (default 600 seconds).
    pub grace_seconds: Option<i64>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ReapRequestOut {
    pub plan: ReapPlan,
    /// Always false: agents cannot reap. A human runs the command below.
    pub executed: bool,
    pub human_command: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueueProposeArgs {
    /// The proposing agent (`name` or `name@project`).
    pub agent: String,
    /// One line, up to 200 characters.
    pub title: String,
    /// Details, up to 10,000 bytes.
    pub body: Option<String>,
    /// The scope id the work belongs to, for example `M1`.
    pub scope: Option<String>,
    /// The done condition: what must be true for the item to be finished.
    pub done_when: Option<String>,
    /// work (default) | security | data_loss. A keyed delegate may admit the last two; they are listed for the owner afterwards.
    pub kind: Option<QueueKind>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueueNextArgs {
    pub agent: String,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum QueueUpdateAction {
    Note,
    Release,
    Handoff,
    Done,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueueUpdateArgs {
    pub agent: String,
    /// The item: its number (`Q12`) or its id.
    pub item: String,
    /// note | release | handoff | done. release, handoff and done are the claimer's.
    pub action: QueueUpdateAction,
    /// The note (required for note; optional for release and handoff).
    pub note: Option<String>,
    /// handoff: the agent the item goes to; it takes it with queue_next.
    pub to: Option<String>,
    /// done: what was done, up to 500 characters.
    pub summary: Option<String>,
    /// done: pr | commit | file.
    pub pointer_kind: Option<PointerKind>,
    /// done: the pull request number or https URL, the commit hash, or the file path.
    pub pointer: Option<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
pub struct QueueListArgs {
    /// The agent `mine` refers to.
    pub agent: Option<String>,
    /// Only items the agent proposed or holds.
    #[serde(default)]
    pub mine: bool,
    /// proposed | ready | claimed | done. Default: ready and claimed.
    pub state: Option<QueueState>,
    /// Only items with this scope id.
    pub scope: Option<String>,
    /// Return this one item (its number or id) with its history.
    pub item: Option<String>,
    /// Maximum items (default 100).
    pub limit: Option<u32>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct QueueListOut {
    pub items: Vec<QueueItem>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ReadyWorkArgs {
    /// Optional queue scope. A connection restricted by the operator uses its configured scope.
    pub scope: Option<String>,
    /// Maximum summaries to return (default 20; valid range 1..=50).
    #[schemars(range(min = 1, max = 50))]
    pub limit: Option<u32>,
}

#[derive(Debug, Serialize, JsonSchema)]
pub struct ReadyWorkOut {
    pub items: Vec<another_core::ReadyWorkSummary>,
}

fn resource_ref(raw: &str) -> another_core::Result<ResourceRef> {
    ResourceRef::parse(raw)
}

/// A project named by a **local** caller, spelled the way the CLI and hooks store it: an
/// absolute path is resolved through symlinks and to its on-disk form (macOS `/var` is
/// `/private/var`; Windows short names and `\\?\`), so one directory stays one project
/// whichever entry point names it. A slug, or a path that cannot be resolved, is kept.
///
/// A remote caller's (`scope` set) project is kept exactly as given: `remote::authorize`
/// checked that string against the token's project globs, and following a symlink could
/// lead outside them.
fn local_project(store: &Store, raw: String, remote: bool) -> String {
    if remote || !std::path::Path::new(&raw).is_absolute() {
        return raw;
    }
    crate::cli::project_dir(store, std::path::Path::new(&raw)).unwrap_or(raw)
}

#[tool_router(router = tool_router)]
impl AnotherMcp {
    #[tool(
        description = "Join this local stdio connection as one actor and return its private credential path and onboarding instruction."
    )]
    async fn another_join(
        &self,
        Parameters(args): Parameters<JoinArgs>,
    ) -> ToolResult<serde_json::Value> {
        let store = self.store.clone();
        let binding = self.actor_session.clone();
        tokio::task::spawn_blocking(move || {
            let mut binding = binding
                .lock()
                .map_err(|_| "actor session lock failed".to_owned())?;
            match &*binding {
                ActorBinding::Closed => return Err("this connection has closed".into()),
                ActorBinding::Joined(session) => {
                    session.touch().map_err(|e| e.to_string())?;
                    return Err("this connection already has an actor".into());
                }
                ActorBinding::Unjoined => {}
            }
            let session =
                Session::enroll(store, &args.name, args.away_after).map_err(|e| e.to_string())?;
            let response = session.onboarding().map_err(|e| e.to_string());
            *binding = ActorBinding::Joined(Arc::new(session));
            response.map(Json)
        })
        .await
        .map_err(|e| e.to_string())?
    }

    #[tool(description = "Refresh the joined actor's presence clock.")]
    async fn another_ping(&self) -> ToolResult<serde_json::Value> {
        let session = self
            .current_actor()?
            .ok_or("NO_ACTOR: call another_join first")?;
        tokio::task::spawn_blocking(move || {
            session.touch().map_err(|e| e.to_string())?;
            Ok(Json(serde_json::json!({})))
        })
        .await
        .map_err(|e| e.to_string())?
    }

    #[tool(
        description = "Send a question from this joined local actor and wait for the first reply in that thread. Returns the reply or ASK_TIMEOUT (leaving the question in the thread)."
    )]
    async fn another_ask(
        &self,
        Parameters(args): Parameters<AskArgs>,
    ) -> ToolResult<serde_json::Value> {
        let session = self.current_actor()?.ok_or_else(|| {
            tool_error(&ToolErr::Core(another_core::Error::Forbidden(
                "NO_ACTOR: call another_join first".into(),
            )))
        })?;
        let store = session.store();
        let proof = session.proof();
        let wait_secs = args
            .wait_seconds
            .unwrap_or(30)
            .min(another_core::MAX_WAIT_SECONDS);
        let send_store = store.clone();
        let send_proof = proof.clone();
        let to = args.to;
        let subject = args.subject;
        let body = args.body;
        let sent = tokio::task::spawn_blocking(move || -> anyhow::Result<(String, String)> {
            let request_id = another_core::crypto::request_nonce()?;
            let resp = send_store.agent_contract(another_core::AgentEnvelope {
                major: 1,
                minor: 0,
                request_id,
                required_features: Vec::new(),
                operation: another_core::AgentOperation::Compatibility {
                    actor: send_proof,
                    action: another_core::CompatibilityAction::Send {
                        to: vec![to],
                        subject,
                        body,
                        create_request: false,
                        due_in_seconds: None,
                    },
                },
            })?;
            let proj = &resp["result"]["projection"];
            let qid = proj["message_id"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("send returned no message_id"))?
                .to_string();
            let tid = proj["thread_id"].as_str().unwrap_or(&qid).to_string();
            Ok((qid, tid))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| match e.downcast_ref::<another_core::Error>() {
            Some(core) => serde_json::json!({ "error": core.body() }).to_string(),
            None => e.to_string(),
        })?;
        let (question_id, thread_id) = sent;
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(wait_secs);
        loop {
            let poll_store = store.clone();
            let poll_proof = proof.clone();
            let tid = thread_id.clone();
            let qid = question_id.clone();
            let reply = tokio::task::spawn_blocking(move || {
                poll_store.actor_thread_reply_after(&poll_proof, &tid, &qid)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| serde_json::json!({ "error": e.body() }).to_string())?;
            if let Some(msg) = reply {
                return Ok(Json(serde_json::json!({
                    "question_id": question_id,
                    "thread_id": thread_id,
                    "reply": msg,
                })));
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(serde_json::json!({
                    "error": {
                        "code": "ASK_TIMEOUT",
                        "message": format!("no reply received within {wait_secs}s"),
                        "question_id": question_id,
                        "thread_id": thread_id,
                    }
                })
                .to_string());
            }
            tokio::time::sleep(remaining.min(std::time::Duration::from_millis(250))).await;
        }
    }

    #[tool(
        description = "Subscribe this joined local actor to alerts. Scopes default to the actor and channels default to MCP."
    )]
    async fn another_subscribe(
        &self,
        Parameters(args): Parameters<SubscribeRequest>,
    ) -> ToolResult<Subscription> {
        let session = self
            .current_actor()?
            .ok_or("NO_ACTOR: call another_join first")?;
        tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let (store, proof, home) = session.alert_access()?;
            let caller = SubscribeCaller::Actor(proof);
            let channels = args.channels.unwrap_or_else(|| vec![NativeChannel::Mcp]);
            let sub = store.subscribe(
                home,
                &caller,
                NewSubscription {
                    label: args.label,
                    subscriber: None,
                    events: args.events,
                    scopes: args.scopes,
                    channels: channels.into_iter().map(AlertChannel::from).collect(),
                },
            )?;
            Ok(Json(sub))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
    }

    #[tool(
        description = "Read and consume up to 20 alerts queued for this joined local actor's MCP channel."
    )]
    async fn another_alerts(&self) -> ToolResult<Vec<serde_json::Value>> {
        let session = self
            .current_actor()?
            .ok_or("NO_ACTOR: call another_join first")?;
        tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            let (store, proof, home) = session.alert_access()?;
            Ok(Json(store.take_actor_alerts(
                home,
                proof,
                &AlertChannel::Mcp,
            )?))
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
    }

    #[tool(description = "Show this connection's actor coverage. No name can select an actor.")]
    async fn another_identity(&self) -> ToolResult<serde_json::Value> {
        if let Some(session) = self.current_actor()? {
            let session = tokio::task::spawn_blocking(move || {
                session.touch()?;
                Ok::<_, anyhow::Error>(session)
            })
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| e.to_string())?;
            return Ok(Json(serde_json::json!({
                "contract": "another.agent/1",
                "actor": session.identity(),
                "coverage": "one joined local stdio connection"
            })));
        }
        Ok(Json(
            serde_json::json!({"contract":"another.agent/1", "actor":null, "coverage":"NO_ACTOR: this MCP connection has no private per-actor binding; use the authenticated integration channel"}),
        ))
    }

    #[tool(
        description = "Act as this joined local stdio connection. Operations: heartbeat, status, work, progress, inbox, send, acknowledge. Use another_identity for the canonical actor address."
    )]
    async fn another_actor_event(
        &self,
        Parameters(args): Parameters<ActorEventRequest>,
    ) -> ToolResult<serde_json::Value> {
        let session = self.current_actor()?.ok_or_else(|| {
            tool_error(&ToolErr::Core(another_core::Error::Forbidden(
                "NO_ACTOR: this MCP connection has no private per-actor binding".into(),
            )))
        })?;
        tokio::task::spawn_blocking(move || {
            let request_id = match args.request_id {
                Some(id) if valid_request_id(&id) => id,
                Some(_) => {
                    return Err(another_core::Error::Invalid(
                        "request_id must be 1-128 ASCII letters, digits, '-', '_', '.', or ':'"
                            .into(),
                    )
                    .into());
                }
                None => another_core::crypto::request_nonce()?,
            };
            session.execute(&request_id, args.event)
        })
        .await
        .map_err(|e| e.to_string())?
        .map(Json)
        .map_err(|e| match e.downcast_ref::<another_core::Error>() {
            Some(core) => serde_json::json!({ "error": core.body() }).to_string(),
            None => e.to_string(),
        })
    }

    #[tool(
        description = "Lease operations require an authenticated per-actor connection binding. Refuses without it."
    )]
    async fn another_lease(&self) -> ToolResult<serde_json::Value> {
        Err(tool_error(&ToolErr::Core(another_core::Error::Forbidden(
            "NO_ACTOR: this MCP connection has no private per-actor binding".into(),
        ))))
    }

    #[tool(
        description = "List a bounded set of admitted, ready work summaries. Read-only and available only in local stdio --ready-work mode."
    )]
    async fn another_ready(
        &self,
        Parameters(args): Parameters<ReadyWorkArgs>,
    ) -> ToolResult<ReadyWorkOut> {
        let limit = args.limit.unwrap_or(20);
        let scope = match &self.policy {
            McpPolicy::ReadyWork { scope: Some(fixed) } => {
                if args
                    .scope
                    .as_ref()
                    .is_some_and(|requested| requested != fixed)
                {
                    return Err("ready-work scope is fixed for this connection".into());
                }
                Some(fixed.clone())
            }
            McpPolicy::ReadyWork { scope: None } => args.scope,
            _ => return Err("another_ready requires local stdio --ready-work".into()),
        };
        self.run(move |store| {
            store
                .ready_work(scope.as_deref(), limit)
                .map(|items| ReadyWorkOut { items })
        })
        .await
    }

    #[tool(description = "Register a project by its absolute path (idempotent). Returns its slug.")]
    async fn ensure_project(
        &self,
        Parameters(a): Parameters<EnsureProjectArgs>,
    ) -> ToolResult<Project> {
        let remote = crate::remote::current_scope().is_some();
        self.run(move |s| s.ensure_project("mcp", &local_project(s, a.path, remote)))
            .await
    }

    #[tool(
        description = "Register or update an agent identity and mark it active. Call at session start."
    )]
    async fn register_agent(
        &self,
        Parameters(a): Parameters<RegisterAgentArgs>,
    ) -> ToolResult<Agent> {
        let remote = crate::remote::current_scope().is_some();
        self.run(move |s| {
            s.register_agent(RegisterAgent {
                name: a.name,
                program: a.program,
                project: a.project.map(|p| local_project(s, p, remote)),
                model: a.model,
                description: a.description,
            })
        })
        .await
    }

    #[tool(
        description = "Send a message to other agents, or reply in a thread with reply_to. \
        Set create_request to open a claimable request."
    )]
    async fn send_message(
        &self,
        Parameters(a): Parameters<SendMessageArgs>,
    ) -> ToolResult<Message> {
        let scope = crate::remote::current_scope();
        self.run(move |s| {
            // Remote callers reply only in threads the token's agent is already in, checked
            // before the parent is read for a subject or recipients.
            if let (Some(scope), Some(parent)) = (&scope, &a.reply_to) {
                s.check_reply_access(scope, parent)?;
            }
            match (&a.reply_to, a.to.is_empty()) {
                (Some(parent), true) if !a.create_request => s.reply(Reply {
                    from: a.from,
                    message_id: parent.clone(),
                    body: a.body,
                    all: a.reply_all,
                    importance: a.importance,
                    ack_required: a.ack_required,
                }),
                _ => {
                    let subject = match (a.subject, &a.reply_to) {
                        (Some(sub), _) => sub,
                        // The same rule as a plain reply (`Store::reply`).
                        (None, Some(parent)) => {
                            another_core::reply_subject(&s.message(parent)?.subject)
                        }
                        (None, None) => {
                            return Err(another_core::Error::Invalid("subject is required".into()))
                        }
                    };
                    s.send_message(SendMessage {
                        from: a.from,
                        to: a.to,
                        cc: a.cc,
                        subject,
                        body: a.body,
                        importance: a.importance.unwrap_or_default(),
                        ack_required: a.ack_required,
                        reply_to: a.reply_to,
                        thread_id: None,
                        request: a.create_request.then_some(NewRequest {
                            due_in_seconds: a.due_in_seconds,
                        }),
                    })
                }
            }
        })
        .await
    }

    #[tool(
        description = "Fetch one agent's inbox when you need message bodies. Prefer whats_new first; it returns subjects only. Unread messages by default, plus counters and open requests addressed to or owned by the agent."
    )]
    async fn fetch_inbox(&self, Parameters(a): Parameters<FetchInboxArgs>) -> ToolResult<Inbox> {
        self.run(move |s| {
            s.inbox(
                &a.agent,
                InboxQuery {
                    unread_only: a.unread_only.unwrap_or(true),
                    urgent_only: a.urgent_only,
                    limit: a.limit.unwrap_or(20),
                },
            )
        })
        .await
    }

    #[tool(
        description = "Read a whole thread by thread_id, or list the threads an agent is part of."
    )]
    async fn threads(&self, Parameters(a): Parameters<ThreadsArgs>) -> ToolResult<ThreadsOut> {
        self.run(move |s| match (a.thread_id, a.agent) {
            (Some(id), _) => Ok(ThreadsOut {
                thread: Some(s.thread(&id)?),
                threads: None,
            }),
            (None, Some(agent)) => Ok(ThreadsOut {
                thread: None,
                threads: Some(s.threads(&agent, a.limit.unwrap_or(20))?),
            }),
            (None, None) => Err(another_core::Error::Invalid(
                "give thread_id or agent".into(),
            )),
        })
        .await
    }

    #[tool(
        description = "Change the acting recipient's delivery state: mark messages read and, by default, acknowledged. Set ack: false to mark read without acknowledging; other recipients are unchanged."
    )]
    async fn acknowledge(
        &self,
        Parameters(a): Parameters<AcknowledgeArgs>,
    ) -> ToolResult<AckOutcome> {
        self.run(move |s| s.acknowledge(&a.agent, &a.message_ids, a.ack.unwrap_or(true)))
            .await
    }

    #[tool(
        description = "Change a request's ownership: claim (default), release, complete, or cancel \
        (creator only). Stale requests may be claimed by anyone."
    )]
    async fn claim_request(
        &self,
        Parameters(a): Parameters<ClaimRequestArgs>,
    ) -> ToolResult<Request> {
        let scope = crate::remote::current_scope();
        self.run(move |s| {
            s.update_request_scoped(
                RequestUpdate {
                    agent: a.agent,
                    request_id: a.request_id,
                    action: a.action.unwrap_or(RequestAction::Claim),
                    note: a.note,
                    due_in_seconds: a.due_in_seconds,
                },
                scope.as_ref(),
            )
        })
        .await
    }

    #[tool(
        description = "Advisory path holds (leases on files/globs within a project). acquire is \
        all-or-nothing and reports conflicts; check reports conflicts without acquiring; renew, \
        release and list manage your holds. A hold blocks other agents in the same working \
        directory only; release with paths when you are done with a file so another agent can \
        pick it up."
    )]
    async fn hold_paths(
        &self,
        Parameters(a): Parameters<HoldPathsArgs>,
    ) -> ToolResult<HoldPathsOut> {
        let scope = crate::remote::current_scope();
        self.run(move |s| {
            let remote = scope.is_some();
            let project = a.project.clone().map(|p| local_project(s, p, remote));
            let need_project = || {
                project.clone().ok_or_else(|| {
                    another_core::Error::Invalid("project is required for this action".into())
                })
            };
            // A local caller's paths are resolved like the CLI's (symlinked spellings of
            // the project, links inside it); a remote caller's are left as authorized.
            let paths = |project: &str| {
                if remote {
                    a.paths.clone()
                } else {
                    crate::cli::resolve_hold_paths(s, project, a.paths.clone())
                }
            };
            let mut out = HoldPathsOut::default();
            match a.action {
                // A remote caller's refusals name no directory outside its own request.
                HoldAction::Acquire => {
                    let project = need_project()?;
                    let report = s.acquire_holds_scoped(
                        AcquireHolds {
                            agent: a.agent.clone(),
                            paths: paths(&project),
                            project,
                            ttl_seconds: a.ttl_seconds,
                            exclusive: a.exclusive.unwrap_or(true),
                            reason: a.reason.clone(),
                            repo_wide: a.repo_wide,
                        },
                        scope.as_ref(),
                    )?;
                    out.granted = report.granted;
                    out.conflicts = report.conflicts;
                    out.warnings = report.warnings;
                    out.warnings_more = report.warnings_more;
                    out.not_compared = report.not_compared;
                }
                HoldAction::Check => {
                    let project = need_project()?;
                    out.conflicts = s.check_holds_scoped(
                        &a.agent,
                        &project,
                        &paths(&project),
                        a.exclusive.unwrap_or(true),
                        scope.as_ref(),
                    )?;
                }
                // Remote callers: only holds inside the token's projects.
                HoldAction::Renew => {
                    out.renewed = s.renew_holds_scoped(&a.agent, &a.hold_ids, scope.as_ref())?
                }
                HoldAction::Release if a.paths.is_empty() => {
                    out.released = s.release_holds_scoped(&a.agent, &a.hold_ids, scope.as_ref())?
                }
                HoldAction::Release => {
                    // The project is only where relative paths start; nothing is registered.
                    // A path is used as a directory whether registered or not, a slug must
                    // exist. A remote caller's project was checked against its token.
                    let project = need_project()?;
                    let base = if std::path::Path::new(&project).is_absolute() {
                        std::path::PathBuf::from(&project)
                    } else {
                        std::path::PathBuf::from(s.project(&project)?.abs_path)
                    };
                    let paths: Vec<another_core::ReleasePath> = a
                        .paths
                        .iter()
                        .map(|p| another_core::ReleasePath {
                            shown: p.clone(),
                            path: base.join(p),
                            maybe_id: false,
                        })
                        .collect();
                    if !a.hold_ids.is_empty() {
                        out.released =
                            s.release_holds_scoped(&a.agent, &a.hold_ids, scope.as_ref())?;
                    }
                    let done = s.release_paths(&a.agent, &paths, scope.as_ref())?;
                    out.released.extend(done.released);
                    out.notes = done.notes;
                }
                // Remote callers: only holds their token may see (no sibling checkout
                // outside its globs).
                HoldAction::List => {
                    out.holds = s.holds_scoped(
                        HoldFilter {
                            project: project.clone(),
                            agent: None,
                        },
                        scope.as_ref(),
                    )?
                }
            }
            Ok(out)
        })
        .await
    }

    #[tool(
        description = "Session heartbeat: marks the agent alive, renews its holds, and returns \
        unread/request counts. With end=true, releases all holds and marks the agent offline."
    )]
    async fn heartbeat(
        &self,
        Parameters(a): Parameters<HeartbeatArgs>,
    ) -> ToolResult<HeartbeatReport> {
        let scope = crate::remote::current_scope();
        self.run(move |s| {
            let phase = SessionPhase::from_flags(a.start, a.end)?;
            // Remote callers renew or release only holds and leases inside the token's projects.
            s.session_scoped(
                &a.agent,
                phase,
                SessionInfo {
                    keep_resources: a.keep_resources,
                    ..Default::default()
                },
                scope.as_ref(),
            )
        })
        .await
    }

    #[tool(
        description = "Register a running resource (model server, dev server, port, GPU, \
        container, long job) and take its owner lease. Call resource_find first: if it is \
        already registered, borrow it instead of starting a duplicate."
    )]
    async fn resource_register(
        &self,
        Parameters(a): Parameters<ResourceRegisterArgs>,
    ) -> ToolResult<LeaseOutcome> {
        let remote = crate::remote::current_scope().is_some();
        self.run(move |s| {
            s.register_resource(RegisterResource {
                agent: a.agent,
                kind: a.kind,
                name: a.name,
                endpoint: a.endpoint,
                port: a.port,
                pid: a.pid,
                project: a.project.map(|p| local_project(s, p, remote)),
                purpose: a.purpose,
                mode: if a.exclusive {
                    LeaseMode::Exclusive
                } else {
                    LeaseMode::Shared
                },
                ttl_seconds: a.ttl_seconds,
                metadata: a.metadata,
            })
        })
        .await
    }

    #[tool(
        description = "Find registered resources before starting a server or job. Returns \
        owners, leases, endpoints and lease status. Local live and lapsed resources \
        also show liveness: alive, dead or unknown."
    )]
    async fn resource_find(
        &self,
        Parameters(a): Parameters<ResourceFindArgs>,
    ) -> ToolResult<ResourcesOut> {
        let remote = crate::remote::current_scope().is_some();
        self.run(move |s| {
            Ok(ResourcesOut {
                resources: s.find_resources(ResourceFilter {
                    kind: a.kind,
                    query: a.query,
                    project: a.project.map(|p| local_project(s, p, remote)),
                    include_released: a.include_released,
                    local_only: a.local_only,
                })?,
            })
        })
        .await
    }

    #[tool(
        description = "Borrow a shared resource for the lease duration. Borrowing a lapsed \
        local resource takes ownership if its process or port is alive, or if no PID, port \
        or endpoint is recorded. Start and register a replacement if the server is dead \
        or its recorded location cannot be checked. Borrowing again renews a legacy lease."
    )]
    async fn resource_borrow(
        &self,
        Parameters(a): Parameters<ResourceBorrowArgs>,
    ) -> ToolResult<LeaseOutcome> {
        self.run(move |s| s.borrow_resource(&a.agent, &resource_ref(&a.resource)?, a.ttl_seconds))
            .await
    }

    #[tool(
        description = "Release your lease on a resource (ownership passes to the oldest \
        borrower). Owners pass stopped=true after shutting it down."
    )]
    async fn resource_release(
        &self,
        Parameters(a): Parameters<ResourceReleaseArgs>,
    ) -> ToolResult<LeaseOutcome> {
        self.run(move |s| s.release_resource(&a.agent, &resource_ref(&a.resource)?, a.stopped))
            .await
    }

    #[tool(description = "Renew your resource leases (all, or the listed ones).")]
    async fn resource_heartbeat(
        &self,
        Parameters(a): Parameters<ResourceHeartbeatArgs>,
    ) -> ToolResult<ResourcesOut> {
        self.run(move |s| {
            let targets = a
                .resources
                .iter()
                .map(|r| resource_ref(r))
                .collect::<another_core::Result<Vec<_>>>()?;
            Ok(ResourcesOut {
                resources: s.heartbeat_resources(&a.agent, &targets)?,
            })
        })
        .await
    }

    #[tool(
        description = "List orphan candidates: registered resources whose leases lapsed, and \
        (by default) listening processes that no registered resource accounts for."
    )]
    async fn orphans_list(
        &self,
        Parameters(a): Parameters<OrphansListArgs>,
    ) -> ToolResult<OrphanReport> {
        self.run(move |s| reap::orphans(s, a.scan.unwrap_or(true)))
            .await
    }

    #[tool(
        description = "Request a reap. This never terminates anything: it returns the reap \
        plan and safety checks, records the request in the activity feed, and gives the command \
        a human must run to confirm."
    )]
    async fn resource_reap(
        &self,
        Parameters(a): Parameters<ResourceReapArgs>,
    ) -> ToolResult<ReapRequestOut> {
        self.run(move |s| {
            let grace = a.grace_seconds.unwrap_or(reap::DEFAULT_GRACE_SECONDS);
            let plan = reap::plan(s, &a.target, grace)
                .map_err(|e| another_core::Error::Invalid(format!("{e:#}")))?;
            s.note_reap_request(
                &a.agent,
                &a.target,
                a.reason.as_deref().unwrap_or("orphaned"),
            )?;
            Ok(ReapRequestOut {
                human_command: format!("another reap {} --grace {grace} --confirm", a.target),
                plan,
                executed: false,
            })
        })
        .await
    }

    #[tool(
        description = "Catch up in one call. Use this first in a conversation, before fetch_inbox \
        or activity_feed. Returns unread subjects (no message bodies), open requests, and recent \
        activity for one agent, plus a next field that says what to do. If next says nothing is \
        waiting, stop and do not call more tools."
    )]
    async fn whats_new(
        &self,
        Parameters(a): Parameters<WhatsNewArgs>,
    ) -> ToolResult<another_core::WhatsNew> {
        let scope = crate::remote::current_scope();
        self.run_tool(move |s| {
            let agent = a.agent.ok_or_else(|| {
                another_core::Error::Invalid(
                    "pass agent (name or name@project). On a hosted connection, omit agent and this grant's agent is used".into(),
                )
            })?;
            let since = a
                .since
                .as_deref()
                .map(|v| Since::parse(v, s.now()).map_err(ToolErr::SinceCursor))
                .transpose()?;
            // Remote callers: hold activity only for holds their token may see.
            Ok(s.whats_new_scoped(&agent, since, a.limit.unwrap_or(10), scope.as_ref())?)
        })
        .await
    }

    #[tool(
        description = "Read the activity feed: who is doing what (mail, requests, holds, \
        sessions), oldest first. Items have one-line summaries and ids, never message bodies. \
        Pass next_since back as since to page forward."
    )]
    async fn activity_feed(
        &self,
        Parameters(a): Parameters<ActivityFeedArgs>,
    ) -> ToolResult<ActivityFeed> {
        let scope = crate::remote::current_scope();
        self.run_tool(move |s| {
            let since = a
                .since
                .as_deref()
                .map(|v| Since::parse(v, s.now()).map_err(ToolErr::SinceCursor))
                .transpose()?;
            // A remote caller never reads the node's actor contract records, and sees hold
            // events only for holds its token may see.
            Ok(s.activity_scoped(
                ActivityQuery {
                    since,
                    limit: a.limit.unwrap_or(50),
                    kinds: a.kinds,
                },
                scope.as_ref(),
            )?)
        })
        .await
    }

    #[tool(
        description = "Summarize recent activity (default: last hour): event counts per \
        category, active agents, request and hold totals, highlights, and a short text digest."
    )]
    async fn activity_summarize(
        &self,
        Parameters(a): Parameters<ActivitySummarizeArgs>,
    ) -> ToolResult<ActivitySummary> {
        let scope = crate::remote::current_scope();
        self.run_tool(move |s| {
            let since = a
                .since
                .as_deref()
                .map(|v| Since::parse(v, s.now()).map_err(ToolErr::SinceCursor))
                .transpose()?;
            Ok(s.activity_summary_scoped(since, scope.as_ref())?)
        })
        .await
    }

    #[tool(
        description = "Read-only work board, per project: who holds which paths and until \
        when, which paths the edit hook claimed for each agent recently, edits it stopped \
        because another agent held the file, and what is waiting on whom (unread mail, \
        acknowledgements, pending requests). Writes nothing. No message bodies."
    )]
    async fn work_board(
        &self,
        Parameters(a): Parameters<WorkBoardArgs>,
    ) -> ToolResult<another_core::Board> {
        // A remote caller is held to the one project its globs allowed (checked before this
        // runs). Its board is confined: agents and requests of that project only, holds of
        // its checkout only when the token may see them, other names hidden.
        let scope = crate::remote::current_scope();
        let remote = scope.is_some();
        self.run_tool(move |s| {
            let since_ms = a
                .since
                .as_deref()
                .map(|v| Since::parse_time(v, s.now()).map_err(ToolErr::SinceTime))
                .transpose()?;
            Ok(s.board(another_core::BoardQuery {
                project: a.project.map(|p| local_project(s, p, remote)),
                confined: remote,
                scope,
                since_ms,
                limit: a.limit.unwrap_or(0),
            })?)
        })
        .await
    }

    #[tool(
        description = "Propose an item for the work queue. Anyone may propose; the item waits \
        until the owner or a delegate admits it, and cannot be taken before that. Use this for \
        work you found that nobody asked for, instead of starting it."
    )]
    async fn queue_propose(
        &self,
        Parameters(a): Parameters<QueueProposeArgs>,
    ) -> ToolResult<QueueItem> {
        self.run(move |s| {
            s.queue_propose(
                &QueueCaller::agent(&a.agent),
                ProposeItem {
                    title: a.title,
                    body: a.body.unwrap_or_default(),
                    scope: a.scope,
                    done_when: a.done_when,
                    kind: a.kind.unwrap_or_default(),
                },
            )
        })
        .await
    }

    #[tool(
        description = "Take the next ready item from the work queue. Returns {claimed, refused}: \
        claimed is the item with its done condition and history; both null means nothing is \
        ready, so wait and do not start work that is not in the queue; refused says why the \
        agent got nothing (at its limit, or no seat) and what to do."
    )]
    async fn queue_next(&self, Parameters(a): Parameters<QueueNextArgs>) -> ToolResult<QueueNext> {
        self.run(move |s| s.queue_next(&a.agent)).await
    }

    #[tool(
        description = "Act on a queue item: note adds a note; release gives your claimed item \
        back; handoff gives it to another agent (to); done finishes it with a summary and one \
        pointer (pointer_kind pr, commit or file). Admitting, rejecting and editing items are \
        not available here."
    )]
    async fn queue_update(
        &self,
        Parameters(a): Parameters<QueueUpdateArgs>,
    ) -> ToolResult<QueueItem> {
        self.run(move |s| {
            let missing = |what: &str| {
                another_core::Error::Invalid(format!("{what} is required for this action"))
            };
            // An MCP caller presents no delegate key: it releases only its own claim.
            let me = QueueCaller::agent(&a.agent);
            match a.action {
                QueueUpdateAction::Note => {
                    s.queue_note(&a.agent, &a.item, &a.note.ok_or_else(|| missing("note"))?)
                }
                QueueUpdateAction::Release => {
                    if a.to.is_some() {
                        return Err(another_core::Error::Invalid(
                            "release takes no to; use action handoff".into(),
                        ));
                    }
                    s.queue_release(
                        &me,
                        &a.item,
                        ReleaseItem {
                            note: a.note,
                            ..Default::default()
                        },
                    )
                }
                QueueUpdateAction::Handoff => s.queue_release(
                    &me,
                    &a.item,
                    ReleaseItem {
                        note: a.note,
                        to: Some(a.to.ok_or_else(|| missing("to"))?),
                        reason: None,
                    },
                ),
                QueueUpdateAction::Done => s.queue_done(
                    &a.agent,
                    &a.item,
                    DoneItem {
                        summary: a.summary.ok_or_else(|| missing("summary"))?,
                        pointer_kind: a.pointer_kind.ok_or_else(|| missing("pointer_kind"))?,
                        pointer: a.pointer.ok_or_else(|| missing("pointer"))?,
                    },
                ),
            }
        })
        .await
    }

    #[tool(
        description = "Read the work queue: ready and claimed items by default; filter by \
        state, scope or mine (with agent); or pass item for one item with its history. Read \
        only."
    )]
    async fn queue_list(
        &self,
        Parameters(a): Parameters<QueueListArgs>,
    ) -> ToolResult<QueueListOut> {
        self.run(move |s| {
            if let Some(item) = &a.item {
                return Ok(QueueListOut {
                    items: vec![s.queue_item(item)?],
                });
            }
            let mine = match (a.mine, a.agent) {
                (false, _) => None,
                (true, Some(agent)) => Some(agent),
                (true, None) => {
                    return Err(another_core::Error::Invalid("mine needs agent".into()))
                }
            };
            Ok(QueueListOut {
                items: s.queue_list(QueueFilter {
                    state: a.state,
                    scope: a.scope,
                    mine,
                    self_admitted: false,
                    limit: a.limit.unwrap_or(0),
                })?,
            })
        })
        .await
    }
}

#[tool_handler(router = self.tool_router, name = "another", instructions = "Default MCP exposes identity and lease diagnostics only. Names are not actor authority. Participating mutations require the private another.agent/1 adapter channel; unsupported carriage refuses NO_ACTOR. Explicit operator repair is outside guarded participation. Reaping is never remote.")]
impl ServerHandler for AnotherMcp {
    async fn ping(&self, _context: RequestContext<RoleServer>) -> Result<(), ErrorData> {
        let session = self
            .current_actor()
            .map_err(|error| ErrorData::internal_error(error, None))?;
        if let Some(session) = session {
            tokio::task::spawn_blocking(move || session.touch())
                .await
                .map_err(|error| ErrorData::internal_error(error.to_string(), None))?
                .map_err(|error| ErrorData::internal_error(error.to_string(), None))?;
        }
        Ok(())
    }

    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        if !self.policy.allows(request.name.as_ref()) {
            let reason = if request.name.as_ref() == "another_ready" {
                "another_ready is available only with local stdio --ready-work"
            } else {
                "NO_ACTOR: legacy MCP mutations require explicit operator repair mode; names are not actor proof"
            };
            return Ok(CallToolResult::error(vec![ContentBlock::text(tool_error(
                &ToolErr::Core(another_core::Error::Forbidden(reason.into())),
            ))])
            .into());
        }
        let peer = context
            .extensions
            .get::<axum::http::request::Parts>()
            .and_then(|parts| parts.extensions.get::<RemotePeer>())
            .cloned();
        let Some(peer) = peer else {
            // Local caller (stdio, or loopback HTTP without --auth): no extra checks.
            let tcc = ToolCallContext::new(self, request, context);
            return self.tool_router.call(tcc).await;
        };
        let tool = request.name.to_string();
        let detail = remote::redact(request.arguments.as_ref());
        let mut record = AuditRecord {
            token_id: Some(peer.scope.token_id.clone()),
            agent: Some(peer.scope.agent.clone()),
            operation: format!("tools/call {tool}"),
            outcome: "ok".into(),
            detail: Some(detail),
            remote: peer.remote.clone(),
        };
        let store = self.store.clone();
        let mut args = request.arguments.take().unwrap_or_default();
        let scope = peer.scope.clone();
        let checked = tokio::task::spawn_blocking(move || {
            remote::authorize(&store, &peer.scope, &tool, &mut args).map(|_| args)
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        match checked {
            Ok(args) => request.arguments = Some(args),
            Err(reason) => {
                record.outcome = "denied".into();
                record.detail = Some(format!(
                    "{reason}; args: {}",
                    record.detail.unwrap_or_default()
                ));
                remote::audit(&self.store, record).await;
                let body = serde_json::json!({
                    "error": {
                        "code": "forbidden",
                        "message": reason,
                        "hint": "Stay inside this connection's agent and project globs. Call whats_new to see what is waiting, or ask the operator to approve a wider grant."
                    }
                });
                return Ok(
                    CallToolResult::error(vec![ContentBlock::text(body.to_string())]).into(),
                );
            }
        }
        // Tools that act on more than the named project read this scope to stay inside it.
        let result = remote::with_scope(
            Some(scope),
            self.tool_router
                .call(ToolCallContext::new(self, request, context)),
        )
        .await;
        let failed = match &result {
            Ok(CallToolResponse::Complete(r)) => r.is_error == Some(true),
            Ok(_) => false,
            Err(_) => true,
        };
        if failed {
            record.outcome = "error".into();
        }
        remote::audit(&self.store, record).await;
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Tools a remote connection is denied by `remote::authorize`'s catch-all arm, on
    /// purpose: the queue is the owner's and the node's agents' (QUEUE.md), and the actor
    /// contract tools belong to this node's local actors, never a remote reader (SPEC-B7);
    /// `another_ready` is offered only on the local stdio ready-work surface.
    const DENIED_BY_DEFAULT: &[&str] = &[
        "another_actor_event",
        "another_alerts",
        "another_ask",
        "another_identity",
        "another_join",
        "another_lease",
        "another_ping",
        "another_ready",
        "another_subscribe",
        "queue_list",
        "queue_next",
        "queue_propose",
        "queue_update",
    ];

    /// FLE-23 I3 (folded into M-H): every tool this server offers has a decision for remote
    /// callers. A tool reaches `authorize`'s catch-all arm only if it is listed above, so a
    /// new tool cannot become remote-denied, or remote-allowed, by accident; the list holds
    /// no stale names.
    #[test]
    fn every_tool_has_a_remote_decision() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        let scope = another_core::TokenScope {
            token_id: "t".into(),
            agent_id: "a".into(),
            agent: "bot".into(),
            project_globs: Vec::new(),
        };
        // The whole router, before any policy disables a route: every tool this server
        // defines, whichever surface offers it.
        let tools: Vec<String> = AnotherMcp::tool_router()
            .list_all()
            .into_iter()
            .map(|t| t.name.to_string())
            .collect();
        assert!(tools.len() > DENIED_BY_DEFAULT.len(), "{tools:?}");
        for name in DENIED_BY_DEFAULT {
            assert!(tools.iter().any(|t| t == name), "{name} is not a tool");
        }
        for tool in &tools {
            let mut args = serde_json::Map::new();
            let fell_through = match remote::authorize(&store, &scope, tool, &mut args) {
                Err(reason) => reason.starts_with(&format!("tool {tool:?} is not available")),
                Ok(()) => false,
            };
            assert_eq!(
                fell_through,
                DENIED_BY_DEFAULT.contains(&tool.as_str()),
                "{tool}: give it an arm in remote::authorize, or list it in DENIED_BY_DEFAULT"
            );
        }
    }

    /// A remote caller's project is used exactly as authorized; a local caller's absolute
    /// path is resolved through symlinks the way the CLI resolves it.
    #[cfg(unix)]
    #[test]
    fn only_local_callers_get_project_paths_resolved() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir_all(&real).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let store = Store::open_in_memory(another_core::Clock::System).unwrap();
        let given = link.to_string_lossy().into_owned();

        assert_eq!(local_project(&store, given.clone(), true), given);
        let local = local_project(&store, given.clone(), false);
        assert_ne!(local, given);
        assert_eq!(
            std::path::Path::new(&local),
            real.canonicalize().unwrap().as_path()
        );
        // Slugs pass through either way.
        assert_eq!(local_project(&store, "shop".into(), false), "shop");
    }
}
