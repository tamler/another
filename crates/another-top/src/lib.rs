use std::collections::VecDeque;
use std::ffi::OsString;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use crossterm::cursor::{Hide, MoveTo, Show};
use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyModifiers};
use crossterm::terminal::{self, Clear, ClearType, EnterAlternateScreen, LeaveAlternateScreen};
use crossterm::{execute, queue};
use serde::de::DeserializeOwned;
use serde::Deserialize;

const PRESENCE_EVENTS: &str = "agent.presence,agent.orphaned,agent.orphan_cleared";
const FEED_LIMIT: &str = "200";
const BOARD_LIMIT: &str = "50";
const RECENT_EVENT_LIMIT: usize = 10;

#[derive(Debug, Parser)]
#[command(author, version, about = "Read-only terminal viewer for Another")]
pub struct Cli {
    /// Plugin credential file path. Falls back to ANOTHER_PLUGIN_CREDENTIAL.
    #[arg(long, env = "ANOTHER_PLUGIN_CREDENTIAL")]
    pub credential: Option<PathBuf>,
    /// Refresh interval in seconds.
    #[arg(long, default_value_t = 2)]
    pub refresh_secs: u64,
    /// Print one snapshot to stdout and exit.
    #[arg(long)]
    pub once: bool,
}

pub fn main() -> Result<()> {
    run(Cli::parse())
}

pub fn run(cli: Cli) -> Result<()> {
    let credential = cli.credential.ok_or_else(missing_credential)?;
    let client = CliClient::new(credential.clone());
    let mut app = App::new(client).with_credential(credential);
    app.refresh(true)?;
    if cli.once {
        let width = terminal::size().map(|(w, _)| usize::from(w)).unwrap_or(120);
        print!("{}", app.render(width.max(80)));
        return Ok(());
    }
    if !io::stdout().is_terminal() {
        bail!("another-top needs a terminal in interactive mode; use --once to print one snapshot")
    }
    let _session = TerminalSession::enter()?;
    let refresh = Duration::from_secs(cli.refresh_secs.max(1));
    loop {
        let (width, _) = terminal::size().unwrap_or((120, 40));
        let mut stdout = io::stdout();
        queue!(stdout, MoveTo(0, 0), Clear(ClearType::All))?;
        write!(stdout, "{}", app.render(usize::from(width).max(80)))?;
        stdout.flush()?;
        if event::poll(refresh)? {
            if let Event::Key(key) = event::read()? {
                if matches!(handle_key(key), KeyOutcome::Quit) {
                    break;
                }
            }
        }
        app.refresh(false)?;
    }
    Ok(())
}

fn missing_credential() -> anyhow::Error {
    anyhow::anyhow!(
        "another-top needs a plugin credential. Approve a read-only plugin identity with `another plugin approve ...`, then pass --credential PATH or set ANOTHER_PLUGIN_CREDENTIAL."
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyOutcome {
    Continue,
    Quit,
}

pub fn handle_key(key: KeyEvent) -> KeyOutcome {
    match key.code {
        KeyCode::Char('q') | KeyCode::Esc => KeyOutcome::Quit,
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => KeyOutcome::Quit,
        _ => KeyOutcome::Continue,
    }
}

struct TerminalSession;

impl TerminalSession {
    fn enter() -> Result<Self> {
        terminal::enable_raw_mode()?;
        execute!(io::stdout(), EnterAlternateScreen, Hide)?;
        Ok(Self)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = execute!(io::stdout(), Show, LeaveAlternateScreen);
        let _ = terminal::disable_raw_mode();
    }
}

pub trait AnotherClient {
    fn plugin_feed_read(
        &mut self,
        credential: &Path,
        cursor: Option<&str>,
        replay: Option<&str>,
    ) -> Result<PluginFeedReadResult>;
    fn board(&mut self) -> Result<Board>;
    fn resources(&mut self) -> Result<Vec<Resource>>;
    fn orphans(&mut self) -> Result<OrphanReport>;
}

#[derive(Debug)]
pub struct CliClient {
    credential: PathBuf,
    bin: OsString,
}

impl CliClient {
    pub fn new(credential: PathBuf) -> Self {
        Self {
            credential,
            bin: std::env::var_os("ANOTHER_TOP_ANOTHER_BIN").unwrap_or_else(|| "another".into()),
        }
    }

    fn run_json<T: DeserializeOwned>(&self, args: &[OsString]) -> Result<T> {
        let output = Command::new(&self.bin)
            .args(args)
            .stdin(Stdio::null())
            .output()
            .with_context(|| format!("failed to run {}", self.bin.to_string_lossy()))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
            let detail = if !stderr.is_empty() { stderr } else { stdout };
            bail!("{} failed: {}", display_args(args), detail)
        }
        serde_json::from_slice(&output.stdout)
            .with_context(|| format!("{} returned invalid JSON", display_args(args)))
    }

    pub fn plugin_feed_args(
        credential: &Path,
        cursor: Option<&str>,
        replay: Option<&str>,
    ) -> Vec<OsString> {
        let mut args = vec![
            "--json".into(),
            "plugin".into(),
            "feed".into(),
            "read".into(),
            "--credential".into(),
            credential.as_os_str().to_owned(),
            "--event".into(),
            PRESENCE_EVENTS.into(),
            "--limit".into(),
            FEED_LIMIT.into(),
        ];
        if let Some(cursor) = cursor {
            args.push("--cursor".into());
            args.push(cursor.into());
        }
        if let Some(replay) = replay {
            args.push("--replay".into());
            args.push(replay.into());
        }
        args
    }

    pub fn board_args() -> Vec<OsString> {
        vec![
            "--json".into(),
            "board".into(),
            "--limit".into(),
            BOARD_LIMIT.into(),
        ]
    }

    pub fn resources_args() -> Vec<OsString> {
        vec!["--json".into(), "resources".into()]
    }

    pub fn orphans_args() -> Vec<OsString> {
        vec!["--json".into(), "orphans".into(), "--no-scan".into()]
    }
}

impl AnotherClient for CliClient {
    fn plugin_feed_read(
        &mut self,
        _credential: &Path,
        cursor: Option<&str>,
        replay: Option<&str>,
    ) -> Result<PluginFeedReadResult> {
        self.run_json(&Self::plugin_feed_args(&self.credential, cursor, replay))
    }

    fn board(&mut self) -> Result<Board> {
        self.run_json(&Self::board_args())
    }

    fn resources(&mut self) -> Result<Vec<Resource>> {
        self.run_json(&Self::resources_args())
    }

    fn orphans(&mut self) -> Result<OrphanReport> {
        self.run_json(&Self::orphans_args())
    }
}

fn display_args(args: &[OsString]) -> String {
    let mut text = String::from("another");
    for arg in args {
        text.push(' ');
        text.push_str(&arg.to_string_lossy());
    }
    text
}

pub struct App<C> {
    client: C,
    credential: PathBuf,
    cursor: Option<String>,
    board: Board,
    resources: Vec<Resource>,
    orphans: OrphanReport,
    recent_events: VecDeque<PresenceRow>,
}

impl<C: AnotherClient> App<C> {
    pub fn new(client: C) -> Self {
        Self {
            client,
            credential: PathBuf::new(),
            cursor: None,
            board: Board::default(),
            resources: Vec::new(),
            orphans: OrphanReport::default(),
            recent_events: VecDeque::new(),
        }
    }

    pub fn with_credential(mut self, credential: PathBuf) -> Self {
        self.credential = credential;
        self
    }

    pub fn refresh(&mut self, first: bool) -> Result<()> {
        let feed = self.client.plugin_feed_read(
            &self.credential,
            self.cursor.as_deref(),
            first.then_some("latest"),
        )?;
        self.cursor = Some(feed.next_cursor);
        for event in feed.events {
            self.recent_events.push_front(PresenceRow::from(event));
        }
        while self.recent_events.len() > RECENT_EVENT_LIMIT {
            self.recent_events.pop_back();
        }
        self.board = self.client.board()?;
        self.resources = self.client.resources()?;
        self.orphans = self.client.orphans()?;
        Ok(())
    }

    pub fn render(&self, width: usize) -> String {
        let mut out = String::new();
        let counts = counts(&self.board, &self.resources, &self.orphans);
        push_line(
            &mut out,
            width,
            format!(
                "another-top  read-only companion  node {}  refreshed {}  q quit",
                fallback(&self.board.node, "unknown"),
                fallback(&self.board.now, "unknown")
            ),
        );
        push_line(
            &mut out,
            width,
            format!(
                "agents {}  live {}  away {}  hung {}  holds {}  requests {}  leases {}  flagged orphans {}",
                self.board.agents.len(),
                counts.live,
                counts.away,
                counts.hung,
                counts.holds,
                self.board.requests.len(),
                counts.leases,
                self.orphans.agent_orphan_flags.len()
            ),
        );
        push_line(&mut out, width, String::new());
        render_agents(&mut out, width, &self.board.agents);
        push_line(&mut out, width, String::new());
        render_holds(&mut out, width, &self.board.projects);
        push_line(&mut out, width, String::new());
        render_requests(&mut out, width, &self.board.requests);
        push_line(&mut out, width, String::new());
        render_leases(&mut out, width, &self.resources);
        push_line(&mut out, width, String::new());
        render_orphans(&mut out, width, &self.orphans);
        push_line(&mut out, width, String::new());
        render_recent_events(&mut out, width, &self.recent_events);
        out
    }
}

#[derive(Default)]
struct Counts {
    live: usize,
    away: usize,
    hung: usize,
    holds: usize,
    leases: usize,
}

fn counts(board: &Board, resources: &[Resource], orphans: &OrphanReport) -> Counts {
    let mut counts = Counts::default();
    for agent in &board.agents {
        match agent.presence.as_str() {
            "live" => counts.live += 1,
            "hung" => counts.hung += 1,
            _ => counts.away += 1,
        }
    }
    counts.holds = board
        .projects
        .iter()
        .map(|project| project.holds.len())
        .sum();
    counts.leases = resources.iter().map(|resource| resource.leases.len()).sum();
    counts.hung += orphans
        .agent_orphan_flags
        .iter()
        .filter(|flag| flag.state == "unknown")
        .count();
    counts
}

fn render_agents(out: &mut String, width: usize, agents: &[BoardAgent]) {
    push_line(out, width, "Agents".into());
    push_line(
        out,
        width,
        "  presence  agent                   machine         pid      holds req unread work".into(),
    );
    if agents.is_empty() {
        push_line(out, width, "  none".into());
        return;
    }
    let mut agents = agents.to_vec();
    agents.sort_by_key(|agent| (presence_rank(&agent.presence), agent.address.clone()));
    for agent in agents {
        push_line(
            out,
            width,
            format!(
                "  {:8}  {:22}  {:14}  {:8}  {:5} {:3} {:6} {}",
                agent.presence,
                elide(&agent.address, 22),
                elide(agent.presence_host.as_deref().unwrap_or("unknown"), 14),
                agent
                    .presence_pid
                    .map(|pid| pid.to_string())
                    .unwrap_or_else(|| "unknown".into()),
                agent.holds,
                agent.requests,
                agent.unread,
                agent
                    .work
                    .as_deref()
                    .map(|s| elide(s, 24))
                    .unwrap_or_default()
            ),
        );
    }
}

fn render_holds(out: &mut String, width: usize, projects: &[BoardProject]) {
    push_line(out, width, "Holds".into());
    push_line(
        out,
        width,
        "  project           agent                   pattern                           expires"
            .into(),
    );
    let mut rows = Vec::new();
    for project in projects {
        for hold in &project.holds {
            rows.push((
                project.project.clone(),
                hold.agent.clone(),
                hold.pattern.clone(),
                hold.expires_at.clone(),
            ));
        }
    }
    if rows.is_empty() {
        push_line(out, width, "  none".into());
        return;
    }
    for (project, agent, pattern, expires_at) in rows {
        push_line(
            out,
            width,
            format!(
                "  {:16}  {:22}  {:32}  {}",
                elide(&project, 16),
                elide(&agent, 22),
                elide(&pattern, 32),
                expires_at
            ),
        );
    }
}

fn render_requests(out: &mut String, width: usize, requests: &[BoardRequest]) {
    push_line(out, width, "Pending requests".into());
    push_line(
        out,
        width,
        "  status    owner                   request      title".into(),
    );
    if requests.is_empty() {
        push_line(out, width, "  none".into());
        return;
    }
    for request in requests {
        push_line(
            out,
            width,
            format!(
                "  {:8}  {:22}  {:11}  {}",
                request.status,
                elide(request.owner.as_deref().unwrap_or("unclaimed"), 22),
                elide(&request.request_id, 11),
                elide(&request.title, 48)
            ),
        );
    }
}

fn render_leases(out: &mut String, width: usize, resources: &[Resource]) {
    push_line(out, width, "Leases".into());
    push_line(
        out,
        width,
        "  kind          resource                 status    owner                   leases".into(),
    );
    if resources.is_empty() {
        push_line(out, width, "  none".into());
        return;
    }
    for resource in resources {
        push_line(
            out,
            width,
            format!(
                "  {:12}  {:23}  {:8}  {:22}  {}",
                elide(&resource.kind, 12),
                elide(&resource.name, 23),
                resource.status,
                elide(resource.owner.as_deref().unwrap_or("unknown"), 22),
                resource.leases.len()
            ),
        );
    }
}

fn render_orphans(out: &mut String, width: usize, report: &OrphanReport) {
    push_line(out, width, "Flagged orphans".into());
    if report.agent_orphan_flags.is_empty() && report.orphans.is_empty() {
        push_line(out, width, "  none".into());
        return;
    }
    for flag in &report.agent_orphan_flags {
        let held = if flag.held_items.is_empty() {
            "none".into()
        } else {
            elide(&flag.held_items[0].summary, 34)
        };
        push_line(
            out,
            width,
            format!(
                "  agent {:22}  state {:9}  machine {:12}  pid {:8}  {}  held {}",
                elide(&flag.agent, 22),
                flag.state,
                elide(flag.host.as_deref().unwrap_or("unknown"), 12),
                flag.pid
                    .map(|pid| pid.to_string())
                    .unwrap_or_else(|| "unknown".into()),
                flag.reason,
                held
            ),
        );
    }
    for orphan in &report.orphans {
        push_line(
            out,
            width,
            format!(
                "  resource {:16}  source {:19}  pid {:8}  port {:6}  {}",
                elide(&orphan.target, 16),
                orphan.source,
                orphan
                    .pid
                    .map(|pid| pid.to_string())
                    .unwrap_or_else(|| "unknown".into()),
                orphan
                    .port
                    .map(|port| port.to_string())
                    .unwrap_or_else(|| "unknown".into()),
                elide(orphan.command.as_deref().unwrap_or("unknown"), 28)
            ),
        );
    }
}

fn render_recent_events(out: &mut String, width: usize, events: &VecDeque<PresenceRow>) {
    push_line(out, width, "Recent presence feed events".into());
    if events.is_empty() {
        push_line(
            out,
            width,
            "  no presence changes observed since launch".into(),
        );
        return;
    }
    for event in events {
        push_line(
            out,
            width,
            format!(
                "  {}  {:20}  {:16}  pid {:8}  {}",
                event.ts,
                elide(&event.agent, 20),
                elide(&event.event, 16),
                event.pid.clone().unwrap_or_else(|| "unknown".into()),
                elide(&event.summary, 36)
            ),
        );
    }
}

fn presence_rank(presence: &str) -> u8 {
    match presence {
        "live" => 0,
        "hung" => 1,
        "away" => 2,
        _ => 3,
    }
}

fn push_line(out: &mut String, width: usize, line: String) {
    if line.is_empty() {
        out.push('\n');
        return;
    }
    out.push_str(&elide(&line, width));
    out.push('\n');
}

fn fallback<'a>(value: &'a str, default: &'a str) -> &'a str {
    if value.is_empty() {
        default
    } else {
        value
    }
}

fn elide(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    let chars: Vec<char> = text.chars().collect();
    if chars.len() <= width {
        return text.to_string();
    }
    if width <= 3 {
        return ".".repeat(width);
    }
    chars[..width - 3].iter().collect::<String>() + "..."
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PluginFeedReadResult {
    pub next_cursor: String,
    #[serde(default)]
    pub events: Vec<PluginFeedEvent>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct PluginFeedEvent {
    pub ts: String,
    pub event: String,
    pub agent: Option<String>,
    pub summary: Option<String>,
    pub pid: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Board {
    #[serde(default)]
    pub node: String,
    #[serde(default)]
    pub now: String,
    #[serde(default)]
    pub projects: Vec<BoardProject>,
    #[serde(default)]
    pub agents: Vec<BoardAgent>,
    #[serde(default)]
    pub requests: Vec<BoardRequest>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BoardProject {
    pub project: String,
    #[serde(default)]
    pub holds: Vec<BoardHold>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BoardHold {
    pub agent: String,
    pub pattern: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BoardAgent {
    pub address: String,
    pub presence: String,
    pub unread: u32,
    pub requests: u32,
    pub holds: u32,
    pub work: Option<String>,
    pub presence_host: Option<String>,
    pub presence_pid: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct BoardRequest {
    pub request_id: String,
    pub title: String,
    pub status: String,
    pub owner: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct Resource {
    pub kind: String,
    pub name: String,
    pub status: String,
    pub owner: Option<String>,
    #[serde(default)]
    pub leases: Vec<ResourceLease>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ResourceLease {
    pub lease_id: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct OrphanReport {
    #[serde(default)]
    pub orphans: Vec<ResourceOrphan>,
    #[serde(default)]
    pub agent_orphan_flags: Vec<AgentOrphanFlag>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ResourceOrphan {
    pub source: String,
    pub target: String,
    pub pid: Option<u32>,
    pub port: Option<u16>,
    pub command: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AgentOrphanFlag {
    pub agent: String,
    pub state: String,
    pub reason: String,
    pub host: Option<String>,
    pub pid: Option<u32>,
    #[serde(default)]
    pub held_items: Vec<AgentHeldItem>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct AgentHeldItem {
    pub summary: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PresenceRow {
    pub ts: String,
    pub event: String,
    pub agent: String,
    pub pid: Option<String>,
    pub summary: String,
}

impl From<PluginFeedEvent> for PresenceRow {
    fn from(value: PluginFeedEvent) -> Self {
        Self {
            ts: value.ts,
            event: value.event,
            agent: value.agent.unwrap_or_else(|| "unknown".into()),
            pid: value.pid.map(|pid| pid.to_string()),
            summary: value.summary.unwrap_or_else(|| "no summary".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use std::cell::RefCell;
    use std::rc::Rc;

    #[test]
    fn render_from_fixture_data_shows_unknowns_and_sections() {
        let mut app =
            App::new(FixtureClient::default()).with_credential(PathBuf::from("/tmp/plugin.json"));
        app.refresh(true).unwrap();
        let rendered = app.render(120);
        assert!(rendered.contains("Agents"), "{rendered}");
        assert!(rendered.contains("Holds"), "{rendered}");
        assert!(rendered.contains("Pending requests"), "{rendered}");
        assert!(rendered.contains("Leases"), "{rendered}");
        assert!(rendered.contains("Flagged orphans"), "{rendered}");
        assert!(
            rendered.contains("Recent presence feed events"),
            "{rendered}"
        );
        assert!(rendered.contains("unknown"), "{rendered}");
        assert!(rendered.contains("shell@shop"), "{rendered}");
        assert!(rendered.contains("agent appears orphaned"), "{rendered}");
    }

    #[test]
    fn refresh_uses_only_read_paths() {
        let calls = Rc::new(RefCell::new(Vec::new()));
        let client = RecordingClient::new(calls.clone());
        let mut app = App::new(client).with_credential(PathBuf::from("/tmp/plugin.json"));
        app.refresh(true).unwrap();
        assert_eq!(
            calls.borrow().as_slice(),
            ["plugin_feed_read", "board", "resources", "orphans"]
        );
    }

    #[test]
    fn key_handling_quits_only_on_quit_keys() {
        let noop = [
            KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Up, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Down, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE),
            KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE),
        ];
        for key in noop {
            assert_eq!(handle_key(key), KeyOutcome::Continue);
        }
        assert_eq!(
            handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE)),
            KeyOutcome::Quit
        );
        assert_eq!(
            handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            KeyOutcome::Quit
        );
        assert_eq!(
            handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            KeyOutcome::Quit
        );
    }

    #[test]
    fn command_builders_stay_read_only() {
        let credential = Path::new("/tmp/plugin.json");
        let commands = [
            CliClient::plugin_feed_args(credential, None, Some("latest")),
            CliClient::board_args(),
            CliClient::resources_args(),
            CliClient::orphans_args(),
        ];
        let rendered: Vec<String> = commands
            .into_iter()
            .map(|args| display_args(&args))
            .collect();
        assert!(rendered[0].contains("plugin feed read"), "{:?}", rendered);
        assert!(rendered[1].contains(" board "), "{:?}", rendered);
        assert!(rendered[2].contains(" resources"), "{:?}", rendered);
        assert!(rendered[3].contains(" orphans --no-scan"), "{:?}", rendered);
        for command in rendered {
            assert!(!command.contains(" queue "), "{command}");
            assert!(!command.contains(" hold acquire"), "{command}");
            assert!(!command.contains(" reap"), "{command}");
            assert!(!command.contains(" wake"), "{command}");
            assert!(!command.contains(" release"), "{command}");
        }
    }

    #[derive(Default)]
    struct FixtureClient {
        first_feed: bool,
    }

    impl AnotherClient for FixtureClient {
        fn plugin_feed_read(
            &mut self,
            _credential: &Path,
            _cursor: Option<&str>,
            _replay: Option<&str>,
        ) -> Result<PluginFeedReadResult> {
            if !self.first_feed {
                self.first_feed = true;
                Ok(serde_json::from_str(include_str!(concat!(
                    env!("CARGO_MANIFEST_DIR"),
                    "/tests/fixtures/plugin-feed.json"
                )))?)
            } else {
                Ok(PluginFeedReadResult {
                    next_cursor: "cursor-2".into(),
                    events: Vec::new(),
                })
            }
        }

        fn board(&mut self) -> Result<Board> {
            Ok(serde_json::from_str(include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/board.json"
            )))?)
        }

        fn resources(&mut self) -> Result<Vec<Resource>> {
            Ok(serde_json::from_str(include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/resources.json"
            )))?)
        }

        fn orphans(&mut self) -> Result<OrphanReport> {
            Ok(serde_json::from_str(include_str!(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/tests/fixtures/orphans.json"
            )))?)
        }
    }

    struct RecordingClient {
        calls: Rc<RefCell<Vec<&'static str>>>,
    }

    impl RecordingClient {
        fn new(calls: Rc<RefCell<Vec<&'static str>>>) -> Self {
            Self { calls }
        }

        fn record(&self, name: &'static str) {
            self.calls.borrow_mut().push(name);
        }
    }

    impl AnotherClient for RecordingClient {
        fn plugin_feed_read(
            &mut self,
            _credential: &Path,
            _cursor: Option<&str>,
            _replay: Option<&str>,
        ) -> Result<PluginFeedReadResult> {
            self.record("plugin_feed_read");
            Ok(PluginFeedReadResult::default())
        }

        fn board(&mut self) -> Result<Board> {
            self.record("board");
            Ok(Board::default())
        }

        fn resources(&mut self) -> Result<Vec<Resource>> {
            self.record("resources");
            Ok(Vec::new())
        }

        fn orphans(&mut self) -> Result<OrphanReport> {
            self.record("orphans");
            Ok(OrphanReport::default())
        }
    }
}
