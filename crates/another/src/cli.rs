//! The `another` command line. Every command accepts `--json` for scripts and hooks.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Duration;

use another_core::{
    AcquireHolds, ActivityKind, ActivityQuery, HoldFilter, Importance, InboxQuery, LeaseMode,
    NewRequest, Program, RegisterAgent, RegisterResource, Reply, RequestAction, RequestFilter,
    RequestStatus, RequestUpdate, ResourceFilter, ResourceKind, ResourceRef, SendMessage,
    SessionInfo, SessionPhase, Since, Store,
};
use anyhow::Context;
use clap::{Args, Parser, Subcommand};
use serde::Serialize;

use crate::hooks::{self, Client, HookEnv, HookEvent, HookInput};
use crate::output;

#[derive(Debug, Parser)]
#[command(
    name = "another",
    version,
    about = "Background messaging and coordination for coding agents across checkouts and machines"
)]
pub struct Cli {
    /// Data directory (default: $ANOTHER_HOME, else ~/.another).
    #[arg(long, global = true)]
    pub home: Option<PathBuf>,
    /// Print machine-readable JSON.
    #[arg(long, global = true)]
    pub json: bool,
    /// Let a development build migrate a home it did not create. A backup is taken first.
    #[arg(long, global = true)]
    pub dev_migrate: bool,
    /// Explicitly leave guarded participation to repair legacy records. Does not grant actor rights.
    #[arg(long, global = true)]
    pub unguarded_repair: bool,
    /// Path printed by local join (default: $ANOTHER_CREDENTIAL).
    #[arg(
        long,
        global = true,
        env = "ANOTHER_CREDENTIAL",
        conflicts_with = "unguarded_repair"
    )]
    pub credential: Option<PathBuf>,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Args)]
pub struct AgentArg {
    /// Acting agent: name or name@project (default: $ANOTHER_AGENT).
    #[arg(long, short = 'a', env = "ANOTHER_AGENT")]
    pub agent: String,
}

#[derive(Debug, Args)]
pub struct OptionalAgentArg {
    #[arg(long, short = 'a', env = "ANOTHER_AGENT")]
    pub agent: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Join as a local actor and print one line to paste into its instructions.
    Join {
        #[arg(long)]
        name: String,
        /// Seconds without an authenticated call before this actor goes away.
        #[arg(long)]
        away_after: Option<i64>,
    },
    /// Close your joined actor and release its rights.
    Leave,
    /// Permanently revoke one joined actor by exact address, or bulk-remove stale away actors.
    RemoveJoined {
        /// Exact address of one joined actor to remove.
        #[arg(
            required_unless_present = "away_older_than",
            conflicts_with = "away_older_than"
        )]
        address: Option<String>,
        /// Remove every joined actor that has been away for at least this long (e.g. 7d, 24h).
        #[arg(long, value_name = "DURATION")]
        away_older_than: Option<String>,
        /// Show which joined actors would be removed without modifying the database.
        #[arg(long)]
        dry_run: bool,
        /// Confirm local owner authority at a terminal.
        #[arg(long)]
        owner: bool,
    },
    /// Use the private another.agent/1 integration channel.
    #[command(subcommand)]
    Adapter(AdapterCmd),
    /// Create the data directory and database if needed; show the local node.
    Init,
    /// Read actor scopes, exact operations and lease deadlines without changing them.
    Status {
        /// Limit to actors with file evidence in this directory and their scope parents.
        #[arg(long, num_args = 0..=1, default_missing_value = ".")]
        repo: Option<PathBuf>,
        /// Include offline agents, closed actors, ended leases and completed operations.
        #[arg(long)]
        all: bool,
    },
    /// Run the daemon: MCP over loopback streamable HTTP (default) or stdio.
    Serve {
        /// Serve MCP on stdin/stdout instead of HTTP (for MCP client configs).
        #[arg(long)]
        stdio: bool,
        /// Join as one dedicated local actor for the lifetime of this stdio connection.
        #[arg(long, value_name = "LABEL", requires = "stdio",
            conflicts_with_all = ["ready_work", "unguarded_repair", "auth", "federation"])]
        join: Option<String>,
        /// Opt in to the bounded read-only admitted-work catalog (requires --stdio).
        #[arg(long, requires = "stdio", conflicts_with = "unguarded_repair")]
        ready_work: bool,
        /// Restrict ready-work discovery on this connection to one queue scope.
        #[arg(long, requires = "ready_work", value_parser = parse_ready_scope)]
        ready_scope: Option<String>,
        /// HTTP bind address. Loopback unless --auth and --allow-remote-bind are both given.
        #[arg(long, default_value = crate::serve::DEFAULT_BIND)]
        bind: String,
        /// Require bearer tokens (`another token create`) on /mcp and /activity; sample rejected-call audits.
        #[arg(long)]
        auth: bool,
        /// Allow a non-loopback --bind (requires --auth). Prefer a tunnel instead.
        #[arg(long, requires = "auth")]
        allow_remote_bind: bool,
        /// Extra Host header to accept, e.g. a tunnel hostname (repeatable; requires --auth).
        #[arg(long = "allowed-host", requires = "auth")]
        allowed_hosts: Vec<String>,
        /// Public origin for OAuth, e.g. https://another.example.com (no path; requires --auth).
        /// Hosted apps such as ChatGPT and Claude connect to `<origin>/mcp`.
        #[arg(long, requires = "auth")]
        public_url: Option<String>,
        /// Act as a federation hub: serve /fed/* for paired spokes (node-signed requests).
        /// Without --auth, serve only /fed/* and /health, with no dashboard.
        #[arg(long)]
        federation: bool,
        /// Serve the local dashboard at /ui.
        /// On by default for a loopback server without --auth.
        /// With --auth it is read-only and omits message bodies. Refused on a non-loopback bind.
        #[arg(long, conflicts_with = "no_dashboard")]
        dashboard: bool,
        /// Do not serve the dashboard.
        #[arg(long)]
        no_dashboard: bool,
        /// Seconds between sweeps that expire holds and stale requests.
        #[arg(long, default_value_t = 30)]
        sweep_secs: u64,
        /// Make no transport call: no sweep of sessions and no wake of idle agents.
        /// (Both run only on a loopback server without --auth.)
        #[arg(long)]
        no_wake: bool,
        /// Deliver no alerts to subscriptions (docs/ALERTS.md). Alerts run only on a loopback
        /// server without --auth.
        #[arg(long)]
        no_alerts: bool,
        /// Seconds between checks for messages that can wake idle Herdr agents.
        #[arg(long, default_value_t = 2)]
        wake_secs: u64,
        /// Append log records to this file instead of stderr (the Windows daemon uses this;
        /// Task Scheduler keeps no output). The startup lines still go to stderr.
        #[arg(long, value_name = "PATH")]
        log_file: Option<PathBuf>,
    },
    /// Keep `another serve` running in the background (launchd on macOS, a systemd user
    /// unit on Linux, a Task Scheduler logon task on Windows).
    #[command(subcommand)]
    Daemon(DaemonCmd),
    /// Register projects or list them.
    #[command(subcommand)]
    Project(ProjectCmd),
    /// Register agents, list them, or show one.
    #[command(subcommand)]
    Agent(AgentCmd),
    /// Send a message.
    Send {
        /// Sender: name or name@project (default: $ANOTHER_AGENT).
        #[arg(long, short = 'f', env = "ANOTHER_AGENT")]
        from: Option<String>,
        /// Recipients (repeat or comma-separate).
        #[arg(long, short = 't', value_delimiter = ',')]
        to: Vec<String>,
        /// CC recipients (more than one is allowed).
        #[arg(long, value_delimiter = ',')]
        cc: Vec<String>,
        /// Subject line (optional).
        #[arg(long, short = 's', conflicts_with = "template")]
        subject: Option<String>,
        /// Message body; `-` reads stdin.
        #[arg(long, short = 'b', default_value = "", conflicts_with = "template")]
        body: String,
        /// Open a request from a template (review | fix | research) that writes the subject
        /// and body; `--template list` shows them and their fields. Implies --request.
        #[arg(long)]
        template: Option<String>,
        /// A template field as key=value (repeatable). Keys are trimmed, nonempty and unique;
        /// malformed or duplicate entries are usage errors (exit 2).
        #[arg(long = "field", value_name = "KEY=VALUE", requires = "template")]
        fields: Vec<String>,
        /// Recipient for an authenticated send.
        recipient: Option<String>,
        /// Subject for an authenticated send.
        title: Option<String>,
        /// Body for an authenticated send.
        text: Option<String>,
        #[arg(long, short = 'i', default_value = "normal")]
        importance: String,
        /// Ask recipients to acknowledge.
        #[arg(long)]
        ack: bool,
        /// Also open a claimable request.
        #[arg(long)]
        request: bool,
        /// Request due time in seconds (implies --request).
        #[arg(long)]
        due: Option<i64>,
        /// Post into an existing thread.
        #[arg(long)]
        thread: Option<String>,
    },
    /// Send a question and wait for the first reply in that thread.
    Ask {
        /// Recipient agent address.
        recipient: String,
        /// Short subject line.
        subject: String,
        /// Question body; `-` reads stdin.
        body: String,
        /// Seconds to wait for a reply (clamped to 300).
        #[arg(long, default_value_t = 30)]
        wait: u64,
    },
    /// Reply to a message within its thread.
    Reply {
        /// Id of the message to reply to.
        message_id: String,
        /// Reply-from agent name.
        #[arg(long, short = 'f', env = "ANOTHER_AGENT")]
        from: Option<String>,
        /// Reply body; `-` reads stdin.
        #[arg(long, short = 'b')]
        body: Option<String>,
        /// Body for an authenticated reply.
        text: Option<String>,
        /// Reply to all original recipients.
        #[arg(long)]
        all: bool,
        #[arg(long, short = 'i')]
        importance: Option<String>,
        #[arg(long)]
        ack: bool,
    },
    /// List an agent's messages and open requests.
    Inbox {
        #[command(flatten)]
        agent: OptionalAgentArg,
        /// Take only mail that has not been announced yet.
        #[arg(long, conflicts_with_all = ["after", "wait"])]
        new: bool,
        /// Only unread messages.
        #[arg(long)]
        unread: bool,
        /// Only high/urgent messages.
        #[arg(long)]
        urgent: bool,
        /// Return messages delivered strictly after this opaque cursor (oldest first, read-only).
        #[arg(long, value_name = "CURSOR")]
        after: Option<String>,
        /// Wait up to N seconds (clamped to 300) for a message when none are available yet.
        #[arg(long, value_name = "SECS")]
        wait: Option<u64>,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Mark messages read and acknowledged.
    Ack {
        #[command(flatten)]
        agent: OptionalAgentArg,
        #[arg(required = true)]
        message_ids: Vec<String>,
        /// Mark messages read (changes state) without acknowledging. --read-only is a compatibility alias.
        #[arg(long, visible_alias = "read-only")]
        mark_read_only: bool,
    },
    /// List threads an agent is part of.
    Threads {
        #[command(flatten)]
        agent: AgentArg,
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
    /// Show every message in a thread.
    Thread { thread_id: String },
    /// List requests.
    Requests {
        /// open | claimed | done | stale | cancelled
        #[arg(long)]
        status: Option<String>,
        /// Owner name or name@project.
        #[arg(long)]
        owner: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Claim, release, complete or cancel a request.
    Request {
        /// claim | release | complete | cancel
        action: String,
        request_id: String,
        #[command(flatten)]
        agent: AgentArg,
        #[arg(long)]
        note: Option<String>,
        /// On claim: due in this many seconds.
        #[arg(long)]
        due: Option<i64>,
    },
    /// Acquire, check, renew or release path holds.
    #[command(
        subcommand_precedence_over_arg = true,
        args_conflicts_with_subcommands = true
    )]
    Hold {
        #[command(subcommand)]
        command: Option<HoldCmd>,
        /// Paths to hold as the authenticated actor.
        paths: Vec<String>,
    },
    /// List live path holds.
    Holds {
        /// Project path or slug.
        #[arg(long, short = 'p')]
        project: Option<String>,
        #[arg(long)]
        agent: Option<String>,
    },
    /// Observe presence; --end releases session rights immediately.
    Heartbeat {
        #[command(flatten)]
        agent: OptionalAgentArg,
        /// Session is starting: record a `session.started` event.
        #[arg(long, conflicts_with = "end")]
        start: bool,
        #[arg(long)]
        end: bool,
        /// Deprecated compatibility flag. Session end always releases resources.
        #[arg(long, requires = "end")]
        keep: bool,
    },
    /// Find registered resources (model servers, dev servers, ports, GPUs, containers, jobs).
    Resources {
        /// model_server | dev_server | port | gpu | container | long_job
        #[arg(long)]
        kind: Option<String>,
        /// Substring of name, endpoint or purpose.
        #[arg(long, short = 'q')]
        query: Option<String>,
        /// Project path or slug.
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Include released resources.
        #[arg(long)]
        all: bool,
        /// Only resources owned by this node (default includes other nodes').
        #[arg(long)]
        local: bool,
    },
    /// Register a resource or explicitly renew selected leases through operator repair.
    #[command(subcommand)]
    Resource(ResourceCmd),
    /// Borrow a shared resource (id or kind:name).
    Borrow {
        target: String,
        #[command(flatten)]
        agent: AgentArg,
        /// Checkout seconds (default 120, clamped to 30..86400).
        #[arg(long)]
        ttl: Option<i64>,
    },
    /// Release your lease on a resource (id or kind:name).
    Release {
        target: String,
        #[command(flatten)]
        agent: AgentArg,
        /// Owner: the resource was shut down; end all leases and mark it released.
        #[arg(long)]
        stopped: bool,
    },
    /// List orphan candidates: lapsed resources and unregistered listeners.
    Orphans {
        /// Skip the listening-process scan (lapsed registered resources only).
        #[arg(long)]
        no_scan: bool,
    },
    /// Reap an orphan (resource id, kind:name, or pid:N). Without --confirm, only shows the plan.
    Reap {
        target: String,
        /// Seconds the target must have been orphaned (or alive, for pid targets).
        #[arg(long, default_value_t = crate::reap::DEFAULT_GRACE_SECONDS)]
        grace: i64,
        /// Human confirmation: stop the process (Windows drops hard). Agents never pass this.
        #[arg(long)]
        confirm: bool,
        /// On Linux, with --confirm: SIGKILL if the process survives SIGTERM.
        #[arg(long, requires = "confirm")]
        force: bool,
    },
    /// Create, list or revoke bearer tokens for remote peers.
    #[command(subcommand)]
    Token(TokenCmd),
    /// Approve, deny, list or revoke OAuth grants for hosted apps.
    #[command(subcommand)]
    Oauth(OauthCmd),
    /// Publish the authenticated server for ChatGPT, Claude and other hosted MCP clients.
    #[command(subcommand)]
    Remote(RemoteCmd),
    /// Show the audit log of remote (token-authenticated) calls.
    Audit {
        #[arg(long, default_value_t = 50)]
        limit: u32,
    },
    /// Show or rename this node.
    #[command(subcommand)]
    Node(NodeCmd),
    /// Pair nodes for federation: invite (hub), join (spoke), revoke, readmit, release-name.
    #[command(subcommand)]
    Pair(PairCmd),
    /// List paired nodes.
    Peers,
    /// Spoke: push this node's events to the hub and pull everyone else's. An event too
    /// large to send is skipped and reported after every sync until `sync ack`.
    #[command(args_conflicts_with_subcommands = true)]
    Sync {
        #[command(subcommand)]
        cmd: Option<SyncCmd>,
        /// Keep syncing every --every seconds.
        #[arg(long)]
        watch: bool,
        #[arg(long, default_value_t = 30)]
        every: u64,
    },
    /// Wake agents with messages waiting, through Herdr or a transport configured in
    /// transports.json (tmux, cmux, ...).
    #[command(args_conflicts_with_subcommands = true)]
    Wake {
        #[command(subcommand)]
        cmd: Option<WakeCmd>,
        #[command(flatten)]
        run: WakeRun,
    },
    /// Agent sessions inside a transport, as the daemon last saw them.
    #[command(subcommand)]
    Transport(TransportCmd),
    /// Open the local dashboard in a browser (loopback only).
    ///
    /// Useful when agents talk to Another over stdio and `another serve` is not running.
    /// A loopback `another serve` without `--auth` already serves the same UI at `/ui`.
    Dashboard {
        /// HTTP bind address. Loopback only. Defaults beside `another serve` (7466)
        /// and the usual `--auth` example (7467).
        #[arg(long, default_value = "127.0.0.1:7468")]
        bind: String,
        /// Do not open a browser; print the URL instead.
        #[arg(long)]
        no_open: bool,
    },
    /// Show the activity feed (who is doing what), or a summary of it.
    Activity {
        /// Start point: a duration (bare seconds, 30m, 2h, 1d), an RFC 3339 time, or an event id cursor.
        #[arg(long)]
        since: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// Only these categories: mail, request, hold, resource, session, system, federation,
        /// queue, sync.
        #[arg(long, value_delimiter = ',')]
        kinds: Vec<String>,
        /// Print a summary (counts, active agents, highlights) instead of items.
        #[arg(long)]
        summary: bool,
    },
    /// Count coordination evidence: edits stopped by a hold, holds the edit hook took, messages
    /// pushed into running sessions and whether agents acted on them, requests claimed and done.
    Stats {
        /// Start point: a duration (bare seconds, 30m, 48h, 2d), an RFC 3339 time, or an event id.
        #[arg(long, default_value = "24h")]
        since: String,
    },
    /// Check this installation: binary, home, database, hooks, server, daemon, peers. Read-only;
    /// prints the command that fixes each problem. Exits 1 only when a check fails.
    Doctor {
        /// Loopback address to check for a running server (default: the daemon's, else
        /// 127.0.0.1:7466). Non-loopback addresses are not contacted.
        #[arg(long)]
        bind: Option<String>,
    },
    /// Local database maintenance commands.
    #[command(subcommand)]
    Db(DbCmd),
    /// Read-only work board, per project: who holds which paths and until when, which paths
    /// the edit hook claimed for each agent recently, edits it stopped, and what is waiting
    /// on whom (unread messages, acknowledgements, pending requests). Writes nothing.
    Board {
        /// Only this project (slug or path) and sibling checkouts of the same repository.
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// Window for recent and stopped edits: a duration (bare seconds, 30m, 24h, 2d) or an RFC 3339 time.
        #[arg(long, default_value = "24h")]
        since: String,
        /// Items per list (at most 200).
        #[arg(long, default_value_t = another_core::DEFAULT_BOARD_LIMIT)]
        limit: u32,
    },
    /// What needs the owner, most urgent first, each with its next step: decisions that
    /// wait, sessions that are blocked, stuck or unreachable, claims gone quiet and ready
    /// items nobody can take. Read-only; exits 1 only when the list cannot be read.
    Needs {
        /// One line for a prompt or a status line: counts only, nothing when nothing waits.
        #[arg(long)]
        brief: bool,
        /// Rows shown per kind (1 to 200). Counts are never cut.
        #[arg(
            long,
            default_value_t = crate::needs::DEFAULT_LIMIT,
            value_parser = clap::value_parser!(u32).range(1..=200)
        )]
        limit: u32,
    },
    /// The work queue: propose items, admit them, take the next one, record its result.
    #[command(subcommand)]
    Queue(crate::queue_cli::QueueCmd),
    /// Subscribe to events, delivered to a signed webhook (public beta; docs/ALERTS.md).
    #[command(subcommand)]
    Subscribe(crate::alerts_cli::SubscribeCmd),
    /// Emit facts from outside Another (lane receipts, review verdicts, pull request CI)
    /// for subscriptions, and manage emitter keys (docs/ALERTS.md).
    #[command(subcommand)]
    Event(crate::alerts_cli::EventCmd),
    /// Install, remove or run client hook packs.
    #[command(subcommand)]
    Hook(HookCmd),
    /// Install hook packs for supported harnesses found on PATH.
    Setup {
        #[arg(long)]
        dry_run: bool,
        /// Append the agent instructions to this file.
        #[arg(long, value_name = "FILE")]
        append_instructions: Option<PathBuf>,
    },
    /// Print the short Another instructions for an agent.
    Instructions,
    /// Materialize common lease expiry and process historical repair maintenance.
    Sweep,
    /// Show the most recent event-log records.
    Events {
        #[arg(long, default_value_t = 20)]
        limit: u32,
    },
}

#[derive(Debug, Subcommand)]
pub enum AdapterCmd {
    /// Read one actor operation from stdin using --credential.
    Call,
    /// Create the harmless file a Claude session can explicitly Read to check its own inbox.
    InboxMarker,
    /// Manage operator-approved native inbox delivery grants.
    #[command(subcommand)]
    Outbox(OutboxCmd),
    /// Manage the home-wide native Codex inbox hook policy.
    #[command(subcommand)]
    CodexInbox(CodexInboxCmd),
    /// Manage guarded native discovery of one queue scope for this home (Unix).
    #[command(subcommand)]
    NativeReady(NativeReadyCmd),
    /// Enroll a local integration; write its grant privately and print only its location.
    Enroll,
    /// Run a bounded NDJSON adapter for one process-scoped actor.
    Stdio {
        /// Public actor label shown to other local agents.
        #[arg(long)]
        label: String,
    },
    /// Read one proof-bearing another.agent/1 envelope from stdin. Never put proof in argv.
    Event,
    /// Read actors, lease history and adapter coverage without updating them.
    Status,
}

#[derive(Debug, Subcommand)]
pub enum NativeReadyCmd {
    /// Allow participating native sessions to request summaries in this queue scope.
    Enable {
        #[arg(long, value_parser = parse_ready_scope)]
        scope: String,
        /// Also share this scope with guarded Codex sessions using the native inbox.
        #[arg(long)]
        include_codex: bool,
    },
    /// Revoke the scope for subsequent reads.
    Disable,
    /// Inspect the grant without creating a database or upgrading its schema.
    Status,
}

#[derive(Debug, Subcommand)]
pub enum OutboxCmd {
    /// Allow one exact live actor to deliver native inbox messages to another.
    Allow {
        /// Exact canonical sender actor address.
        #[arg(long)]
        from: String,
        /// Exact canonical recipient actor address.
        #[arg(long)]
        to: String,
    },
    /// Revoke a native inbox delivery grant by its ID.
    Revoke {
        /// Grant ID returned by `adapter outbox allow`.
        grant_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum CodexInboxCmd {
    /// Enable private native Codex inbox reads for this Another home.
    Enable,
    /// Disable native Codex inbox reads and discard pending read pointers.
    Disable,
    /// Show the native Codex inbox policy state.
    Status,
}

#[derive(Debug, Args)]
pub struct WakeRun {
    /// Agent to wake (default: $ANOTHER_AGENT); or use --all.
    #[arg(long, short = 'a', env = "ANOTHER_AGENT", conflicts_with = "all")]
    agent: Option<String>,
    /// One wake pass for every agent, by the daemon's rules: an idle Herdr session that
    /// Another can identify, with messages no hook has announced yet.
    #[arg(long)]
    all: bool,
    /// Transport: herdr, or a name configured in transports.json (default: the agent's
    /// stored target).
    #[arg(long)]
    via: Option<String>,
    /// Where that transport delivers the line: a Herdr pane or agent name, a tmux pane,
    /// a cmux surface id.
    #[arg(long)]
    target: Option<String>,
    /// Text to send (default: a one-line message summary).
    #[arg(long)]
    message: Option<String>,
    /// Wake even when nothing is unread. It does not override a wake that is refused
    /// because the pane may not hold the agent: name the pane with --target for that.
    #[arg(long)]
    force: bool,
    /// Print the transport's commands without running them. A wake that would be refused
    /// without asking the transport is reported as refused.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Debug, Subcommand)]
pub enum SyncCmd {
    /// Acknowledge one skipped event on the node whose log holds it, so `another sync` and
    /// `another needs` stop reporting it. Needs --owner, a terminal and a typed yes. It
    /// deletes nothing and does not send the event; `another activity --kinds sync` keeps
    /// listing it.
    Ack {
        /// The skipped event's id, as `another sync` and `another needs` print it.
        event_id: String,
        /// Act as the owner, at a terminal.
        #[arg(long)]
        owner: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum WakeCmd {
    /// Store where to wake an agent by hand (hooks record sessions by themselves).
    Set {
        #[command(flatten)]
        agent: AgentArg,
        /// herdr, or a name configured in transports.json
        #[arg(long)]
        via: String,
        #[arg(long)]
        target: String,
    },
    /// Forget an agent's wake target and its session rows (which also lifts a stop set
    /// by a wake that did not start work).
    Clear {
        #[command(flatten)]
        agent: AgentArg,
    },
    /// List stored wake targets.
    List,
    /// Allow (or with --off, forbid) waking this agent's idle sessions by headless resume.
    /// Off unless you switch it on: a resumed turn runs with the harness's own permissions.
    /// The owner's alone: needs a terminal and a typed yes.
    Resume {
        /// The agent name (never taken from $ANOTHER_AGENT: an agent cannot allow itself).
        #[arg(long, short = 'a')]
        agent: String,
        /// Switch it off again.
        #[arg(long)]
        off: bool,
    },
    /// Drop automatically captured targets whose agent has left (session ended, or not
    /// seen for a day) and session rows that have aged out. Asks no transport. Targets
    /// set by hand are kept.
    Prune {
        /// Show what would be dropped without dropping it.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum TransportCmd {
    /// One line per agent session: where it runs, its state, its last wake, and whether
    /// it needs you. Reads what the daemon recorded; calls no transport.
    Status {
        /// Only sessions that need attention: blocked, stuck, gone, or not reachable.
        #[arg(long)]
        attention: bool,
    },
}

#[derive(Debug, Args)]
pub struct DaemonArgs {
    /// Service label: launchd label, systemd unit name (without `.service`) or task name.
    /// Change it only to run a second, separate daemon.
    #[arg(long, default_value = crate::daemon::DEFAULT_LABEL)]
    label: String,
}

#[derive(Debug, Subcommand)]
pub enum DaemonCmd {
    /// Write the service definition and load it: `another serve` on loopback, started at
    /// login and restarted if it exits.
    Install {
        #[command(flatten)]
        args: DaemonArgs,
        /// Loopback address to serve on.
        #[arg(long, default_value = crate::serve::DEFAULT_BIND)]
        bind: String,
        /// Write the definition but do not load it.
        #[arg(long)]
        no_load: bool,
        /// Show what would change without writing or loading anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Unload the service and remove its definition.
    Uninstall {
        #[command(flatten)]
        args: DaemonArgs,
        #[arg(long)]
        dry_run: bool,
    },
    /// Show whether the daemon is installed, loaded, running and answering.
    Status {
        #[command(flatten)]
        args: DaemonArgs,
    },
    /// Restart the daemon (`launchctl kickstart -k`, `systemctl --user restart`, or
    /// `schtasks /End` then `/Run`).
    Restart {
        #[command(flatten)]
        args: DaemonArgs,
    },
}

#[derive(Debug, Subcommand)]
pub enum NodeCmd {
    /// Show this node's id, name and key fingerprint.
    Show,
    /// Rename this node (do this before pairing). A name is unique across nodes whatever
    /// its case (`Alpha` and `alpha` are one name), and `local` is reserved: it means "not
    /// named yet". Without a name, prints the current one.
    Name { name: Option<String> },
}

#[derive(Debug, Subcommand)]
pub enum PairCmd {
    /// Hub: print a single-use invite code for a spoke.
    Invite {
        /// URL spokes use to reach this hub (e.g. its tunnel URL).
        #[arg(long)]
        url: String,
        /// Permissions for the spoke: read_feed, send_mail, borrow_resource (comma-separated).
        #[arg(
            long,
            value_delimiter = ',',
            default_value = "read_feed,send_mail,borrow_resource"
        )]
        perms: Vec<String>,
        /// Invite lifetime: seconds or a duration like 30m, 24h.
        #[arg(long, default_value = "1h")]
        expires: String,
    },
    /// Spoke: redeem an invite code and record the hub. The request is signed with this
    /// node's key, and the hub's answer is checked against the hub key in the invite.
    Join { code: String },
    /// Stop accepting (or using) a paired node, by name or id.
    Revoke { node: String },
    /// Hub: let a node this hub revoked sync again, by name or id, with the permissions it
    /// had. An invite never does this.
    Readmit { node: String },
    /// Free the name a revoked node holds, by name or id: the node is then listed by its
    /// id, and the name is free for any node at once.
    ReleaseName { node: String },
}

#[derive(Debug, Subcommand)]
pub enum TokenCmd {
    /// Create a token that acts as one agent within project globs. Printed once.
    Create {
        /// The agent the token acts as (register it first, e.g. with --program grok_bot).
        #[arg(long, short = 'a')]
        agent: String,
        /// Project path or slug glob the token may touch (repeatable), e.g. '/work/*' or shop.
        #[arg(long = "project", short = 'p')]
        projects: Vec<String>,
        /// A note to recognise the token by.
        #[arg(long)]
        label: Option<String>,
        /// Expiry: seconds or a duration like 12h, 30d.
        #[arg(long)]
        expires: Option<String>,
    },
    List,
    /// Revoke a token by id (takes effect on the next request).
    Revoke {
        token_id: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum OauthCmd {
    /// Show clients waiting for a local approval.
    Pending,
    /// Approve one waiting client and bind it to a single agent. This is the only approval path.
    Approve {
        /// Code shown on the consent page and by `another oauth pending` (for example abcd-efgh).
        user_code: String,
        /// The agent this grant acts as. Register it first.
        #[arg(long, short = 'a')]
        agent: String,
        /// Project path or slug glob this grant may touch (repeatable).
        /// Omit for agent messaging, heartbeat and feed access only.
        #[arg(long = "project", short = 'p')]
        projects: Vec<String>,
        /// A note to recognise the grant by.
        #[arg(long)]
        label: Option<String>,
    },
    /// Reject a waiting client.
    Deny { user_code: String },
    /// List grants (each one is a single agent), and any stored client that can no longer be approved.
    List,
    /// Revoke a grant and every token issued for it.
    Revoke { grant_id: String },
}

#[derive(Debug, Subcommand)]
pub enum RemoteCmd {
    /// Run an authenticated server and print the URL to paste into ChatGPT or Claude.
    Up {
        /// Loopback address the tunnel forwards to.
        #[arg(long, default_value = "127.0.0.1:7467")]
        bind: String,
        /// Origin the tunnel already serves, such as https://another.example.com.
        /// Without this, `cloudflared` is started and its quick-tunnel URL is used.
        #[arg(long)]
        public_url: Option<String>,
        #[arg(long, default_value_t = 30)]
        sweep_secs: u64,
    },
}

fn parse_ready_scope(raw: &str) -> another_core::Result<String> {
    another_core::validate_queue_scope(raw)?;
    Ok(raw.to_owned())
}

pub(crate) fn parse_secs(raw: &str) -> anyhow::Result<i64> {
    another_core::parse_duration(raw, true).map_err(|error| anyhow::anyhow!("{error}"))
}

#[derive(Debug, Subcommand)]
pub enum ResourceCmd {
    /// Register a running resource and take the owner lease.
    Register {
        /// model_server | dev_server | port | gpu | container | long_job
        kind: String,
        /// Identity, e.g. ollama@11434, vite@5173, tcp:127.0.0.1:5432, metal:0.
        name: String,
        #[command(flatten)]
        agent: AgentArg,
        #[arg(long)]
        endpoint: Option<String>,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        pid: Option<u32>,
        /// Project path or slug.
        #[arg(long, short = 'p')]
        project: Option<String>,
        #[arg(long)]
        purpose: Option<String>,
        /// Refuse borrowers.
        #[arg(long)]
        exclusive: bool,
        /// Checkout seconds (default 120, clamped to 30..86400).
        #[arg(long)]
        ttl: Option<i64>,
        /// Metadata as key=value (repeatable). Keys are trimmed, nonempty and unique;
        /// malformed or duplicate entries are usage errors (exit 2). Values are kept as given.
        #[arg(long = "meta", value_name = "KEY=VALUE")]
        meta: Vec<String>,
    },
    /// Renew your resource leases (all, or the given ids / kind:name).
    Heartbeat {
        #[command(flatten)]
        agent: AgentArg,
        targets: Vec<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum ClientSel {
    Claude,
    Codex,
    Grok,
    Cursor,
    Agy,
    All,
}

fn clients(sel: &[ClientSel]) -> Vec<Client> {
    let mut out = Vec::new();
    for s in sel {
        let add: &[Client] = match s {
            ClientSel::Claude => &[Client::Claude],
            ClientSel::Codex => &[Client::Codex],
            ClientSel::Grok => &[Client::Grok],
            ClientSel::Cursor => &[Client::Cursor],
            ClientSel::Agy => &[Client::Agy],
            ClientSel::All => &Client::ALL,
        };
        for c in add {
            if !out.contains(c) {
                out.push(*c);
            }
        }
    }
    out
}

#[derive(Debug, Subcommand)]
pub enum HookCmd {
    /// Add Another hooks to client configs (idempotent; backs up files it changes).
    Install {
        /// Clients to configure (repeat or comma-separate).
        #[arg(long, value_delimiter = ',', required = true)]
        client: Vec<ClientSel>,
        /// Show what would change without writing anything.
        #[arg(long)]
        dry_run: bool,
    },
    /// Remove Another hooks from client configs, leaving other hooks untouched.
    Uninstall {
        #[arg(long, value_delimiter = ',', required = true)]
        client: Vec<ClientSel>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Show hook configuration presence; Codex trust and execution are not checked.
    Status,
    /// Called by the hook wrapper; reads the client's JSON on stdin. Always exits 0.
    Run {
        /// Client event kind.
        event: HookEvent,
        /// Which client emitted the event.
        #[arg(long)]
        client: Client,
    },
}

#[derive(Debug, Subcommand)]
pub enum DbCmd {
    /// Prune old local operational rows, take a verified backup, and reclaim disk space.
    Compact {
        /// Prune audit_log rows older than this duration (default: 14d).
        #[arg(long, default_value = "14d")]
        audit_older_than: String,
        /// Prune ended leases, completed operations, closed receipts, old local
        /// lease.renewed events, and expired OAuth rows older than this duration (default: 7d).
        #[arg(long, default_value = "7d")]
        ended_older_than: String,
        /// Report what would be pruned without writing a backup or modifying the database.
        #[arg(long)]
        dry_run: bool,
        /// Confirm local owner authority at a terminal.
        #[arg(long)]
        owner: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum ProjectCmd {
    /// Register a project by path (default: current directory).
    Ensure {
        /// Project directory.
        path: Option<PathBuf>,
    },
    List,
}

#[derive(Debug, Subcommand)]
pub enum AgentCmd {
    /// Register or update an agent.
    Register {
        /// Agent name.
        name: String,
        /// claude | grok | codex | cursor | grok_bot | other
        #[arg(long)]
        program: String,
        /// Project path to scope the name to (enables name@project).
        #[arg(long)]
        project: Option<PathBuf>,
        /// Model name (optional).
        #[arg(long)]
        model: Option<String>,
        /// Freeform agent description (optional).
        #[arg(long)]
        description: Option<String>,
    },
    List,
    Show {
        /// Agent name.
        name: String,
    },
}

#[derive(Debug, Args)]
pub struct ProjectArg {
    /// Project path or slug (default: current directory).
    #[arg(long, short = 'p')]
    pub project: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum HoldCmd {
    /// Ask a local hold's owner to release it; reuse an open ask and close it when the hold ends.
    RequestRelease {
        #[command(flatten)]
        agent: AgentArg,
        /// Hold id from `another holds` or a conflict report.
        hold_id: String,
    },
    /// Acquire holds on paths/globs (exit code 3 on conflict; nothing is granted).
    Acquire {
        #[command(flatten)]
        agent: AgentArg,
        #[command(flatten)]
        project: ProjectArg,
        /// Files or globs.
        #[arg(required = true)]
        paths: Vec<String>,
        /// Checkout seconds (default 120, clamped to 30..86400).
        #[arg(long)]
        ttl: Option<i64>,
        /// Shared instead of exclusive.
        #[arg(long)]
        shared: bool,
        /// Short reason string to help a human decide whether to force a handoff.
        #[arg(long)]
        reason: Option<String>,
        /// Allow a pattern that covers the whole project (`**`, `.`, `**/*.rs`).
        /// Refused without this flag because it blocks every other agent in the checkout.
        #[arg(long)]
        repo_wide: bool,
    },
    /// Report conflicts for paths without acquiring (exit code 3 on conflict).
    Check {
        #[command(flatten)]
        agent: AgentArg,
        #[command(flatten)]
        project: ProjectArg,
        /// Files or globs.
        #[arg(required = true)]
        paths: Vec<String>,
        /// Check as a shared hold (conflicts only with exclusive holds).
        #[arg(long)]
        shared: bool,
    },
    /// Renew your holds (all, or the given ids).
    Renew {
        #[command(flatten)]
        agent: AgentArg,
        /// Hold ids (empty means all of your live holds).
        hold_ids: Vec<String>,
    },
    /// Release your holds on the given files or directories.
    /// Repair mode also accepts hold IDs and releases all holds when no targets are given.
    Release {
        #[command(flatten)]
        agent: OptionalAgentArg,
        /// Base directory for relative paths: a project path or slug (default: the current
        /// directory). Nothing is registered.
        #[arg(long, short = 'p')]
        project: Option<String>,
        /// File or directory paths. In repair mode, prefix an ID-shaped file name with `./`.
        #[arg(value_name = "PATH")]
        targets: Vec<String>,
    },
}

/// Exit status for a conflict: holds that overlap, or any `conflict` error (acting on a
/// closed request, claiming or completing a request another agent has claimed). Hooks and
/// scripts branch on it. Other errors exit 1, including `forbidden` (for example releasing
/// a request someone else owns), and bad arguments exit 2 (clap).
pub const EXIT_CONFLICT: u8 = 3;
/// Exit status when `another ask --wait` times out before a reply arrives.
pub const EXIT_TIMEOUT: u8 = 5;

/// Stack for the thread the binary runs on.
const CLI_STACK_BYTES: usize = 16 * 1024 * 1024;

/// Run `f` (the whole binary: plugin dispatch, then the CLI) on a thread with a known stack.
/// clap's derive builds the whole command tree in a few very large generated functions; in
/// a debug build their frames use nearly all of a 1 MB stack, which is the main-thread
/// default on Windows, so a pull request that adds a few arguments makes `another init`
/// overflow there (seen on #170 and #177; reproduced on macOS with `ulimit -s 1024`).
/// Plugin dispatch builds the same tree to check built-in names, so it runs on this thread
/// too. If the thread cannot be started, `f` runs on the calling thread.
pub fn with_cli_stack(f: fn() -> ExitCode) -> ExitCode {
    match std::thread::Builder::new()
        .name("another".into())
        .stack_size(CLI_STACK_BYTES)
        .spawn(f)
    {
        // A panic has already printed its message; exit as an uncaught panic would.
        Ok(handle) => handle.join().unwrap_or(ExitCode::from(101)),
        Err(_) => f(),
    }
}

/// The CLI: parse the command line and run it. The binary calls it through
/// [`with_cli_stack`].
pub fn main() -> ExitCode {
    let mut cli = Cli::parse();
    if cli.home.is_none() {
        cli.home = std::env::var_os("ANOTHER_HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from);
    }
    let log_file = match &cli.command {
        Command::Serve { log_file, .. } => log_file.as_deref(),
        _ => None,
    };
    init_tracing(
        matches!(
            cli.command,
            Command::Serve { .. } | Command::Dashboard { .. }
        ),
        log_file,
    );
    let json = cli.json;
    if cli.dev_migrate {
        another_core::allow_dev_migrate();
    }
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            let open_error = err.downcast_ref::<ReadOnlyOpenError>();
            let err = open_error.map_or(&err, |error| &error.0);
            let usage = err.is::<crate::templates::UsageError>();
            let body = match err.downcast_ref::<another_core::Error>() {
                Some(e) => e.body(),
                None => another_core::ErrorBody {
                    code: if usage { "usage" } else { "error" },
                    message: format!("{err:#}"),
                },
            };
            let hint = if json && open_error.is_some() {
                Some("run another doctor")
            } else {
                cli_hint(body.code, &body.message)
            };
            if json {
                let mut out = serde_json::json!({ "error": body });
                if let Some(hint) = hint {
                    out["error"]["hint"] = serde_json::json!(hint);
                }
                let _ = write_stdout_line(&out.to_string());
            } else {
                eprintln!("another: {}", terminal_safe(&body.message));
                if let Some(hint) = hint {
                    eprintln!("hint: {hint}");
                }
            }
            if body.code == "conflict" {
                ExitCode::from(EXIT_CONFLICT)
            } else if usage {
                // A template mistake is a bad command line, like clap's own errors.
                ExitCode::from(2)
            } else {
                ExitCode::FAILURE
            }
        }
    }
}

/// What to do next, for errors whose message only says what happened. The message comes
/// from the core and is shared with MCP, so the CLI's own commands are named here. An
/// error whose message already says what to do (a bad duration, an ambiguous name that
/// lists the choices) gets none.
fn cli_hint(code: &str, message: &str) -> Option<&'static str> {
    if code == "not_found" {
        let hint = if message.starts_with("unknown agent") {
            "List agents with `another agent list`; register one with `another agent register NAME --program PROGRAM --project DIR`."
        } else if message.starts_with("unknown request") {
            "List requests with `another requests` (`--status`, `--owner` to filter)."
        } else if message.starts_with("unknown message") || message.contains("was not delivered to")
        {
            "Message ids are shown by `another inbox` (or `another --unguarded-repair inbox --agent NAME`)."
        } else if message.starts_with("unknown thread") {
            "List threads with `another threads --agent NAME` (add `--unguarded-repair` in a guarded home)."
        } else if message.starts_with("no live hold") {
            "List live holds with `another holds`; this one may have expired or been released."
        } else if message.starts_with("no registered resource")
            || message.starts_with("unknown resource")
        {
            "List resources with `another resources`."
        } else if message.starts_with("unknown token") {
            "List tokens with `another token list`."
        } else {
            return None;
        };
        return Some(hint);
    }
    if code == "db" && message.contains("database is locked") {
        return Some("Another process is writing to the database; run the command again.");
    }
    if code == "db"
        && (message.contains("disk I/O error") || message.contains("database or disk is full"))
    {
        return Some("Another could not write its database. Check free space and write access where the Another home is (for example with `df -h`), then run the command again.");
    }
    None
}

fn init_tracing(serving: bool, log_file: Option<&Path>) {
    let default = if serving { "info" } else { "warn" };
    use tracing_subscriber::filter::FilterExt;
    use tracing_subscriber::layer::SubscriberExt;
    use tracing_subscriber::util::SubscriberInitExt;
    use tracing_subscriber::Layer;
    let user = tracing_subscriber::EnvFilter::try_from_env("ANOTHER_LOG")
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(default));
    // The HTTP client logs each request's full URL at debug and trace, and a webhook or
    // peer URL can carry a token in its path or query. Its log stops at warn whatever
    // ANOTHER_LOG asks for: this filter is applied after the user's, so no directive,
    // however specific its module, can let those events through.
    let http_capped = tracing_subscriber::filter::filter_fn(|meta| {
        let target = meta.target();
        let http = ["ureq", "ureq_proto"].iter().any(|krate| {
            target
                .strip_prefix(krate)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
        });
        !http || *meta.level() <= tracing::Level::WARN
    });
    let filter = user.and(http_capped);
    if let Some(path) = log_file {
        let opened = path
            .parent()
            .map_or(Ok(()), std::fs::create_dir_all)
            .and_then(|()| {
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(path)
            });
        match opened {
            Ok(file) => {
                let _ = tracing_subscriber::registry()
                    .with(
                        tracing_subscriber::fmt::layer()
                            .with_writer(std::sync::Mutex::new(file))
                            .with_ansi(false)
                            .with_filter(filter),
                    )
                    .try_init();
                return;
            }
            Err(e) => eprintln!(
                "another: cannot open log file {}: {e}; logging to stderr",
                path.display()
            ),
        }
    }
    // Colour only on a terminal: the daemon's log is a file under launchd and systemd.
    use std::io::IsTerminal;
    let _ = tracing_subscriber::registry()
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr)
                .with_ansi(std::io::stderr().is_terminal())
                .with_filter(filter),
        )
        .try_init();
}

fn open(home: Option<&Path>) -> anyhow::Result<Store> {
    let home = match home {
        Some(h) => h.to_path_buf(),
        None => another_core::default_home()?,
    };
    Ok(Store::open(&home)?)
}

const MAX_STDIN_BODY_BYTES: usize = 256 * 1024;

pub(crate) fn body_arg(body: String) -> anyhow::Result<String> {
    if body == "-" {
        let cap = MAX_STDIN_BODY_BYTES as u64;
        let mut buf = Vec::new();
        std::io::stdin().take(cap + 1).read_to_end(&mut buf)?;
        anyhow::ensure!(
            buf.len() as u64 <= cap,
            "message body from stdin exceeds {MAX_STDIN_BODY_BYTES} bytes"
        );
        String::from_utf8(buf).context("message body from stdin must be valid UTF-8")
    } else {
        Ok(body)
    }
}

/// Write `text` to stdout, treating `BrokenPipe` (such as piping to `head`) as a clean stop.
pub(crate) fn write_stdout(text: &str) -> std::io::Result<()> {
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    match handle
        .write_all(text.as_bytes())
        .and_then(|()| handle.flush())
    {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(e),
    }
}

/// Write one line to stdout, returning `Ok(false)` if the reader closed the pipe (`BrokenPipe`).
pub(crate) fn write_stdout_line_status(line: &str) -> std::io::Result<bool> {
    use std::io::Write;
    let stdout = std::io::stdout();
    let mut handle = stdout.lock();
    match writeln!(handle, "{line}").and_then(|()| handle.flush()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(e),
    }
}

/// Write one line to stdout, treating `BrokenPipe` as a clean stop.
pub(crate) fn write_stdout_line(line: &str) -> std::io::Result<()> {
    write_stdout_line_status(line).map(|_| ())
}

/// Whether a `--project` value names a directory rather than a project slug.
pub(crate) fn looks_like_path(p: &str) -> bool {
    p.contains('/') || p.contains('\\') || p == "." || p == ".."
}

fn abs(path: &Path) -> anyhow::Result<String> {
    let p = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    Ok(p.to_string_lossy().into_owned())
}

/// A project directory as the filesystem resolves it, the way the edit hook resolves files,
/// so a symlinked spelling names the same project instead of registering a second one. A
/// project already registered under the spelling as given, and not under the resolved one
/// (rows from before paths were resolved), keeps its row.
pub(crate) fn project_dir(store: &Store, path: &Path) -> anyhow::Result<String> {
    let given = abs(path)?;
    // Without Windows' `\\?\` verbatim prefix, which canonicalizing adds and no client
    // sends: the store rewrites separators to `/`, and a verbatim path does not accept them.
    let real = crate::bin_path::strip_win32_verbatim(
        &hooks::resolve_existing(Path::new(&given)).to_string_lossy(),
    );
    if real != given && store.project(&real).is_err() && store.project(&given).is_ok() {
        return Ok(given);
    }
    Ok(real)
}

/// Marks database open failures so the JSON error can add a doctor hint.
#[derive(Debug)]
struct ReadOnlyOpenError(anyhow::Error);

impl std::fmt::Display for ReadOnlyOpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

impl std::error::Error for ReadOnlyOpenError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.0.source()
    }
}

/// Open an initialized database for a read-only CLI report without migrating or sweeping.
pub(crate) fn open_read_only(home: &Path, busy: Duration) -> anyhow::Result<Store> {
    if !home.join(another_core::DB_FILE).exists() {
        let error = anyhow::anyhow!(
            "no Another database in {}; run `another init` first",
            home.display()
        );
        return Err(ReadOnlyOpenError(error).into());
    }
    Ok(Store::open_read_only(home, busy).map_err(|error| ReadOnlyOpenError(error.into()))?)
}

fn board_command(
    home: &Path,
    json: bool,
    project: Option<&str>,
    since: &str,
    limit: u32,
) -> anyhow::Result<ExitCode> {
    let store = open_read_only(home, Duration::from_secs(5))?;
    let since_ms = Since::parse_time(since, store.now())?;
    let project = match project {
        Some(p) if looks_like_path(p) => Some(project_dir(&store, Path::new(p))?),
        Some(p) => Some(p.to_string()),
        None => None,
    };
    let board = store.board(another_core::BoardQuery {
        project,
        since_ms: Some(since_ms),
        limit,
        confined: false,
        scope: None,
    })?;
    Ok(emit(json, &board, output::board))
}

/// Resolve `--project`: a path (ensured on the fly) or an existing slug; default cwd.
fn project_key(store: &Store, actor: &str, project: Option<String>) -> anyhow::Result<String> {
    match project {
        Some(p) if !looks_like_path(&p) => Ok(p),
        Some(p) => Ok(store
            .ensure_project(actor, &project_dir(store, Path::new(&p))?)?
            .abs_path),
        None => Ok(store
            .ensure_project(actor, &project_dir(store, &std::env::current_dir()?)?)?
            .abs_path),
    }
}

/// Hold paths resolved through symlinks to the project-relative path they reach, so a hold
/// taken through an alias covers the real files, as the edit guard sees them. For a glob,
/// its literal directory part is resolved and the pattern kept (`alias/**` with
/// `alias -> src` becomes `src/**`). Paths that resolve outside the project are passed on
/// as given.
pub(crate) fn resolve_hold_paths(store: &Store, project: &str, paths: Vec<String>) -> Vec<String> {
    let Ok(p) = store.project(project) else {
        return paths;
    };
    let root = Path::new(&p.abs_path);
    let real_root = hooks::resolve_existing(root);
    // Project-relative form of a literal path ("" for the root), or None if outside.
    let relative = |literal: &str| -> Option<String> {
        let full = if Path::new(literal).is_absolute() {
            PathBuf::from(literal)
        } else {
            root.join(literal)
        };
        let real = hooks::resolve_existing(&full);
        real.strip_prefix(&real_root)
            .ok()
            .map(|rel| rel.to_string_lossy().into_owned())
    };
    paths
        .into_iter()
        .map(|raw| match raw.find(['*', '?', '[', '{']) {
            Some(meta) => {
                // The literal directories before the first wildcard, if any.
                let Some(slash) = raw[..meta].rfind('/') else {
                    return raw;
                };
                let (dir, pattern) = (&raw[..slash], &raw[slash + 1..]);
                match relative(dir) {
                    Some(rel) if rel.is_empty() => pattern.to_string(),
                    Some(rel) => format!("{rel}/{pattern}"),
                    None => raw,
                }
            }
            None => match relative(&raw) {
                Some(rel) if !rel.is_empty() => rel,
                _ => raw,
            },
        })
        .collect()
}

/// Whether a `hold release` argument is shaped like a hold id: the 26 characters of a ULID
/// (`store::new_id`), in the alphabet and case ids are printed in.
fn is_hold_id(arg: &str) -> bool {
    arg.len() == 26
        && arg
            .bytes()
            .all(|b| b"0123456789ABCDEFGHJKMNPQRSTVWXYZ".contains(&b))
}

/// `another hold release`: every hold of the agent's, or the ones its arguments name.
/// Returns the released ids and what to tell the caller about paths that released nothing.
///
/// An argument is a hold id, a path or a glob:
///
/// - a hold id by its shape ([`is_hold_id`]);
/// - a path when it names an existing file or directory, whatever characters it contains,
///   and whenever it has no wildcard. It is resolved from the file, as the edit hook does
///   it, so it works from any directory and for a file in another checkout. One that is
///   letters and digits only and names nothing on disk may be a mistyped id: if no hold
///   of the caller's names that path, covers it or lies below it, the command fails and
///   releases nothing by path, where any other path with nothing held gets a note.
///   `./NAME` is always a path;
/// - otherwise a glob, which releases the caller's hold with exactly that pattern in the
///   project at or nearest above the base directory.
///
/// `--project` only sets the directory relative arguments are joined to. Nothing here
/// registers a project: this is a different path from [`project_key`].
fn release_holds(
    store: &Store,
    agent: &str,
    project: Option<String>,
    targets: Vec<String>,
) -> anyhow::Result<(Vec<String>, Vec<String>)> {
    if targets.is_empty() {
        return Ok((store.release_holds(agent, &[])?, Vec::new()));
    }
    let base = match project {
        None => std::env::current_dir()?,
        Some(p) if looks_like_path(&p) => PathBuf::from(abs(Path::new(&p))?),
        // A slug must exist; a path is used as a directory whether registered or not.
        Some(slug) => PathBuf::from(store.project(&slug)?.abs_path),
    };
    let (mut ids, mut paths, mut globs) = (Vec::new(), Vec::new(), Vec::new());
    for target in targets {
        let full = base.join(&target);
        let exists = std::fs::symlink_metadata(&full).is_ok();
        if is_hold_id(&target) {
            ids.push(target);
        } else if exists || !target.contains(['*', '?', '[', '{']) {
            paths.push(another_core::ReleasePath {
                // Letters and digits only, and no such file: more likely a mistyped id.
                maybe_id: !exists && target.bytes().all(|b| b.is_ascii_alphanumeric()),
                shown: target,
                path: full,
            });
        } else {
            globs.push(target);
        }
    }
    // Settled before anything is released, so a refused glob releases nothing.
    let glob_project = if globs.is_empty() {
        None
    } else {
        let here = hooks::resolve_existing(&base);
        let nearest = store
            .projects()?
            .into_iter()
            .map(|p| (hooks::resolve_existing(Path::new(&p.abs_path)), p))
            .filter(|(real, _)| here.starts_with(real))
            .max_by_key(|(real, _)| real.components().count());
        match nearest {
            Some((_, p)) => Some(p.abs_path),
            None => anyhow::bail!("no project here; give a file, a directory or a hold id"),
        }
    };
    let mut released: Vec<String> = Vec::new();
    let mut notes = Vec::new();
    // Ids, paths and each glob are released in transactions of their own, so an argument
    // can be refused after earlier ones took effect. The error then says what is already
    // released, so the exit status does not read as "nothing happened".
    let with_released = |released: &[String], e: another_core::Error| {
        use another_core::Error as E;
        if released.is_empty() {
            return e;
        }
        let add = |m: String| {
            format!(
                "{m}; {} hold(s) already released: {}",
                released.len(),
                released.join(", ")
            )
        };
        match e {
            E::NotFound(m) => E::NotFound(add(m)),
            E::Invalid(m) => E::Invalid(add(m)),
            E::Conflict(m) => E::Conflict(add(m)),
            E::Ambiguous(m) => E::Ambiguous(add(m)),
            E::Forbidden(m) => E::Forbidden(add(m)),
            other => other,
        }
    };
    if !ids.is_empty() {
        released.extend(store.release_holds(agent, &ids)?);
    }
    if !paths.is_empty() {
        let done = store
            .release_paths(agent, &paths, None)
            .map_err(|e| with_released(&released, e))?;
        released.extend(done.released);
        notes.extend(done.notes);
    }
    if let Some(project) = glob_project {
        for glob in &globs {
            let done = store
                .release_pattern(agent, &project, glob)
                .map_err(|e| with_released(&released, e))?;
            released.extend(done.released);
            notes.extend(done.notes);
        }
    }
    Ok((released, notes))
}

/// Same as [`emit`], plus a boolean that is `false` when stdout hit `BrokenPipe`.
fn emit_open<T: Serialize>(
    json: bool,
    value: &T,
    human: impl FnOnce(&T) -> String,
) -> (ExitCode, bool) {
    if json {
        match serde_json::to_string_pretty(value) {
            Ok(serialized) => match write_stdout_line_status(&serialized) {
                Ok(open) => (ExitCode::SUCCESS, open),
                Err(e) => {
                    eprintln!("another: failed writing output: {e}");
                    (ExitCode::FAILURE, false)
                }
            },
            Err(e) => {
                let err_json = serde_json::json!({
                    "error": { "code": "error", "message": format!("failed serializing JSON output: {e}") }
                });
                let _ = write_stdout_line(&err_json.to_string());
                (ExitCode::FAILURE, false)
            }
        }
    } else {
        let text = human(value);
        if text.is_empty() {
            return (ExitCode::SUCCESS, true);
        }
        match write_stdout_line_status(&terminal_safe(text.trim_end())) {
            Ok(open) => (ExitCode::SUCCESS, open),
            Err(e) => {
                eprintln!("another: failed writing output: {e}");
                (ExitCode::FAILURE, false)
            }
        }
    }
}

pub(crate) fn emit<T: Serialize>(
    json: bool,
    value: &T,
    human: impl FnOnce(&T) -> String,
) -> ExitCode {
    emit_open(json, value, human).0
}

/// Text for a person's terminal. Names, paths, subjects and reasons in human output come
/// from other agents and other machines, and a file name can hold ESC or BEL: an OSC or
/// CSI sequence there would retitle, clear or rewrite the operator's terminal. Every
/// control or bidi-override character except the line breaks and tabs the renderers use
/// for layout becomes `?` (the D75 rule, applied where text reaches a terminal). `--json`
/// output keeps the exact text: JSON escapes C0 controls, but DEL, C1 and bidi characters
/// stay raw UTF-8, for the reading program to handle (D97).
/// Make relative file subjects in a contract envelope absolute from `cwd`, the folder
/// the caller ran `another adapter event` in.
fn absolutize_file_targets(envelope: &mut another_core::AgentEnvelope, cwd: &Path) {
    let absolute = |p: &mut String| {
        if !Path::new(p.as_str()).is_absolute() {
            *p = cwd.join(p.as_str()).to_string_lossy().into_owned();
        }
    };
    match &mut envelope.operation {
        another_core::AgentOperation::Checkout { checkout, .. }
            if checkout.subject_kind == another_core::SubjectKind::File =>
        {
            absolute(&mut checkout.subject_key);
        }
        another_core::AgentOperation::EditBegin { targets, .. } => {
            targets.iter_mut().for_each(absolute);
        }
        _ => {}
    }
}

pub(crate) fn terminal_safe(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\n' | '\t' => c,
            c if another_core::is_unsafe_text_char(c) => '?',
            c => c,
        })
        .collect()
}

/// An OAuth client's name inside one row of the `another oauth` commands. The operator
/// approves a client from these rows, and a name stored before registration refused
/// control characters (D97) can hold a line break, which [`terminal_safe`] keeps. It is
/// one shown line of at most 120 characters inside quotes it cannot close, as the hooks
/// show a sender's text, so it cannot pass as the fields that follow it. A redirect host
/// is shown by [`another_core::shown_redirect_host`].
fn client_shown(text: &str) -> String {
    hooks::quoted_to(text, 120)
}

fn run(cli: Cli) -> anyhow::Result<ExitCode> {
    let json = cli.json;
    let home = cli.home.as_deref();
    if matches!(&cli.command, Command::Instructions) {
        let text = crate::agent_instructions::TEXT;
        return Ok(emit(
            json,
            &serde_json::json!({"instructions": text}),
            |_| text.into(),
        ));
    }
    // The template listing needs no sender, recipient or database (FINDINGS-177 T1, T2).
    if matches!(&cli.command, Command::Send { template: Some(name), .. } if name == "list") {
        if json {
            write_stdout_line(&crate::templates::listing_json().to_string())?;
        } else {
            write_stdout(&crate::templates::listing())?;
        }
        return Ok(ExitCode::SUCCESS);
    }
    if !cli.unguarded_repair {
        if let Some(result) = crate::agent_cli::run(&cli)? {
            return Ok(result);
        }
    }
    if let Some(path) = &cli.credential {
        use crate::adapter_stdio::Session;
        let home = home
            .map(Path::to_path_buf)
            .map_or_else(another_core::default_home, Ok)?;
        let session = || {
            Session::from_credential(Store::open_quick(&home, Duration::from_millis(2000))?, path)
        };
        match &cli.command {
            Command::Leave => session()?.close()?,
            Command::Adapter(AdapterCmd::Call) => {
                write_stdout_line(&crate::adapter_stdio::call(&session()?)?.to_string())?;
            }
            _ => anyhow::bail!(
                "use --credential with inbox, send, ask, reply, ack, hold <paths>, hold release, heartbeat, leave or adapter call"
            ),
        }
        return Ok(ExitCode::SUCCESS);
    }
    match &cli.command {
        Command::Join { name, away_after } => {
            anyhow::ensure!(!cli.unguarded_repair, "join requires guarded participation");
            let result = crate::adapter_stdio::Session::enroll(open(home)?, name, *away_after)?
                .onboarding()?;
            if json {
                write_stdout_line(&result.to_string())?;
            } else if let Some(line) = result["instruction"].as_str() {
                write_stdout_line(line)?;
            }
            return Ok(ExitCode::SUCCESS);
        }
        Command::RemoveJoined {
            address,
            away_older_than,
            dry_run,
            owner,
        } => {
            let dir = home
                .map(Path::to_path_buf)
                .map_or_else(another_core::default_home, Ok)?;
            if let Some(raw_duration) = away_older_than {
                let dur_secs = another_core::parse_duration(raw_duration, true)?;
                let dur_ms = dur_secs
                    .checked_mul(1_000)
                    .context("duration is too large")?;
                // Always preview read-only first so a refused invocation never initializes
                // or migrates a database, and lock confirmation to the exact previewed set.
                let preview =
                    open_read_only(&dir, Duration::from_secs(5))?.stale_joined_actors(dur_ms)?;
                if *dry_run {
                    let names: Vec<&str> = preview.iter().map(|a| a.name.as_str()).collect();
                    return Ok(emit(
                        json,
                        &serde_json::json!({
                            "dry_run": true,
                            "away_older_than": raw_duration,
                            "count": preview.len(),
                            "actors": preview,
                        }),
                        |_| {
                            if names.is_empty() {
                                format!("no joined actors away for at least {raw_duration}")
                            } else {
                                format!(
                                    "would remove {} joined actor(s) away for at least {}:\n  {}",
                                    names.len(),
                                    raw_duration,
                                    names.join("\n  ")
                                )
                            }
                        },
                    ));
                }
                anyhow::ensure!(*owner, "removing joined actors requires --owner");
                if preview.is_empty() {
                    return Ok(emit(
                        json,
                        &serde_json::json!({
                            "dry_run": false,
                            "away_older_than": raw_duration,
                            "count": 0,
                            "removed": [],
                        }),
                        |_| format!("no joined actors away for at least {raw_duration}"),
                    ));
                }
                crate::queue_cli::owner_terminal()?;
                crate::queue_cli::owner_confirm(&format!(
                    "Remove {} joined actor(s) away for at least {raw_duration} and revoke their credentials",
                    preview.len()
                ))?;
                let approved: Vec<(String, i64)> = preview
                    .iter()
                    .map(|a| (a.actor_id.clone(), a.session_epoch))
                    .collect();
                let store = open(Some(&dir))?;
                let removed = store.remove_joined_actors_away(dur_ms, Some(&approved))?;
                let db = store
                    .db_path()
                    .and_then(Path::parent)
                    .context("missing Another home")?;
                let mut cred_warnings = Vec::new();
                for actor in &removed {
                    let cred = crate::adapter_stdio::credential_path(db, &actor.actor_id);
                    if let Err(err) = crate::adapter_stdio::remove_credential(&cred) {
                        cred_warnings.push(format!("{}: {err:#}", cred.display()));
                    }
                }
                for warn in &cred_warnings {
                    eprintln!(
                        "another: warning: credential file cleanup failed: {}",
                        terminal_safe(warn)
                    );
                }
                let names: Vec<String> = removed.iter().map(|a| a.name.clone()).collect();
                return Ok(emit(
                    json,
                    &serde_json::json!({
                        "dry_run": false,
                        "away_older_than": raw_duration,
                        "count": removed.len(),
                        "removed": names,
                        "credential_warnings": cred_warnings,
                    }),
                    |_| format!("removed {} joined actor(s)", removed.len()),
                ));
            }
            let address = address
                .as_deref()
                .context("provide an actor address or --away-older-than DURATION")?;
            if *dry_run {
                let store = open_read_only(&dir, Duration::from_secs(5))?;
                let actor = store
                    .find_joined_actor(address)?
                    .ok_or_else(|| another_core::Error::NotFound("joined actor address".into()))?;
                return Ok(emit(
                    json,
                    &serde_json::json!({
                        "dry_run": true,
                        "count": 1,
                        "actors": [actor.name],
                    }),
                    |_| format!("would remove joined actor {}", actor.name),
                ));
            }
            anyhow::ensure!(*owner, "removing a joined actor requires --owner");
            crate::queue_cli::owner_terminal()?;
            crate::queue_cli::owner_confirm("Remove this joined actor and revoke its credential")?;
            let store = open(Some(&dir))?;
            let actor = store.agent(address)?;
            store.remove_joined_actor(address)?;
            let db = store
                .db_path()
                .and_then(Path::parent)
                .context("missing Another home")?;
            crate::adapter_stdio::remove_credential(&crate::adapter_stdio::credential_path(
                db,
                &actor.agent_id,
            ))?;
            return Ok(ExitCode::SUCCESS);
        }
        Command::Leave | Command::Adapter(AdapterCmd::Call) => {
            anyhow::bail!("this command requires --credential")
        }
        _ => {}
    }
    if let Command::Serve {
        stdio,
        join,
        ready_work,
        ready_scope,
        bind,
        auth,
        allow_remote_bind,
        allowed_hosts,
        public_url,
        federation,
        dashboard,
        no_dashboard,
        sweep_secs,
        no_wake,
        no_alerts,
        wake_secs,
        log_file: _,
    } = &cli.command
    {
        if *ready_work {
            let home = match home {
                Some(home) => home.to_path_buf(),
                None => another_core::default_home()?,
            };
            if !home.join(another_core::DB_FILE).is_file() {
                anyhow::bail!(
                    "--ready-work requires an existing Another database at {}",
                    home.display()
                );
            }
            let store = Store::open_read_only(&home, Duration::from_secs(5))?;
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()?;
            rt.block_on(crate::serve::serve_stdio_ready_work_scoped(
                store,
                ready_scope.clone(),
            ))?;
            return Ok(ExitCode::SUCCESS);
        }
        let store = open(home)?;
        let every = Duration::from_secs((*sweep_secs).max(1));
        let oauth = match public_url {
            Some(url) => Some(crate::oauth_http::parse_public_url(url)?),
            None => None,
        };
        let alerts_home = if *auth || *no_alerts || *federation {
            None
        } else {
            Some(match home {
                Some(h) => h.to_path_buf(),
                None => another_core::default_home()?,
            })
        };
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        let dashboard_flag = match (*dashboard, *no_dashboard) {
            (true, _) => Some(true),
            (_, true) => Some(false),
            _ => None,
        };
        if *stdio && *dashboard {
            eprintln!("another: --dashboard needs the HTTP server; stdio has no dashboard");
        }
        let result = rt.block_on(async {
            if *stdio {
                match join {
                    Some(label) => crate::serve::serve_joined_stdio(store, every, label).await,
                    None => {
                        crate::serve::serve_stdio_with_policy(store, every, cli.unguarded_repair)
                            .await
                    }
                }
            } else {
                let opts = crate::serve::HttpOptions {
                    legacy_repair: cli.unguarded_repair,
                    auth: *auth,
                    allow_remote_bind: *allow_remote_bind,
                    allowed_hosts: allowed_hosts.clone(),
                    oauth,
                    // `serve_http` replaces this with the port it actually bound.
                    bound_port: 0,
                    federation: *federation,
                    dashboard_flag,
                    dashboard: crate::dashboard::DashboardMode::Off,
                    dashboard_bound: None,
                    // Push belongs to the local daemon, not to a server published for
                    // remote peers (`--auth`), so two servers never wake the same agent.
                    push_every: (!*auth && !*no_wake)
                        .then(|| Duration::from_secs((*wake_secs).max(1))),
                    // Alerts too: one dispatcher, on the local daemon.
                    alerts_home: alerts_home.clone(),
                };
                crate::serve::serve_http(store, bind, opts, every).await
            }
        });
        // Background passes are told to stop on shutdown; never wait on one for long.
        rt.shutdown_timeout(Duration::from_secs(3));
        result?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Remote(RemoteCmd::Up {
        bind,
        public_url,
        sweep_secs,
    }) = &cli.command
    {
        let store = open(home)?;
        let every = Duration::from_secs((*sweep_secs).max(1));
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        rt.block_on(crate::publish::remote_up(
            store,
            bind,
            public_url.as_deref(),
            every,
        ))?;
        return Ok(ExitCode::SUCCESS);
    }
    if let Command::Dashboard { bind, no_open } = &cli.command {
        let store = open(home)?;
        let bind = bind.clone();
        let open_browser = !*no_open && !json;
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()?;
        rt.block_on(crate::dashboard::serve_standalone(
            store,
            &bind,
            open_browser,
            json,
        ))?;
        return Ok(ExitCode::SUCCESS);
    }

    let another_home = || -> anyhow::Result<PathBuf> {
        Ok(match home {
            Some(h) => h.to_path_buf(),
            None => another_core::default_home()?,
        })
    };
    if let Command::Hook(cmd) = &cli.command {
        return hook_command(cmd, json, another_home, cli.unguarded_repair);
    }
    if let Command::Setup {
        dry_run,
        append_instructions,
    } = &cli.command
    {
        let planned_append = append_instructions
            .as_deref()
            .map(|path| crate::agent_instructions::append(path, true))
            .transpose()?;
        let env = HookEnv::detect(another_home()?)?;
        let path = std::env::var_os("PATH").unwrap_or_default();
        let mut report = hooks::setup(&env, &path, *dry_run)?;
        report
            .notes
            .push(match (append_instructions, planned_append) {
                (_, Some(plan)) if *dry_run => plan,
                (Some(path), _) => crate::agent_instructions::append(path, false)?,
                (None, _) => {
                    "Use --append-instructions FILE to add this to your agent instructions.".into()
                }
            });
        #[derive(Serialize)]
        struct SetupReport {
            #[serde(flatten)]
            hooks: hooks::HookReport,
            instructions: &'static str,
        }
        let report = SetupReport {
            hooks: report,
            instructions: crate::agent_instructions::TEXT,
        };
        return Ok(emit(json, &report, |report| {
            format!(
                "{}\n{}",
                output::hook_report(&report.hooks),
                report.instructions
            )
        }));
    }
    if let Command::Daemon(cmd) = &cli.command {
        return daemon_command(cmd, json, another_home()?);
    }
    if let Command::Board {
        project,
        since,
        limit,
    } = &cli.command
    {
        return board_command(&another_home()?, json, project.as_deref(), since, *limit);
    }
    if let Command::Needs { brief, limit } = &cli.command {
        // Before any Store::open, which would create the home and migrate the database.
        return crate::needs::run(&another_home()?, json, *brief, *limit);
    }
    if let Command::Doctor { bind } = &cli.command {
        // Before any Store::open, which would create the home and migrate the database.
        let report = crate::doctor::run(&crate::doctor::Inputs {
            another_home: another_home()?,
            bind: bind.clone(),
        });
        let printed = emit(json, &report, crate::doctor::render);
        return Ok(if report.ok {
            printed
        } else {
            ExitCode::FAILURE
        });
    }
    if let Command::Db(DbCmd::Compact {
        audit_older_than,
        ended_older_than,
        dry_run,
        owner,
    }) = &cli.command
    {
        let audit_ms = another_core::parse_duration(audit_older_than, true)?
            .checked_mul(1_000)
            .context("--audit-older-than duration is too large")?;
        let ended_ms = another_core::parse_duration(ended_older_than, true)?
            .checked_mul(1_000)
            .context("--ended-older-than duration is too large")?;
        let opts = another_core::CompactOptions {
            audit_older_than_ms: audit_ms,
            ended_older_than_ms: ended_ms,
            dry_run: *dry_run,
        };
        if *dry_run {
            let store = open_read_only(&another_home()?, Duration::from_secs(5))?;
            let report = store.compact(opts)?;
            return Ok(emit(json, &report, format_compact_report));
        }
        anyhow::ensure!(*owner, "compacting the database requires --owner");
        let dir = another_home()?;
        let preview = open_read_only(&dir, Duration::from_secs(5))?.compact(
            another_core::CompactOptions {
                dry_run: true,
                ..opts
            },
        )?;
        crate::queue_cli::owner_terminal()?;
        crate::queue_cli::owner_confirm(&format!(
            "Back up, prune {} local operational row(s), and vacuum {}",
            preview.pruned.total(),
            dir.join(another_core::DB_FILE).display()
        ))?;
        let store = open(Some(&dir))?;
        let report = store.compact(opts)?;
        return Ok(emit(json, &report, format_compact_report));
    }

    if let Command::Adapter(cmd) = &cli.command {
        if let AdapterCmd::NativeReady(action) = cmd {
            anyhow::ensure!(
                !cli.unguarded_repair,
                "native ready discovery requires guarded participation"
            );
            anyhow::ensure!(cfg!(unix), "guarded native ready discovery requires Unix");
            let home = another_home()?;
            let state = match action {
                NativeReadyCmd::Enable {
                    scope,
                    include_codex,
                } => {
                    let store = open(Some(&home))?;
                    let grant = store.enable_native_ready(scope)?;
                    let marker = crate::native_ready::install(&home, &grant.generation)?;
                    if *include_codex {
                        store.allow_codex_native_ready(&grant)?;
                    }
                    serde_json::json!({"enabled":true,"scope":grant.scope,"marker":marker})
                }
                NativeReadyCmd::Disable => {
                    let store = open(Some(&home))?;
                    if let Some(grant) = store.disable_native_ready()? {
                        crate::native_ready::remove(&home, &grant.generation).context(
                            "discovery revoked, but its retired marker could not be removed",
                        )?;
                    }
                    serde_json::json!({"enabled":false})
                }
                NativeReadyCmd::Status => {
                    let busy = Duration::from_millis(300);
                    let (grant, codex_grant) = match Store::inspect(&home, busy) {
                        Err(another_core::Error::NotFound(_)) => (None, None),
                        Ok(db) if db.known && db.version < 18 => (None, None),
                        Ok(_) => {
                            let store = Store::open_read_only(&home, busy)?;
                            (
                                store.native_ready_grant()?,
                                store.codex_native_ready_grant()?,
                            )
                        }
                        Err(error) => return Err(error.into()),
                    };
                    let include_codex = grant
                        .as_ref()
                        .zip(codex_grant.as_ref())
                        .is_some_and(|(g, c)| g.generation == c.generation && g.scope == c.scope);
                    serde_json::json!({"enabled":grant.is_some(),"scope":grant.map(|g| g.scope),"include_codex":include_codex})
                }
            };
            write_stdout_line(&state.to_string())?;
            return Ok(ExitCode::SUCCESS);
        }
        if let AdapterCmd::Stdio { label } = cmd {
            anyhow::ensure!(
                !cli.unguarded_repair,
                "stdio adapter refuses --unguarded-repair"
            );
            crate::adapter_stdio::run(open(home)?, label)?;
            return Ok(ExitCode::SUCCESS);
        }
        if matches!(cmd, AdapterCmd::Enroll) {
            let home = another_home()?;
            write_stdout_line(
                &crate::native_hooks::enroll(&open(Some(&home))?, &home)?.to_string(),
            )?;
            return Ok(ExitCode::SUCCESS);
        }
        if let AdapterCmd::Outbox(action) = cmd {
            anyhow::ensure!(
                !cli.unguarded_repair,
                "native outbox grants refuse --unguarded-repair"
            );
            let home = another_home()?;
            let store = open(Some(&home))?;
            let result = match action {
                OutboxCmd::Allow { from, to } => {
                    crate::native_outbox::allow(&store, &home, from, to)?
                }
                OutboxCmd::Revoke { grant_id } => crate::native_outbox::revoke(&store, grant_id)?,
            };
            write_stdout_line(&result.to_string())?;
            return Ok(ExitCode::SUCCESS);
        }
        if let AdapterCmd::CodexInbox(action) = cmd {
            anyhow::ensure!(
                !cli.unguarded_repair,
                "native Codex inbox policy refuses --unguarded-repair"
            );
            anyhow::ensure!(cfg!(unix), "native Codex inbox requires Unix");
            let home = another_home()?;
            let store = if matches!(action, CodexInboxCmd::Status) {
                Store::open_quick(&home, Duration::from_millis(2000))?
            } else {
                open(Some(&home))?
            };
            let state = match action {
                CodexInboxCmd::Enable => {
                    let generation = crate::codex_inbox::enable(&store, &home)?;
                    serde_json::json!({"enabled": true, "generation": generation})
                }
                CodexInboxCmd::Disable => {
                    store.disable_codex_inbox()?;
                    serde_json::json!({"enabled": false, "generation": serde_json::Value::Null})
                }
                CodexInboxCmd::Status => {
                    let generation = store.codex_inbox_generation()?;
                    serde_json::json!({"enabled": generation.is_some(), "generation": generation})
                }
            };
            write_stdout_line(&state.to_string())?;
            return Ok(ExitCode::SUCCESS);
        }
        let envelope = match cmd {
            AdapterCmd::Call => unreachable!("handled above"),
            AdapterCmd::InboxMarker => {
                anyhow::ensure!(!cli.unguarded_repair, "inbox marker requires guarded hooks");
                let path = crate::native_inbox::install(&another_home()?)?;
                if json {
                    write_stdout_line(&serde_json::json!({"path":path}).to_string())?;
                } else {
                    write_stdout_line(&path.display().to_string())?;
                }
                return Ok(ExitCode::SUCCESS);
            }
            AdapterCmd::Outbox(_) => unreachable!("handled above"),
            AdapterCmd::CodexInbox(_) => unreachable!("handled above"),
            AdapterCmd::NativeReady(_) => unreachable!("handled above"),
            AdapterCmd::Enroll => unreachable!("handled above"),
            AdapterCmd::Stdio { .. } => unreachable!("handled above"),
            AdapterCmd::Event => {
                let mut raw = String::new();
                std::io::stdin()
                    .take(1024 * 1024 + 1)
                    .read_to_string(&mut raw)?;
                anyhow::ensure!(raw.len() <= 1024 * 1024, "contract envelope exceeds 1 MiB");
                // Serde errors can quote input values from this private channel.
                let mut envelope = serde_json::from_str::<another_core::AgentEnvelope>(&raw)
                    .map_err(|e| {
                        anyhow::anyhow!(
                            "invalid contract envelope at line {}, column {}",
                            e.line(),
                            e.column()
                        )
                    })?;
                // This process runs in its caller's working folder; core never guesses one.
                absolutize_file_targets(&mut envelope, &std::env::current_dir()?);
                envelope
            }
            AdapterCmd::Status => another_core::AgentEnvelope {
                major: 1,
                minor: 0,
                request_id: "status".into(),
                required_features: Vec::new(),
                operation: another_core::AgentOperation::Status,
            },
        };
        let store = match envelope.operation {
            another_core::AgentOperation::Inbox { ref actor } => {
                let dir = another_home()?;
                let read = Store::open_read_only(&dir, Duration::from_millis(300))?;
                if read.is_joined_actor(&actor.actor_id)? {
                    Store::open_quick(&dir, Duration::from_millis(300))?
                } else {
                    read
                }
            }
            another_core::AgentOperation::Status => {
                Store::open_quick(&another_home()?, Duration::from_millis(300))?
            }
            _ => open(home)?,
        };
        let response = store.agent_contract(envelope)?;
        write_stdout_line(&response.to_string())?;
        return Ok(ExitCode::SUCCESS);
    }

    let store = if matches!(
        cli.command,
        Command::Resources { .. } | Command::Orphans { .. }
    ) {
        let home = home
            .map(Path::to_path_buf)
            .map_or_else(another_core::default_home, Ok)?;
        open_read_only(&home, Duration::from_secs(5))?
    } else if matches!(cli.command, Command::Status { .. }) {
        Store::open_quick(&another_home()?, Duration::from_millis(2000))?
    } else {
        open(home)?
    };
    // Core refuses name-selected mutation unless the handle is the explicit repair one.
    let store = if cli.unguarded_repair {
        store.unguarded_repair()
    } else {
        store
    };
    let requires_actor = match &cli.command {
        // The owner's switch for headless resume: a terminal and a typed yes, below.
        Command::Wake {
            cmd: Some(WakeCmd::Resume { .. }),
            ..
        } => false,
        Command::Send { .. }
        | Command::Ask { .. }
        | Command::Reply { .. }
        | Command::Ack { .. }
        | Command::Request { .. }
        | Command::Heartbeat { .. }
        | Command::Borrow { .. }
        | Command::Release { .. }
        | Command::Resource(_)
        | Command::Wake { .. }
        | Command::Hold {
            command:
                Some(
                    HoldCmd::Acquire { .. }
                    | HoldCmd::Renew { .. }
                    | HoldCmd::Release { .. }
                    | HoldCmd::RequestRelease { .. },
                ),
            ..
        } => true,
        Command::Queue(cmd) => crate::queue_cli::requires_actor(cmd),
        Command::Subscribe(cmd) => crate::alerts_cli::requires_actor(cmd),
        _ => false,
    };
    if requires_actor && !cli.unguarded_repair {
        let mut message = String::from("NO_ACTOR: names and --agent are not authority. Use the private another.agent/1 channel. An operator may explicitly leave guarded participation with --unguarded-repair for legacy records");
        // next, note and done reject --owner: they are run as an agent.
        if matches!(
            cli.command,
            Command::Queue(
                crate::queue_cli::QueueCmd::Propose { .. }
                    | crate::queue_cli::QueueCmd::Admit { .. }
                    | crate::queue_cli::QueueCmd::Reject { .. }
                    | crate::queue_cli::QueueCmd::Edit { .. }
                    | crate::queue_cli::QueueCmd::Release { .. }
            )
        ) || matches!(cli.command, Command::Subscribe(_))
        {
            message.push_str(
                ". To act as the owner at a terminal, add --owner (it asks you to type yes)",
            );
        }
        return Err(another_core::Error::Forbidden(message).into());
    }
    let code = match cli.command {
        Command::Adapter(_)
        | Command::Join { .. }
        | Command::Leave
        | Command::RemoveJoined { .. } => {
            unreachable!("handled above")
        }
        Command::Serve { .. }
        | Command::Dashboard { .. }
        | Command::Hook(_)
        | Command::Setup { .. }
        | Command::Instructions
        | Command::Daemon(_)
        | Command::Board { .. }
        | Command::Needs { .. }
        | Command::Doctor { .. }
        | Command::Db(_)
        | Command::Remote(_) => {
            unreachable!("handled above")
        }
        command @ (Command::Init | Command::Status { .. }) => {
            let mut status = output::Status {
                node: store.node()?,
                db_path: store
                    .db_path()
                    .map(|p| p.display().to_string())
                    .unwrap_or_default(),
                projects: store.projects()?,
                agents: store.agents()?,
                actors: store.contract_actors()?,
                leases: store.right_leases()?,
                operations: store.actor_operations()?,
                authority_now: store.now(),
            };
            let show_all = match command {
                Command::Status { repo, all } => {
                    if let Some(repo) = repo {
                        status.retain_repo(&repo)?;
                    }
                    all
                }
                _ => false,
            };
            emit(json, &status, |s| output::status_text(s, show_all))
        }
        Command::Project(ProjectCmd::Ensure { path }) => {
            let path = match path {
                Some(p) => project_dir(&store, &p)?,
                None => project_dir(&store, &std::env::current_dir()?)?,
            };
            let p = store.ensure_project("cli", &path)?;
            emit(json, &p, |p| format!("{}  {}", p.slug, p.abs_path))
        }
        Command::Project(ProjectCmd::List) => {
            let ps = store.projects()?;
            emit(json, &ps, |ps| {
                ps.iter()
                    .map(|p| format!("{}  {}\n", p.slug, p.abs_path))
                    .collect()
            })
        }
        Command::Agent(AgentCmd::Register {
            name,
            program,
            project,
            model,
            description,
        }) => {
            // Resolved like every other project path, so the spelling used here (a
            // symlink, a Windows short name) names the project MCP and hooks name.
            let project = project
                .as_deref()
                .map(|p| project_dir(&store, Path::new(p)))
                .transpose()?;
            let a = store.register_agent(RegisterAgent {
                name,
                program: program.parse::<Program>()?,
                project,
                model,
                description,
            })?;
            emit(json, &a, |a| {
                format!("registered {} ({})", a.address, a.program)
            })
        }
        Command::Agent(AgentCmd::List) => {
            let agents = store.agents()?;
            emit(json, &agents, |a| output::agents(a))
        }
        Command::Agent(AgentCmd::Show { name }) => {
            let a = store.agent(&name)?;
            emit(json, &a, |a| output::agents(std::slice::from_ref(a)))
        }
        Command::Send {
            from,
            to,
            cc,
            subject,
            body,
            importance,
            ack,
            request,
            due,
            thread,
            template,
            fields,
            recipient: _,
            title: _,
            text: _,
        } => {
            // Optional to clap only so that `--template list` works without it.
            let Some(from) = from else {
                return Err(crate::templates::UsageError(
                    "no sender: pass --from or set ANOTHER_AGENT".into(),
                )
                .into());
            };
            // A template writes the subject and body, and always opens a request.
            let (subject, body) = match &template {
                Some(name) => {
                    let fields = crate::templates::parse_fields(&fields)?;
                    crate::templates::render(name, &fields)?
                }
                None => (subject.unwrap_or_default(), body_arg(body)?),
            };
            if to.is_empty() {
                anyhow::bail!("no recipients: pass --to");
            }
            let m = store.send_message(SendMessage {
                from,
                to,
                cc,
                subject,
                body,
                importance: importance.parse::<Importance>()?,
                ack_required: ack,
                reply_to: None,
                thread_id: thread,
                request: (request || due.is_some() || template.is_some()).then_some(NewRequest {
                    due_in_seconds: due,
                }),
            })?;
            emit(json, &m, output::sent)
        }
        Command::Ask { .. } => {
            anyhow::bail!("ask requires an authenticated actor credential or native session")
        }
        Command::Reply {
            message_id,
            from,
            body,
            all,
            importance,
            ack,
            text,
        } => {
            let m = store.reply(Reply {
                from: from.context("reply needs --from in repair mode")?,
                message_id,
                body: body_arg(body.or(text).context("reply needs a body")?)?,
                all,
                importance: importance.map(|i| i.parse()).transpose()?,
                ack_required: ack,
            })?;
            emit(json, &m, output::sent)
        }
        Command::Inbox {
            agent,
            unread,
            urgent,
            limit,
            new,
            after,
            wait,
        } => {
            anyhow::ensure!(!new, "inbox --new requires an actor credential");
            anyhow::ensure!(
                after.is_none() && wait.is_none(),
                "inbox --after and --wait require an actor credential"
            );
            let inbox = store.inbox(
                &agent.agent.context("inbox needs --agent in repair mode")?,
                InboxQuery {
                    unread_only: unread,
                    urgent_only: urgent,
                    limit,
                },
            )?;
            emit(json, &inbox, output::inbox)
        }
        Command::Ack {
            agent,
            message_ids,
            mark_read_only,
        } => {
            let who = agent.agent.context("ack needs --agent in repair mode")?;
            let out = store.acknowledge(&who, &message_ids, !mark_read_only)?;
            emit(json, &out, |o| {
                format!(
                    "{} updated, {} unchanged",
                    o.updated.len(),
                    o.unchanged.len()
                )
            })
        }
        Command::Threads { agent, limit } => {
            let threads = store.threads(&agent.agent, limit)?;
            emit(json, &threads, |t| output::threads(t))
        }
        Command::Thread { thread_id } => {
            let thread = store.thread(&thread_id)?;
            emit(json, &thread, output::thread)
        }
        Command::Requests {
            status,
            owner,
            limit,
        } => {
            let reqs = store.requests(RequestFilter {
                status: status.map(|s| s.parse::<RequestStatus>()).transpose()?,
                owner,
                limit,
            })?;
            emit(json, &reqs, |r| output::requests(r))
        }
        Command::Request {
            action,
            request_id,
            agent,
            note,
            due,
        } => {
            let r = store.update_request(RequestUpdate {
                agent: agent.agent,
                request_id,
                action: action.parse::<RequestAction>()?,
                note,
                due_in_seconds: due,
            })?;
            emit(json, &r, |r| output::requests(std::slice::from_ref(r)))
        }
        Command::Hold { command: None, .. } => {
            anyhow::bail!("path shorthand requires an actor credential")
        }
        Command::Hold {
            command:
                Some(HoldCmd::Acquire {
                    agent,
                    project,
                    paths,
                    ttl,
                    shared,
                    reason,
                    repo_wide,
                }),
            ..
        } => {
            let project = project_key(&store, &agent.agent, project.project)?;
            let paths = resolve_hold_paths(&store, &project, paths);
            let report = store.acquire_holds(AcquireHolds {
                agent: agent.agent,
                project,
                paths,
                ttl_seconds: ttl,
                exclusive: !shared,
                reason,
                repo_wide,
            })?;
            let conflicted = !report.conflicts.is_empty();
            let emitted = emit(json, &report, output::hold_report);
            if conflicted {
                ExitCode::from(EXIT_CONFLICT)
            } else {
                emitted
            }
        }
        Command::Hold {
            command:
                Some(HoldCmd::Check {
                    agent,
                    project,
                    paths,
                    shared,
                }),
            ..
        } => {
            let project = project_key(&store, &agent.agent, project.project)?;
            let paths = resolve_hold_paths(&store, &project, paths);
            let conflicts = store.check_holds(&agent.agent, &project, &paths, !shared)?;
            let conflicted = !conflicts.is_empty();
            let emitted = emit(json, &conflicts, |c| {
                if c.is_empty() {
                    "no conflicts".to_string()
                } else {
                    output::conflicts(c)
                }
            });
            if conflicted {
                ExitCode::from(EXIT_CONFLICT)
            } else {
                emitted
            }
        }
        Command::Hold {
            command: Some(HoldCmd::RequestRelease { agent, hold_id }),
            ..
        } => {
            let message = store.request_hold_release(&agent.agent, &hold_id)?;
            emit(json, &message, output::sent)
        }
        Command::Hold {
            command: Some(HoldCmd::Renew { agent, hold_ids }),
            ..
        } => {
            let holds = store.renew_holds(&agent.agent, &hold_ids)?;
            emit(json, &holds, |h| output::holds(h))
        }
        Command::Hold {
            command:
                Some(HoldCmd::Release {
                    agent,
                    project,
                    targets,
                }),
            ..
        } => {
            let agent = AgentArg {
                agent: agent
                    .agent
                    .context("hold release needs --agent in repair mode")?,
            };
            let (ids, notes) = release_holds(&store, &agent.agent, project, targets)?;
            // On stderr, so `--json` output stays the list of released ids.
            for note in &notes {
                eprintln!("another: {}", terminal_safe(note));
            }
            emit(json, &ids, |ids| format!("released {} hold(s)", ids.len()))
        }
        Command::Holds { project, agent } => {
            let here = std::env::current_dir().ok();
            let holds = store.holds_seen_from(HoldFilter { project, agent }, here.as_deref())?;
            emit(json, &holds, |h| output::listed_holds(h))
        }
        Command::Heartbeat {
            agent,
            start,
            end,
            keep,
        } => {
            let phase = SessionPhase::from_flags(start, end)?;
            let hb = store.session(
                &agent
                    .agent
                    .context("heartbeat needs --agent or --credential")?,
                phase,
                SessionInfo {
                    keep_resources: keep,
                    ..Default::default()
                },
            )?;
            emit(json, &hb, output::heartbeat)
        }
        Command::Resources {
            kind,
            query,
            project,
            all,
            local,
        } => {
            let rs = store.find_resources(ResourceFilter {
                kind: kind.map(|k| k.parse::<ResourceKind>()).transpose()?,
                query,
                project,
                include_released: all,
                local_only: local,
            })?;
            emit(json, &rs, |r| output::resources(r))
        }
        Command::Resource(ResourceCmd::Register {
            kind,
            name,
            agent,
            endpoint,
            port,
            pid,
            project,
            purpose,
            exclusive,
            ttl,
            meta,
        }) => {
            let metadata = crate::templates::parse_key_values(&meta, "--meta")?
                .into_iter()
                .map(|(k, v)| (k, serde_json::Value::String(v)))
                .collect();
            let project = project
                .map(|p| project_key(&store, &agent.agent, Some(p)))
                .transpose()?;
            let out = store.register_resource(RegisterResource {
                agent: agent.agent,
                kind: kind.parse()?,
                name,
                endpoint,
                port,
                pid,
                project,
                purpose,
                mode: if exclusive {
                    LeaseMode::Exclusive
                } else {
                    LeaseMode::Shared
                },
                ttl_seconds: ttl,
                metadata: Some(serde_json::Value::Object(metadata)),
            })?;
            emit(json, &out, output::lease_outcome)
        }
        Command::Resource(ResourceCmd::Heartbeat { agent, targets }) => {
            let targets = targets
                .iter()
                .map(|t| ResourceRef::parse(t))
                .collect::<Result<Vec<_>, _>>()?;
            let rs = store.heartbeat_resources(&agent.agent, &targets)?;
            emit(json, &rs, |r| output::resources(r))
        }
        Command::Borrow { target, agent, ttl } => {
            let out = store.borrow_resource(&agent.agent, &ResourceRef::parse(&target)?, ttl)?;
            emit(json, &out, output::lease_outcome)
        }
        Command::Release {
            target,
            agent,
            stopped,
        } => {
            let out =
                store.release_resource(&agent.agent, &ResourceRef::parse(&target)?, stopped)?;
            emit(json, &out, output::lease_outcome)
        }
        Command::Orphans { no_scan } => {
            let report = crate::reap::orphans(&store, !no_scan)?;
            emit(json, &report, output::orphans)
        }
        Command::Reap {
            target,
            grace,
            confirm,
            force,
        } => {
            let plan = crate::reap::plan(&store, &target, grace)?;
            if confirm {
                let done = crate::reap::execute(&store, plan, force)?;
                emit(json, &done, output::reap_plan)
            } else {
                emit(json, &plan, output::reap_plan)
            }
        }
        Command::Token(TokenCmd::Create {
            agent,
            projects,
            label,
            expires,
        }) => {
            let expires = expires.as_deref().map(parse_secs).transpose()?;
            let t = store.create_token(&agent, &projects, label, expires)?;
            emit(json, &t, |t| {
                format!(
                    "token {} for {} (projects: {})\n\n{}\n\nThis is the only time the token is shown. \
                     Give it to the remote peer as `Authorization: Bearer <token>`.",
                    t.token.token_id,
                    t.token.agent,
                    if t.token.project_globs.is_empty() {
                        "none".to_string()
                    } else {
                        t.token.project_globs.join(", ")
                    },
                    t.secret
                )
            })
        }
        Command::Token(TokenCmd::List) => {
            let ts = store.tokens()?;
            emit(json, &ts, |ts| output::tokens(ts))
        }
        Command::Token(TokenCmd::Revoke { token_id }) => {
            let t = store.revoke_token(&token_id)?;
            emit(json, &t, |t| {
                format!("revoked token {} ({})", t.token_id, t.agent)
            })
        }
        Command::Oauth(OauthCmd::Pending) => {
            let rows = store.oauth_pending()?;
            emit(json, &rows, |rows| {
                if rows.is_empty() {
                    "no clients are waiting. Connect the app, then approve the code it shows."
                        .into()
                } else {
                    rows.iter()
                        .map(|r| {
                            format!(
                                "{}  {}  redirect host {}  expires {}",
                                r.user_code,
                                client_shown(&r.client_name),
                                another_core::shown_redirect_host(&r.redirect_host),
                                r.expires_at
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                }
            })
        }
        Command::Oauth(OauthCmd::Approve {
            user_code,
            agent,
            projects,
            label,
        }) => {
            let grant = store.approve_oauth(another_core::Approval {
                user_code,
                agent,
                project_globs: projects,
                label,
            })?;
            emit(json, &grant, |g| {
                format!(
                    "approved {} (redirect host from the request) as {}\nprojects: {}\ngrant {}",
                    client_shown(&g.client_name),
                    g.agent,
                    if g.project_globs.is_empty() {
                        "none: mailbox, heartbeat and the activity feed only".into()
                    } else {
                        g.project_globs.join(", ")
                    },
                    g.grant_id
                )
            })
        }
        Command::Oauth(OauthCmd::Deny { user_code }) => {
            let row = store.deny_oauth(&user_code)?;
            emit(json, &row, |r| {
                format!("denied {} ({})", r.user_code, client_shown(&r.client_name))
            })
        }
        Command::Oauth(OauthCmd::List) => {
            let grants = store.oauth_grants()?;
            let not_plain = store.oauth_clients_not_plain()?;
            emit(json, &grants, |grants| {
                let mut rows: Vec<String> = if grants.is_empty() {
                    vec!["no OAuth grants".into()]
                } else {
                    grants
                        .iter()
                        .map(|g| {
                            let state = if g.revoked_at.is_some() {
                                "revoked"
                            } else {
                                "active"
                            };
                            format!(
                                "{}  {}  {}  {}  projects {}{}",
                                g.grant_id,
                                state,
                                client_shown(&g.client_name),
                                g.agent,
                                if g.project_globs.is_empty() {
                                    "none".into()
                                } else {
                                    g.project_globs.join(",")
                                },
                                if g.client_redirect_not_plain.is_empty() {
                                    ""
                                } else {
                                    "  [the redirect host of its client is not plain]"
                                }
                            )
                        })
                        .collect()
                };
                // Clients a build before D100 stored. Each row is one shown line.
                rows.extend(not_plain.iter().map(|c| {
                    format!(
                        "client {}  {}  redirect host {}  is not a plain host name or IP address: it can no longer be approved and must register again",
                        client_shown(&c.client_id),
                        client_shown(&c.client_name),
                        c.redirect_hosts.join(",")
                    )
                }));
                rows.join("\n")
            })
        }
        Command::Oauth(OauthCmd::Revoke { grant_id }) => {
            let g = store.revoke_oauth_grant(&grant_id)?;
            emit(json, &g, |g| {
                format!(
                    "revoked grant {} ({}, {})",
                    g.grant_id,
                    client_shown(&g.client_name),
                    g.agent
                )
            })
        }
        Command::Node(NodeCmd::Show) => {
            let n = store.node()?;
            emit(json, &n, |n| {
                format!(
                    "node {} ({})\nkey fingerprint {}",
                    n.display_name, n.node_id, n.fingerprint
                )
            })
        }
        Command::Node(NodeCmd::Name { name: Some(name) }) => {
            let n = store.set_node_name(&name)?;
            emit(json, &n, |n| format!("this node is now {}", n.display_name))
        }
        Command::Node(NodeCmd::Name { name: None }) => {
            let n = store.node_entry()?;
            emit(json, &n, |n| {
                format!(
                    "{}\n(rename with `another node name <name>`; details with `another node show`)",
                    n.display_name
                )
            })
        }
        Command::Pair(PairCmd::Invite {
            url,
            perms,
            expires,
        }) => {
            let perms = perms
                .iter()
                .map(|p| p.parse::<another_core::Perm>())
                .collect::<Result<Vec<_>, _>>()?;
            let code = store.create_invite(&url, &perms, parse_secs(&expires)?)?;
            let node = store.node()?;
            let mut out = serde_json::json!({ "code": code, "hub": node.display_name, "fingerprint": node.fingerprint });
            let warning = crate::fed::invite_warning(&url);
            if let Some(warning) = &warning {
                out["warnings"] = serde_json::json!([warning]);
            }
            let emitted = emit(json, &out, |_| {
                format!(
                    "invite for hub {} (key {}), single use:\n\n{code}\n\nOn the spoke: another pair join <code>",
                    node.display_name, node.fingerprint
                )
            });
            // After the code, so the code stays easy to copy.
            if let (false, Some(warning)) = (json, &warning) {
                eprintln!("{}", terminal_safe(warning));
            }
            emitted
        }
        Command::Pair(PairCmd::Join { code }) => {
            let (peer, lifted) = crate::fed::join_reporting(&store, &code)?;
            let warning = crate::fed::join_warning(&peer);
            if let (true, Some(warning)) = (json, warning) {
                let mut out = serde_json::to_value(&peer)?;
                out["warnings"] = serde_json::json!([warning]);
                return Ok(emit(json, &out, |_| String::new()));
            }
            let emitted = emit(json, &peer, |p| {
                let paired = format!(
                    "paired with hub {} at {} (key {}); run `another sync`",
                    p.display_name,
                    p.url.as_deref().unwrap_or("-"),
                    p.fingerprint
                );
                // The invite may give the hub another name, so the hub this node revoked
                // is named by its key and by the name it was stored under.
                match &lifted {
                    Some(previous_name) => format!(
                        "{paired}\nthis join lifted this node's own revoke of hub \
                         {previous_name} (key {}); it syncs with that hub again",
                        p.fingerprint
                    ),
                    None => paired,
                }
            });
            if let Some(warning) = warning {
                eprintln!("{warning}");
            }
            emitted
        }
        Command::Pair(PairCmd::Revoke { node }) => {
            let p = store.revoke_peer(&node)?;
            emit(json, &p, |p| format!("revoked {}", p.display_name))
        }
        Command::Pair(PairCmd::Readmit { node }) => {
            let p = store.readmit_peer(&node)?;
            emit(json, &p, |p| {
                let perms: Vec<&str> = p.perms.iter().map(|x| x.as_str()).collect();
                format!(
                    "re-admitted {} (key {}); it can sync again with [{}]",
                    p.display_name,
                    p.fingerprint,
                    perms.join(", ")
                )
            })
        }
        Command::Pair(PairCmd::ReleaseName { node }) => {
            let (p, previous_name) = store.release_peer_name(&node)?;
            emit(json, &p, |p| {
                format!(
                    "released the name {previous_name}; node {} (key {}) is now listed by its id\n\
                     the name {previous_name} is now free for any node; give it to the intended node now",
                    p.node_id, p.fingerprint
                )
            })
        }
        Command::Peers => {
            let ps = store.peers()?;
            let unchecked = crate::fed::hub_with_unchecked_address(&store).map(|p| p.node_id);
            emit(json, &ps, |p| {
                output::peers(p, store.node_id(), unchecked.as_deref())
            })
        }
        Command::Sync {
            cmd: Some(SyncCmd::Ack { event_id, owner }),
            ..
        } => sync_ack(&store, &event_id, owner)?,
        Command::Sync {
            cmd: None,
            watch,
            every,
        } => {
            // Said once: after the first sync that succeeds.
            let mut noted = false;
            loop {
                let started = std::time::Instant::now();
                let seq_at_start = store.max_event_seq().unwrap_or(0);
                let wait_secs = if watch {
                    every.min(crate::fed::MAX_PULL_WAIT_SECS)
                } else {
                    0
                };
                let report = if wait_secs > 0 {
                    crate::fed::sync_waiting(&store, wait_secs)
                } else {
                    crate::fed::sync(&store)
                };
                match report {
                    Ok(r) => {
                        let (emitted, stdout_open) = emit_open(json, &r, output::sync_report);
                        if !noted {
                            noted = true;
                            if let Some(hub) = crate::fed::hub_with_unchecked_address(&store) {
                                let note = format!(
                                    "note: hub {} was joined before invites were signed, so \
                                     its address {} was never checked; see another doctor",
                                    hub.display_name,
                                    crate::fed::shown_address(hub.url.as_deref().unwrap_or("-"))
                                );
                                eprintln!("{}", terminal_safe(&note));
                            }
                        }
                        if !watch || !stdout_open {
                            break emitted;
                        }
                    }
                    // The message can quote the hub's error body (fed.rs).
                    Err(e) if watch => {
                        eprintln!("another: sync failed: {}", terminal_safe(&format!("{e:#}")))
                    }
                    Err(e) => return Err(e),
                }
                // If local events were written during the long-poll, sync again right away
                // instead of sleeping; otherwise check every second for new local writes.
                let seq_after = store.max_event_seq().unwrap_or(seq_at_start);
                if seq_after > seq_at_start {
                    continue;
                }
                let target_wait = if started.elapsed() >= Duration::from_secs(1) {
                    Duration::from_secs(1)
                } else {
                    Duration::from_secs(every.max(5))
                };
                let sleep_until = std::time::Instant::now() + target_wait;
                while std::time::Instant::now() < sleep_until {
                    let step = sleep_until
                        .saturating_duration_since(std::time::Instant::now())
                        .min(Duration::from_secs(1));
                    std::thread::sleep(step);
                    if store.max_event_seq().unwrap_or(seq_after) > seq_after {
                        break;
                    }
                }
            }
        }
        Command::Wake {
            cmd: Some(WakeCmd::Set { agent, via, target }),
            ..
        } => {
            let via = known_transport(&store, &via)?;
            if crate::wake::is_old_cmux_notify(via.as_str(), &target) {
                anyhow::bail!(
                    "the cmux target `notify` no longer means a notification; define a \
                     transport for it in transports.json (docs/WAKE.md has `cmux-notify`) \
                     and use --via cmux-notify"
                );
            }
            let t = store.set_wake_target(&agent.agent, &via, &target, false)?;
            emit(json, &t, |t| match t {
                Some(t) => format!("wake {} via {} at {}", t.agent, t.via.as_str(), t.target),
                None => String::new(),
            })
        }
        Command::Wake {
            cmd: Some(WakeCmd::Resume { agent, off }),
            ..
        } => {
            let agent = agent.trim().to_string();
            if agent.is_empty() || agent.chars().any(char::is_control) {
                anyhow::bail!("the agent name is empty or has control characters");
            }
            crate::queue_cli::owner_terminal()?;
            crate::queue_cli::owner_confirm(&format!(
                "{} headless resume of {agent}'s idle sessions (a model turn with the harness's own permissions)",
                if off { "Forbid" } else { "Allow" }
            ))?;
            crate::wake::set_resume_enabled(&store, &agent, !off)?;
            let report = serde_json::json!({ "agent": agent, "resume": !off });
            emit(json, &report, |_| {
                if off {
                    format!("headless resume off for {agent}")
                } else {
                    format!("headless resume on for {agent}")
                }
            })
        }
        Command::Wake {
            cmd: Some(WakeCmd::Clear { agent }),
            ..
        } => {
            let target = store.clear_wake_target(&agent.agent)?;
            let sessions = store.clear_transport_sessions(&agent.agent)?;
            let cleared = target || sessions > 0;
            let report = serde_json::json!({ "cleared": cleared, "sessions": sessions });
            emit(json, &report, |_| {
                if cleared {
                    "cleared".into()
                } else {
                    "no wake target was set".into()
                }
            })
        }
        Command::Transport(TransportCmd::Status { attention }) => {
            let report = crate::transport::status_report(&store, attention)?;
            emit(json, &report, crate::transport::render_status)
        }
        Command::Wake {
            cmd: Some(WakeCmd::List),
            ..
        } => {
            let config = crate::transport::config_for(&store);
            if let Some(refused) = config.refusal() {
                eprintln!("another: {refused}");
            }
            let ts: Vec<output::WakeTargetRow> = store
                .wake_targets()?
                .into_iter()
                .map(|target| output::WakeTargetRow::new(target, &config))
                .collect();
            emit(json, &ts, |ts| output::wake_targets(ts))
        }
        Command::Wake {
            cmd: Some(WakeCmd::Prune { dry_run }),
            ..
        } => {
            let rows = crate::wake::prune(&store, dry_run)?;
            emit(json, &rows, |rows| output::prune_rows(rows, dry_run))
        }
        Command::Wake { cmd: None, run } => {
            if let Some(refused) = crate::transport::config_for(&store).refusal() {
                eprintln!("another: {refused}");
            }
            let opts = crate::wake::WakeOptions {
                via: run
                    .via
                    .as_deref()
                    .map(|via| known_transport(&store, via))
                    .transpose()?,
                target: run.target,
                message: run.message,
                force: run.force,
                dry_run: run.dry_run,
                cancel: None,
                herdr: None,
                wake_weak: None,
                config: None,
            };
            let plans = if run.all {
                crate::wake::wake_all(&store, &opts)?
            } else {
                let agent = run.agent.ok_or_else(|| {
                    anyhow::anyhow!("give --agent (or set ANOTHER_AGENT) or --all")
                })?;
                vec![crate::wake::wake(&store, &agent, &opts)?]
            };
            let code = emit(json, &plans, |p| output::wake_plans(p));
            // `--all` reports a failed wake per agent and carries on; the exit status
            // still says that something failed: a failed wake, or one that could not be
            // attempted.
            let failed: Vec<_> = plans
                .iter()
                .filter(|p| p.failure || p.error.is_some())
                .collect();
            if failed.is_empty() {
                code
            } else {
                for p in failed {
                    eprintln!(
                        "another: wake failed for {}: {}",
                        p.agent,
                        p.error
                            .as_deref()
                            .or(p.detail.as_deref())
                            .unwrap_or_default()
                    );
                }
                ExitCode::FAILURE
            }
        }
        Command::Queue(cmd) => crate::queue_cli::run(&store, cmd, json)?,
        Command::Subscribe(cmd) => {
            crate::alerts_cli::run_subscribe(&store, &another_home()?, cmd, json)?
        }
        Command::Event(cmd) => crate::alerts_cli::run_event(&store, &another_home()?, cmd, json)?,
        Command::Audit { limit } => {
            let entries = store.audit_log(limit)?;
            emit(json, &entries, |e| output::audit(e))
        }
        Command::Activity {
            since,
            limit,
            kinds,
            summary,
        } => {
            let since = since.map(|s| Since::parse(&s, store.now())).transpose()?;
            if summary {
                let sum = store.activity_summary(since)?;
                emit(json, &sum, |s| s.text.clone())
            } else {
                let feed = store.activity(ActivityQuery {
                    since,
                    limit,
                    kinds: kinds
                        .iter()
                        .map(|k| k.parse::<ActivityKind>())
                        .collect::<Result<_, _>>()?,
                })?;
                emit(json, &feed, output::activity)
            }
        }
        Command::Stats { since } => {
            let since = Since::parse(&since, store.now())?;
            let stats = store.trial_stats(Some(since))?;
            emit(json, &stats, output::trial_stats)
        }
        Command::Sweep => {
            #[derive(Serialize)]
            struct Swept {
                #[serde(flatten)]
                sweep: another_core::SweepReport,
                #[serde(flatten)]
                queue: another_core::QueueSweepReport,
            }
            let r = Swept {
                sweep: store.sweep()?,
                queue: store.queue_sweep()?,
            };
            emit(json, &r, |r| {
                let mut line = format!(
                    "expired {} hold(s), {} request(s) went stale",
                    r.sweep.expired_holds, r.sweep.stale_requests
                );
                if !r.queue.released_claims.is_empty() {
                    line.push_str(&format!(
                        ", released {} queue claim(s) after the grace period: {}",
                        r.queue.released_claims.len(),
                        r.queue.released_claims.join(", ")
                    ));
                }
                line
            })
        }
        Command::Events { limit } => {
            let events = store.events(limit)?;
            emit(json, &events, |e| output::events(e))
        }
    };
    Ok(code)
}

/// A `--via` value: `herdr`, or a transport configured on this node. Anything else is
/// refused with what to set, before anything is stored or run.
/// `another sync ack <event-id> --owner`: the owner's gate of the queue (`--owner`, a
/// terminal, a typed yes), with the id looked up before anything is asked. With `--json`
/// the success line is the same text.
fn sync_ack(store: &Store, event_id: &str, owner: bool) -> anyhow::Result<ExitCode> {
    use another_core::SkipAck;
    if !owner {
        return Err(another_core::Error::Forbidden(
            "another sync ack is the owner's alone: run it with --owner at a terminal".into(),
        )
        .into());
    }
    let already = |id: &str, at: &str| {
        let _ = write_stdout_line(&terminal_safe(&format!(
            "event {id} was acknowledged at {at}; nothing was changed"
        )));
        Ok(ExitCode::SUCCESS)
    };
    let shown_id = another_core::display_line(event_id, 40);
    match store.skip_to_acknowledge(event_id)? {
        SkipAck::Already { at } => return already(&shown_id, &at),
        SkipAck::Skip {
            event_id: id,
            kind,
            bytes,
            actor,
            larger_than_one,
        } => {
            crate::queue_cli::owner_terminal()?;
            crate::queue_cli::owner_confirm(&format!(
                "Acknowledge the skip of event {id} ({kind}, {bytes} bytes, written by {actor}) in this node's log.\n\
                 It was not sent because it is larger than one {larger_than_one}. This does not send it and deletes nothing.\n\
                 another sync and another needs stop reporting it, here and on the nodes that received the report."
            ))?;
        }
    }
    match store.acknowledge_skip(event_id)? {
        SkipAck::Already { at } => already(&shown_id, &at),
        SkipAck::Skip {
            event_id: id,
            kind,
            bytes,
            ..
        } => {
            let _ = write_stdout_line(&terminal_safe(&format!(
                "acknowledged: event {id} ({kind}, {bytes} bytes) stays in this node's log \
                 and is still not sent; another sync and another needs no longer report it"
            )));
            Ok(ExitCode::SUCCESS)
        }
    }
}

fn known_transport(store: &Store, via: &str) -> anyhow::Result<another_core::WakeVia> {
    let config = crate::transport::config_for(store);
    if via == "resume" {
        anyhow::bail!("{}", config.why_missing(via));
    }
    if via != "rex" {
        let name: another_core::WakeVia = via.parse()?;
        if config.provides(via) {
            return Ok(name);
        }
    }
    anyhow::bail!("{}", config.why_missing(via))
}

fn format_compact_report(r: &another_core::CompactReport) -> String {
    let verb = if r.dry_run { "would prune" } else { "pruned" };
    let mut lines = vec![format!(
        "{verb} {} row(s): audit_log={}, lease_renewed_events={}, ended_leases={}, completed_operations={}, old_receipts={}, expired_oauth_requests={}, expired_oauth_tokens={}",
        r.pruned.total(),
        r.pruned.audit_log,
        r.pruned.lease_renewed_events,
        r.pruned.ended_leases,
        r.pruned.completed_operations,
        r.pruned.old_receipts,
        r.pruned.expired_oauth_requests,
        r.pruned.expired_oauth_tokens,
    )];
    if r.dry_run {
        lines.push(format!(
            "database size: {} bytes (wal: {} bytes)",
            r.before_bytes, r.wal_before_bytes
        ));
    } else {
        if let Some(backup) = &r.backup_path {
            lines.push(format!("backup: {backup}"));
        }
        lines.push(format!(
            "database size: {} -> {} bytes (wal: {} -> {} bytes{})",
            r.before_bytes,
            r.after_bytes,
            r.wal_before_bytes,
            r.wal_after_bytes,
            if r.wal_truncated {
                ""
            } else {
                ", wal checkpoint busy"
            }
        ));
        if let Some(err) = &r.vacuum_error {
            lines.push(format!(
                "warning: pruned rows committed, but VACUUM did not complete: {err}"
            ));
        }
    }
    lines.join("\n")
}

fn daemon_command(cmd: &DaemonCmd, json: bool, another_home: PathBuf) -> anyhow::Result<ExitCode> {
    use crate::daemon::{self, DaemonEnv};
    let env = |args: &DaemonArgs, bind: &str| {
        DaemonEnv::detect(another_home.clone(), args.label.clone(), bind.to_string())
    };
    match cmd {
        DaemonCmd::Install {
            args,
            bind,
            no_load,
            dry_run,
        } => {
            let report = daemon::install(&env(args, bind)?, !*no_load, *dry_run)?;
            Ok(emit(json, &report, output::daemon_report))
        }
        DaemonCmd::Uninstall { args, dry_run } => {
            let report = daemon::uninstall(&env(args, crate::serve::DEFAULT_BIND)?, *dry_run)?;
            Ok(emit(json, &report, output::daemon_report))
        }
        DaemonCmd::Status { args } => {
            let status = daemon::status(&env(args, crate::serve::DEFAULT_BIND)?)?;
            Ok(emit(json, &status, output::daemon_status))
        }
        DaemonCmd::Restart { args } => {
            daemon::restart(&env(args, crate::serve::DEFAULT_BIND)?)?;
            Ok(emit(
                json,
                &serde_json::json!({ "restarted": args.label }),
                |_| format!("restarted {}", args.label),
            ))
        }
    }
}

fn hook_command(
    cmd: &HookCmd,
    json: bool,
    another_home: impl Fn() -> anyhow::Result<PathBuf>,
    unguarded_repair: bool,
) -> anyhow::Result<ExitCode> {
    match cmd {
        HookCmd::Run { event, client } => {
            if unguarded_repair {
                eprintln!("Another: UNGUARDED REPAIR of legacy observations; no contract actor rights are granted.");
                let home = another_home()?;
                let store = Store::open(&home)?.unguarded_repair();
                let env = HookEnv::detect(home)?;
                let input = HookInput::read_stdin();
                let text = match crate::legacy_repair::event(&store, &env, *client, *event, &input)
                {
                    Err(e) if *event == HookEvent::PreEdit => crate::native_hooks::deny(
                        *client,
                        &format!("Another stopped this edit: {e}"),
                    ),
                    result => result?,
                };
                if !text.is_empty() {
                    let _ = write_stdout_line(&text);
                }
                return Ok(ExitCode::SUCCESS);
            }
            if *event == HookEvent::PreEdit {
                // PreToolUse is never an execution gate: fail open immediately with no output.
                return Ok(ExitCode::SUCCESS);
            }
            // Hook bookkeeping always fails open and stays quiet on error.
            let home = another_home().ok();
            // Tool and stop hooks open without migrating, with a short lock wait, so a
            // missing or busy database never stalls the harness.
            let store = match &home {
                Some(h) if event.is_tool_event() || *event == HookEvent::Idle => {
                    let deadline = std::time::Instant::now() + event.busy_timeout();
                    Store::open_quick(h, event.busy_timeout())
                        .map(|store| store.with_io_deadline(deadline))
                        .map_err(anyhow::Error::from)
                }
                Some(h) => Store::open(h).map_err(anyhow::Error::from),
                None => Err(anyhow::anyhow!("no Another home directory")),
            };
            let env = another_home().and_then(HookEnv::detect);
            let text = hooks::run_hook(store, env, home.as_deref(), *event, *client);
            if !text.is_empty() {
                let _ = write_stdout_line(&text);
            }
            Ok(ExitCode::SUCCESS)
        }
        HookCmd::Install { client, dry_run } | HookCmd::Uninstall { client, dry_run } => {
            let install = matches!(cmd, HookCmd::Install { .. });
            let env = HookEnv::detect(another_home()?)?;
            let report = hooks::install(&env, &clients(client), install, *dry_run)?;
            Ok(emit(json, &report, output::hook_report))
        }
        HookCmd::Status => {
            let env = HookEnv::detect(another_home()?)?;
            let missing_bin = hooks::missing_recorded_bin_note(&env);
            let rows: Vec<output::HookStatus> = Client::ALL
                .iter()
                .map(|c| {
                    let config = c.installed_configs(&env.home).next();
                    let installed = config.is_some();
                    let path = config.map_or_else(|| c.config_path(&env.home), |(path, _)| path);
                    output::HookStatus {
                        client: c.as_str().to_string(),
                        installed,
                        config: path.display().to_string(),
                        trust_note: (*c == Client::Codex).then_some(hooks::CODEX_TRUST_NOTE),
                        note: installed.then(|| missing_bin.clone()).flatten(),
                        drift: hooks::drift(&env, *c),
                    }
                })
                .collect();
            Ok(emit(json, &rows, |r| output::hook_status(r)))
        }
    }
}
