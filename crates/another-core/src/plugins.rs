//! Local plugin identities: owner-approved feed readers and bounded informational posters.
//! Another never runs plugin code. Plugins authenticate with a private credential file,
//! read a public event envelope, and may post informational events back into the feed.

use std::collections::BTreeSet;
use std::io::Read;
use std::path::{Path, PathBuf};

use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::alerts::{self, AlertScope, EMIT_TYPES};
use crate::crypto::{random_hex, secrets_eq, sha256_hex};
use crate::error::{Error, Result};
use crate::store::Store;
use crate::time::{fmt_ts, parse_ts};

pub const PLUGINS_DIR: &str = "plugins";
pub const PLUGINS_FILE: &str = "plugins.json";
const POST_KIND: &str = "plugin.posted";
const CURSOR_PREFIX: &str = "v1:";
const DEDUPE_RETAIN_MS: i64 = 7 * 24 * 60 * 60 * 1000;
pub const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024;
pub const DEFAULT_MAX_POSTS_PER_MINUTE: u32 = 60;
pub const MAX_SUMMARY_CHARS: usize = 300;
pub const MAX_TITLE_CHARS: usize = 200;
pub const MAX_REFS: usize = 20;
pub const MAX_REF_BYTES: usize = 200;
pub const MAX_FEED_LIMIT: u32 = 200;
pub const DEFAULT_FEED_LIMIT: u32 = 100;

const PLUGIN_POST_TYPES: &[&str] = &["plugin.note", "plugin.summary", "plugin.report"];
pub const POSTABLE_EVENTS: &[&str] = &[
    "lane.done",
    "lane.blocked",
    "lane.needs_input",
    "review.verdict",
    "pr.ci_changed",
    "pr.mergeable",
    "plugin.note",
    "plugin.summary",
    "plugin.report",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PluginReadGrant {
    #[serde(default)]
    pub projects: Vec<String>,
    #[serde(default)]
    pub projectless: bool,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub agents: Vec<String>,
    #[serde(default)]
    pub nodes: Vec<String>,
    #[serde(default)]
    pub statuses: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginPostGrant {
    #[serde(default)]
    pub projects: Vec<String>,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default = "default_max_body_bytes")]
    pub max_body_bytes: usize,
    #[serde(default = "default_max_posts_per_minute")]
    pub max_posts_per_minute: u32,
}

fn default_max_body_bytes() -> usize {
    DEFAULT_MAX_BODY_BYTES
}

fn default_max_posts_per_minute() -> u32 {
    DEFAULT_MAX_POSTS_PER_MINUTE
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginRecord {
    pub name: String,
    pub created_at: String,
    pub created_by: String,
    #[serde(default)]
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<PluginReadGrant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post: Option<PluginPostGrant>,
    pub secret_hash: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PluginView {
    pub name: String,
    pub created_at: String,
    pub created_by: String,
    pub paused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read: Option<PluginReadGrant>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub post: Option<PluginPostGrant>,
}

impl From<&PluginRecord> for PluginView {
    fn from(value: &PluginRecord) -> Self {
        Self {
            name: value.name.clone(),
            created_at: value.created_at.clone(),
            created_by: value.created_by.clone(),
            paused: value.paused,
            read: value.read.clone(),
            post: value.post.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginsFile {
    #[serde(default)]
    plugins: Vec<PluginRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginCredential {
    name: String,
    secret: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApprovedPlugin {
    pub plugin: PluginView,
    pub credential_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PluginRef {
    pub kind: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PluginPostRequest {
    pub event: String,
    pub project: Option<String>,
    pub scope: Option<String>,
    pub lane: Option<String>,
    pub pr: Option<String>,
    pub head_sha: Option<String>,
    pub status: Option<String>,
    pub title: Option<String>,
    pub summary: Option<String>,
    pub body: Option<String>,
    #[serde(default)]
    pub refs: Vec<PluginRef>,
    pub dedupe_key: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginPostResult {
    pub event_id: String,
    pub event: String,
    pub created: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PluginFeedReadRequest {
    pub cursor: Option<String>,
    pub replay: Option<String>,
    #[serde(default)]
    pub events: Vec<String>,
    #[serde(default)]
    pub statuses: Vec<String>,
    #[serde(default)]
    pub projects: Vec<String>,
    pub projectless: Option<bool>,
    #[serde(default)]
    pub agents: Vec<String>,
    #[serde(default)]
    pub nodes: Vec<String>,
    pub limit: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginFeedReadResult {
    pub plugin: String,
    pub next_cursor: String,
    pub events: Vec<PluginFeedEvent>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PluginHeldLease {
    pub lease_id: String,
    pub kind: String,
    pub name: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PluginHeldHold {
    pub hold_id: String,
    pub project: String,
    pub pattern: String,
    pub expires_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct PluginFeedEvent {
    pub cursor: String,
    pub event_id: String,
    pub ts: String,
    pub event: String,
    pub source: String,
    pub emitted_by: Option<String>,
    pub plugin: Option<String>,
    pub project: Option<String>,
    pub agent: Option<String>,
    pub item: Option<String>,
    pub scope: Option<String>,
    pub lane: Option<String>,
    pub pane: Option<String>,
    pub pr: Option<String>,
    pub head_sha: Option<String>,
    pub status: Option<String>,
    pub receipt_path: Option<String>,
    pub subject: Option<String>,
    pub summary: Option<String>,
    pub path: Option<String>,
    pub node_id: String,
    pub pid: Option<u32>,
    pub process_started_at: Option<String>,
    pub liveness: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub leases: Vec<PluginHeldLease>,
    #[serde(default)]
    pub leases_more: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub holds: Vec<PluginHeldHold>,
    #[serde(default)]
    pub holds_more: usize,
    pub title: Option<String>,
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub refs: Vec<PluginRef>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PluginsReport {
    pub configured: usize,
    pub file_problem: Option<String>,
}

#[derive(Debug, Clone)]
struct AuthenticatedPlugin {
    name: String,
    read: Option<PluginReadGrant>,
    post: Option<PluginPostGrant>,
}

#[derive(Debug, Clone)]
struct StoredPluginPost {
    event: String,
    project: Option<String>,
    scope: Option<String>,
    lane: Option<String>,
    pr: Option<String>,
    head_sha: Option<String>,
    status: Option<String>,
    receipt_path: Option<String>,
    title: Option<String>,
    summary: String,
    body: Option<String>,
    refs: Vec<PluginRef>,
    dedupe_key: Option<String>,
    content_hash: String,
}

fn invalid(text: impl Into<String>) -> Error {
    Error::Invalid(text.into())
}

fn valid_name(name: &str) -> Result<()> {
    let bytes = name.as_bytes();
    let ok = !bytes.is_empty()
        && bytes.len() <= 63
        && (bytes[0].is_ascii_lowercase() || bytes[0].is_ascii_digit())
        && bytes
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'-');
    if ok {
        Ok(())
    } else {
        Err(invalid(format!(
            "invalid plugin name {name:?}: use 1 to 63 lowercase letters, digits or '-'"
        )))
    }
}

fn valid_one_line(what: &str, value: &str, max: usize) -> Result<()> {
    if value.is_empty() || value.len() > max || value.chars().any(crate::mail::is_unsafe_text_char)
    {
        return Err(invalid(format!(
            "invalid {what}: 1 to {max} bytes on one line, without control characters"
        )));
    }
    Ok(())
}

fn validate_project_slug(value: &str) -> Result<()> {
    valid_one_line("project", value, 200)
}

fn validate_status(value: &str) -> Result<()> {
    if value.is_empty()
        || value.len() > 32
        || !value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
    {
        return Err(invalid(
            "status must be 1 to 32 lowercase letters, digits, '_' or '-'",
        ));
    }
    Ok(())
}

fn validate_sha(value: &str) -> Result<String> {
    if !(7..=64).contains(&value.len()) || !value.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid("head_sha must be 7 to 64 hex digits"));
    }
    Ok(value.to_ascii_lowercase())
}

fn normalize_body(text: &str, max_bytes: usize) -> Result<String> {
    let mut out = text.replace("\r\n", "\n").replace('\r', "\n");
    if out.chars().any(forbidden_body_char) {
        return Err(invalid(
            "body may not contain control characters or bidi override characters",
        ));
    }
    if out.len() > max_bytes {
        return Err(invalid(format!(
            "body is {} bytes; the limit is {max_bytes}",
            out.len()
        )));
    }
    if out.is_empty() {
        out.shrink_to_fit();
    }
    Ok(out)
}

fn forbidden_body_char(ch: char) -> bool {
    (ch.is_control() && ch != '\n' && ch != '\t')
        || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn validate_ref(reference: &mut PluginRef) -> Result<()> {
    valid_one_line("ref kind", &reference.kind, 32)?;
    if !reference
        .kind
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b"_-".contains(&b))
    {
        return Err(invalid(
            "ref kind must use lowercase ASCII letters, digits, '_' or '-'",
        ));
    }
    valid_one_line("ref value", &reference.value, MAX_REF_BYTES)?;
    match reference.kind.as_str() {
        "pr" => reference.value = normalize_pr(&reference.value)?,
        "queue" => {
            if !reference.value.starts_with('Q')
                || reference.value.len() < 2
                || !reference.value[1..].bytes().all(|b| b.is_ascii_digit())
            {
                return Err(invalid("queue refs use QN, for example Q57"));
            }
        }
        "path" => {
            let path = Path::new(&reference.value);
            if path.is_absolute() || reference.value.split('/').any(|part| part == "..") {
                return Err(invalid(
                    "path refs must be relative paths inside the project",
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

fn validate_scope(scope: &str) -> Result<()> {
    valid_one_line("scope", scope, 200)?;
    crate::queue::check_scope(scope)
}

fn readable_event(name: &str) -> bool {
    alerts::ALERT_TYPES.iter().any(|(event, _)| *event == name)
        || POSTABLE_EVENTS.contains(&name)
        || name == alerts::DELIVERY_FAILED_KIND
}

fn validate_read_grant(grant: &PluginReadGrant) -> Result<()> {
    let mut seen = BTreeSet::new();
    for event in &grant.events {
        if !readable_event(event) {
            return Err(invalid(format!(
                "plugins/plugins.json: unknown readable event type {event:?}"
            )));
        }
        if !seen.insert(event.to_ascii_lowercase()) {
            return Err(invalid(format!(
                "plugins/plugins.json: readable event {event:?} is listed twice"
            )));
        }
    }
    let mut seen = BTreeSet::new();
    for project in &grant.projects {
        validate_project_slug(project)?;
        if !seen.insert(project.to_ascii_lowercase()) {
            return Err(invalid(format!(
                "plugins/plugins.json: readable project {project:?} is listed twice"
            )));
        }
    }
    for agent in &grant.agents {
        valid_one_line("read agent", agent, 200)?;
    }
    for node in &grant.nodes {
        valid_one_line("read node", node, 200)?;
    }
    let mut seen = BTreeSet::new();
    for status in &grant.statuses {
        validate_status(status)?;
        if !seen.insert(status.clone()) {
            return Err(invalid(format!(
                "plugins/plugins.json: readable status {status:?} is listed twice"
            )));
        }
    }
    Ok(())
}

fn validate_post_grant(grant: &PluginPostGrant) -> Result<()> {
    let mut seen = BTreeSet::new();
    for event in &grant.events {
        if !POSTABLE_EVENTS.contains(&event.as_str()) {
            return Err(invalid(format!(
                "plugins/plugins.json: {event:?} is not postable by plugins"
            )));
        }
        if !seen.insert(event.to_ascii_lowercase()) {
            return Err(invalid(format!(
                "plugins/plugins.json: postable event {event:?} is listed twice"
            )));
        }
    }
    let mut seen = BTreeSet::new();
    for project in &grant.projects {
        validate_project_slug(project)?;
        if !seen.insert(project.to_ascii_lowercase()) {
            return Err(invalid(format!(
                "plugins/plugins.json: postable project {project:?} is listed twice"
            )));
        }
    }
    if grant.max_body_bytes == 0 || grant.max_body_bytes > DEFAULT_MAX_BODY_BYTES {
        return Err(invalid(format!(
            "plugins/plugins.json: max_body_bytes must be 1 to {DEFAULT_MAX_BODY_BYTES}"
        )));
    }
    if grant.max_posts_per_minute == 0 || grant.max_posts_per_minute > 600 {
        return Err(invalid(
            "plugins/plugins.json: max_posts_per_minute must be 1 to 600",
        ));
    }
    Ok(())
}

fn validate_record(record: &PluginRecord) -> Result<()> {
    valid_name(&record.name)?;
    valid_one_line("created_by", &record.created_by, 50)?;
    if parse_ts(&record.created_at).is_none() {
        return Err(invalid(format!(
            "plugins/plugins.json: plugin {} has an invalid created_at",
            record.name
        )));
    }
    if record.secret_hash.is_empty()
        || record.secret_hash.len() > 128
        || !record.secret_hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(invalid(format!(
            "plugins/plugins.json: plugin {} has an invalid secret_hash",
            record.name
        )));
    }
    if let Some(read) = &record.read {
        validate_read_grant(read)?;
    }
    if let Some(post) = &record.post {
        validate_post_grant(post)?;
    }
    Ok(())
}

fn plugins_dir(home: &Path) -> PathBuf {
    home.join(PLUGINS_DIR)
}

pub fn plugins_path(home: &Path) -> PathBuf {
    plugins_dir(home).join(PLUGINS_FILE)
}

pub fn credential_path(home: &Path, name: &str) -> PathBuf {
    plugins_dir(home).join(format!("{name}.credential.json"))
}

fn ensure_dir(home: &Path) -> Result<PathBuf> {
    let dir = plugins_dir(home);
    if !dir.is_dir() {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(&dir)?;
    }
    Ok(dir)
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let dir = path
        .parent()
        .ok_or_else(|| invalid("no folder for the file"))?;
    let tmp = dir.join(format!(".{}.tmp", crate::store::new_id()));
    {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&tmp)?;
        std::io::Write::write_all(&mut file, bytes)?;
        file.sync_all()?;
    }
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

pub fn load_plugins(home: &Path) -> Result<Vec<PluginRecord>> {
    let path = plugins_path(home);
    let text = match std::fs::read_to_string(&path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(invalid(format!(
                "cannot read {}: {}",
                path.display(),
                e.kind()
            )))
        }
    };
    let file: PluginsFile = serde_json::from_str(&text).map_err(|e| {
        invalid(format!(
            "{} does not parse at line {}, column {}",
            path.display(),
            e.line(),
            e.column()
        ))
    })?;
    let mut names = BTreeSet::new();
    for record in &file.plugins {
        validate_record(record)?;
        if !names.insert(record.name.to_ascii_lowercase()) {
            return Err(invalid(format!(
                "{} lists plugin {} twice",
                path.display(),
                record.name
            )));
        }
    }
    Ok(file.plugins)
}

pub fn inspect(home: &Path) -> Result<PluginsReport> {
    let path = plugins_path(home);
    if !path.exists() {
        return Ok(PluginsReport::default());
    }
    match load_plugins(home) {
        Ok(plugins) => Ok(PluginsReport {
            configured: plugins.len(),
            file_problem: None,
        }),
        Err(e) => Ok(PluginsReport {
            configured: 0,
            file_problem: Some(e.to_string()),
        }),
    }
}

fn edit_plugins<T>(home: &Path, f: impl FnOnce(&mut Vec<PluginRecord>) -> Result<T>) -> Result<T> {
    ensure_dir(home)?;
    let mut plugins = load_plugins(home)?;
    let out = f(&mut plugins)?;
    let text = serde_json::to_string_pretty(&PluginsFile { plugins })?;
    write_private(&plugins_path(home), format!("{text}\n").as_bytes())?;
    Ok(out)
}

fn normalize_pr(raw: &str) -> Result<String> {
    let bad = || {
        invalid(format!(
            "invalid pull request {raw:?}: use OWNER/REPO#N, #N or N"
        ))
    };
    let (repo, number) = match raw.rsplit_once('#') {
        Some((repo, number)) => (repo, number),
        None => ("", raw),
    };
    if number.is_empty() || number.len() > 10 || !number.bytes().all(|b| b.is_ascii_digit()) {
        return Err(bad());
    }
    if !repo.is_empty() {
        let ok = repo.split_once('/').is_some_and(|(owner, repo)| {
            let part = |s: &str| {
                !s.is_empty()
                    && s.len() <= 100
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            };
            part(owner) && part(repo)
        });
        if !ok {
            return Err(bad());
        }
    }
    Ok(format!("{}#{}", repo.to_ascii_lowercase(), number))
}

#[cfg(unix)]
fn read_credential_file(path: &Path, max_bytes: u64) -> Result<PluginCredential> {
    use std::os::unix::fs::PermissionsExt;

    let file = std::fs::File::open(path).map_err(|_| {
        Error::Forbidden("UNAUTHENTICATED: missing or unreadable plugin credential".into())
    })?;
    let metadata = file.metadata().map_err(|_| {
        Error::Forbidden("UNAUTHENTICATED: missing or unreadable plugin credential".into())
    })?;
    if !(metadata.is_file()
        && metadata.permissions().mode() & 0o777 == 0o600
        && metadata.len() <= max_bytes)
    {
        return Err(Error::Forbidden(
            "UNAUTHENTICATED: plugin credential must be an owner-only regular file".into(),
        ));
    }
    serde_json::from_reader(file.take(max_bytes))
        .map_err(|_| Error::Forbidden("UNAUTHENTICATED: invalid plugin credential".into()))
}

#[cfg(not(unix))]
fn read_credential_file(path: &Path, max_bytes: u64) -> Result<PluginCredential> {
    let file = std::fs::File::open(path).map_err(|_| {
        Error::Forbidden("UNAUTHENTICATED: missing or unreadable plugin credential".into())
    })?;
    let metadata = file.metadata().map_err(|_| {
        Error::Forbidden("UNAUTHENTICATED: missing or unreadable plugin credential".into())
    })?;
    if !metadata.is_file() || metadata.len() > max_bytes {
        return Err(Error::Forbidden(
            "UNAUTHENTICATED: invalid plugin credential".into(),
        ));
    }
    serde_json::from_reader(file.take(max_bytes))
        .map_err(|_| Error::Forbidden("UNAUTHENTICATED: invalid plugin credential".into()))
}

fn authenticate(home: &Path, credential: &Path) -> Result<AuthenticatedPlugin> {
    let plugins = load_plugins(home).map_err(|e| {
        Error::Forbidden(format!(
            "UNAVAILABLE: plugin configuration is invalid or unreadable: {e}"
        ))
    })?;
    let actual = credential.canonicalize().map_err(|_| {
        Error::Forbidden("UNAUTHENTICATED: missing or unreadable plugin credential".into())
    })?;
    let cred = read_credential_file(&actual, 4096)?;
    let expected = credential_path(home, &cred.name)
        .canonicalize()
        .map_err(|_| Error::Forbidden("UNAUTHENTICATED: unknown plugin credential".into()))?;
    if actual != expected {
        return Err(Error::Forbidden(
            "UNAUTHENTICATED: plugin credential is not the approved file for this Another home"
                .into(),
        ));
    }
    let Some(plugin) = plugins.into_iter().find(|plugin| plugin.name == cred.name) else {
        return Err(Error::Forbidden(
            "UNAUTHENTICATED: plugin identity is not approved on this Another home".into(),
        ));
    };
    if plugin.paused {
        return Err(Error::Forbidden(
            "PAUSED: plugin identity exists but is paused by the owner".into(),
        ));
    }
    let hash = sha256_hex(cred.secret.trim().as_bytes());
    if !secrets_eq(&plugin.secret_hash, &hash) {
        return Err(Error::Forbidden(
            "UNAUTHENTICATED: plugin credential is invalid or revoked".into(),
        ));
    }
    Ok(AuthenticatedPlugin {
        name: plugin.name,
        read: plugin.read,
        post: plugin.post,
    })
}

impl Store {
    pub fn approve_plugin(
        &self,
        home: &Path,
        name: &str,
        read: Option<PluginReadGrant>,
        post: Option<PluginPostGrant>,
    ) -> Result<ApprovedPlugin> {
        valid_name(name)?;
        if let Some(read) = &read {
            validate_read_grant(read)?;
        }
        if let Some(post) = &post {
            validate_post_grant(post)?;
        }
        ensure_dir(home)?;
        let secret = format!("apk_{}", random_hex(24)?);
        let secret_hash = sha256_hex(secret.as_bytes());
        let created_at = fmt_ts(self.now());
        let record = PluginRecord {
            name: name.to_string(),
            created_at,
            created_by: "owner".into(),
            paused: false,
            read,
            post,
            secret_hash,
        };
        let path = credential_path(home, name);
        let credential = PluginCredential {
            name: name.to_string(),
            secret,
        };
        edit_plugins(home, |plugins| {
            if plugins
                .iter()
                .any(|plugin| plugin.name.eq_ignore_ascii_case(name))
            {
                return Err(Error::Conflict(format!(
                    "plugin {name:?} already exists; revoke it first to mint a new credential"
                )));
            }
            plugins.push(record.clone());
            plugins.sort_by(|left, right| left.name.cmp(&right.name));
            Ok(())
        })?;
        let bytes = serde_json::to_vec_pretty(&credential)?;
        if let Err(e) = write_private(&path, &bytes) {
            let _ = edit_plugins(home, |plugins| {
                plugins.retain(|plugin| plugin.name != name);
                Ok(())
            });
            let _ = std::fs::remove_file(&path);
            return Err(e);
        }
        Ok(ApprovedPlugin {
            plugin: PluginView::from(&record),
            credential_path: path.display().to_string(),
        })
    }

    pub fn revoke_plugin(&self, home: &Path, name: &str) -> Result<PluginView> {
        let removed = edit_plugins(home, |plugins| {
            let index = plugins
                .iter()
                .position(|plugin| plugin.name.eq_ignore_ascii_case(name))
                .ok_or_else(|| Error::NotFound(format!("no plugin {name:?}")))?;
            Ok(plugins.remove(index))
        })?;
        let _ = std::fs::remove_file(credential_path(home, &removed.name));
        Ok(PluginView::from(&removed))
    }

    pub fn plugin_feed_read(
        &self,
        home: &Path,
        credential: &Path,
        mut request: PluginFeedReadRequest,
    ) -> Result<PluginFeedReadResult> {
        let plugin = authenticate(home, credential)?;
        let grant = plugin.read.ok_or_else(|| {
            Error::Forbidden("FORBIDDEN: this plugin identity has no feed read permission".into())
        })?;
        let limit = request
            .limit
            .unwrap_or(DEFAULT_FEED_LIMIT)
            .clamp(1, MAX_FEED_LIMIT);
        let replay = request.replay.take().unwrap_or_else(|| "latest".into());
        if replay != "latest" && replay != "from_start" {
            return Err(invalid("replay must be latest or from_start"));
        }
        let request_cursor = request.cursor.clone();
        let filter = ReadFilter::new(&grant, &request, self.node_id())?;
        let latest_seq = self.read(|conn| {
            conn.query_row("SELECT COALESCE(MAX(seq), 0) FROM events", [], |row| {
                row.get(0)
            })
            .map_err(Error::from)
        })?;
        let mut cursor = match request_cursor.as_deref() {
            Some(cursor) => parse_cursor(cursor)?,
            None if replay == "from_start" => 0,
            None => latest_seq,
        };
        if request_cursor.is_none() && replay == "latest" {
            return Ok(PluginFeedReadResult {
                plugin: plugin.name,
                next_cursor: encode_cursor(latest_seq),
                events: Vec::new(),
            });
        }
        let mut out = Vec::new();
        let mut scanned = cursor;
        loop {
            let rows = self.read(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT seq, event_id, node_id, ts, actor, kind, payload FROM events
                     WHERE seq > ?1 ORDER BY seq LIMIT 512",
                )?;
                let rows = stmt
                    .query_map([cursor], |row| {
                        Ok((
                            row.get::<_, i64>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, i64>(3)?,
                            row.get::<_, String>(4)?,
                            row.get::<_, String>(5)?,
                            row.get::<_, String>(6)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })?;
            if rows.is_empty() {
                break;
            }
            for row in rows {
                scanned = row.0;
                cursor = row.0;
                if let Some(event) = self.map_public_event(row)? {
                    if filter.matches(&event) {
                        out.push(event);
                        if out.len() >= limit as usize {
                            return Ok(PluginFeedReadResult {
                                plugin: plugin.name,
                                next_cursor: encode_cursor(scanned),
                                events: out,
                            });
                        }
                    }
                }
            }
        }
        Ok(PluginFeedReadResult {
            plugin: plugin.name,
            next_cursor: encode_cursor(scanned),
            events: out,
        })
    }

    pub fn plugin_feed_post(
        &self,
        home: &Path,
        credential: &Path,
        mut request: PluginPostRequest,
    ) -> Result<PluginPostResult> {
        let plugin = authenticate(home, credential)?;
        let grant = plugin.post.ok_or_else(|| {
            Error::Forbidden("FORBIDDEN: this plugin identity has no feed post permission".into())
        })?;
        let stored = self.prepare_plugin_post(&plugin.name, &grant, &mut request)?;
        let actor = format!("plugin:{}", plugin.name);
        if let Some(dedupe_key) = stored.dedupe_key.as_deref() {
            let existing = self.read(|conn| {
                Ok(conn
                    .query_row(
                        "SELECT event_id, json_extract(payload, '$.content_hash')
                         FROM events
                         WHERE actor = ?1 AND kind = ?2 AND ts >= ?3
                           AND json_extract(payload, '$.dedupe_key') = ?4
                         ORDER BY seq DESC LIMIT 1",
                        params![actor, POST_KIND, self.now() - DEDUPE_RETAIN_MS, dedupe_key],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                            ))
                        },
                    )
                    .optional()?)
            })?;
            if let Some((event_id, stored_hash)) = existing {
                if stored_hash == stored.content_hash {
                    return Ok(PluginPostResult {
                        event_id,
                        event: stored.event,
                        created: false,
                    });
                }
                return Err(Error::Conflict(
                    "CONFLICT: dedupe_key was already used for different content".into(),
                ));
            }
        }
        let count: i64 = self.read(|conn| {
            conn.query_row(
                "SELECT COUNT(*) FROM events WHERE actor = ?1 AND kind = ?2 AND ts >= ?3",
                params![actor, POST_KIND, self.now() - 60_000],
                |row| row.get(0),
            )
            .map_err(Error::from)
        })?;
        if count >= i64::from(grant.max_posts_per_minute) {
            return Err(Error::Forbidden(format!(
                "RATE_LIMITED: this plugin may post at most {} events per minute",
                grant.max_posts_per_minute
            )));
        }
        let payload = json!({
            "event": stored.event,
            "project": stored.project,
            "scope": stored.scope,
            "lane": stored.lane,
            "pr": stored.pr,
            "head_sha": stored.head_sha,
            "status": stored.status,
            "receipt_path": stored.receipt_path,
            "title": stored.title,
            "summary": stored.summary,
            "body": stored.body,
            "refs": stored.refs,
            "dedupe_key": stored.dedupe_key,
            "content_hash": stored.content_hash,
        });
        let event_id = self.write(|tx| tx.emit(&actor, POST_KIND, payload))?;
        Ok(PluginPostResult {
            event_id,
            event: stored.event,
            created: true,
        })
    }

    fn prepare_plugin_post(
        &self,
        plugin: &str,
        grant: &PluginPostGrant,
        request: &mut PluginPostRequest,
    ) -> Result<StoredPluginPost> {
        if !grant.events.iter().any(|event| event == &request.event) {
            return Err(Error::Forbidden(format!(
                "FORBIDDEN: plugin:{plugin} may not post {:?}",
                request.event
            )));
        }
        if !POSTABLE_EVENTS.contains(&request.event.as_str()) {
            return Err(Error::Forbidden(format!(
                "FORBIDDEN: {:?} is not postable by plugins",
                request.event
            )));
        }
        if let Some(project) = request.project.as_deref() {
            validate_project_slug(project)?;
            if !grant.projects.is_empty()
                && !grant.projects.iter().any(|allowed| allowed == project)
            {
                return Err(Error::Forbidden(format!(
                    "FORBIDDEN: plugin:{plugin} may not post to project {project:?}"
                )));
            }
            let known: bool = self.read(|conn| {
                conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM projects WHERE slug = ?1)",
                    [project],
                    |row| row.get(0),
                )
                .map_err(Error::from)
            })?;
            if !known {
                return Err(invalid(format!("unknown project {project:?}")));
            }
        } else if PLUGIN_POST_TYPES.contains(&request.event.as_str()) && !grant.projects.is_empty()
        {
            return Err(Error::Forbidden(
                "FORBIDDEN: plugin native posts must name an approved project".into(),
            ));
        }
        if let Some(scope) = request.scope.as_deref() {
            validate_scope(scope)?;
        }
        if let Some(lane) = request.lane.as_deref() {
            valid_one_line("lane", lane, 200)?;
        }
        if let Some(pr) = request.pr.as_deref() {
            request.pr = Some(normalize_pr(pr)?);
        }
        if let Some(sha) = request.head_sha.as_deref() {
            request.head_sha = Some(validate_sha(sha)?);
        }
        if let Some(status) = request.status.as_deref() {
            validate_status(status)?;
        }
        if let Some(title) = request.title.as_deref() {
            valid_one_line("title", title, MAX_TITLE_CHARS)?;
        }
        let summary = request
            .summary
            .as_deref()
            .ok_or_else(|| invalid("summary is required"))?;
        valid_one_line("summary", summary, MAX_SUMMARY_CHARS)?;
        let body = request
            .body
            .as_deref()
            .map(|body| normalize_body(body, grant.max_body_bytes))
            .transpose()?;
        if request.refs.len() > MAX_REFS {
            return Err(invalid(format!(
                "refs has {} items; the limit is {MAX_REFS}",
                request.refs.len()
            )));
        }
        for reference in &mut request.refs {
            validate_ref(reference)?;
        }
        if let Some(dedupe_key) = request.dedupe_key.as_deref() {
            valid_one_line("dedupe_key", dedupe_key, 128)?;
        }
        match request.event.as_str() {
            "pr.ci_changed" | "pr.mergeable" | "review.verdict" if request.pr.is_none() => {
                return Err(invalid(format!("{} needs pr", request.event)));
            }
            "lane.done" | "lane.blocked" | "lane.needs_input" if request.lane.is_none() => {
                return Err(invalid(format!("{} needs lane", request.event)));
            }
            _ => {}
        }
        let normalized = json!({
            "event": request.event,
            "project": request.project,
            "scope": request.scope,
            "lane": request.lane,
            "pr": request.pr,
            "head_sha": request.head_sha,
            "status": request.status,
            "receipt_path": Value::Null,
            "title": request.title,
            "summary": summary,
            "body": body,
            "refs": request.refs,
        });
        let content_hash = sha256_hex(normalized.to_string().as_bytes());
        Ok(StoredPluginPost {
            event: request.event.clone(),
            project: request.project.clone(),
            scope: request.scope.clone(),
            lane: request.lane.clone(),
            pr: request.pr.clone(),
            head_sha: request.head_sha.clone(),
            status: request.status.clone(),
            receipt_path: None,
            title: request.title.clone(),
            summary: summary.to_string(),
            body,
            refs: request.refs.clone(),
            dedupe_key: request.dedupe_key.clone(),
            content_hash,
        })
    }

    fn map_public_event(
        &self,
        row: (i64, String, String, i64, String, String, String),
    ) -> Result<Option<PluginFeedEvent>> {
        let (seq, event_id, node_id, ts_ms, actor, kind, payload) = row;
        let payload: Value = serde_json::from_str(&payload).unwrap_or(Value::Null);
        if let Some(event) = kind.strip_prefix(alerts::EXTERNAL_PREFIX) {
            if !EMIT_TYPES.contains(&event) {
                return Ok(None);
            }
            return Ok(Some(PluginFeedEvent {
                cursor: encode_cursor(seq),
                event_id,
                ts: fmt_ts(ts_ms),
                event: event.to_string(),
                source: "external".into(),
                emitted_by: Some(actor),
                plugin: None,
                project: payload
                    .get("project")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                agent: payload
                    .get("lane")
                    .and_then(Value::as_str)
                    .filter(|lane| lane.contains('@'))
                    .map(str::to_string),
                item: None,
                scope: None,
                lane: s(&payload, "lane"),
                pane: s(&payload, "pane"),
                pr: s(&payload, "pr"),
                head_sha: s(&payload, "head_sha"),
                status: s(&payload, "status"),
                receipt_path: s(&payload, "receipt_path"),
                subject: None,
                summary: s(&payload, "summary"),
                path: None,
                node_id,
                pid: None,
                process_started_at: None,
                liveness: None,
                leases: Vec::new(),
                leases_more: 0,
                holds: Vec::new(),
                holds_more: 0,
                title: None,
                body: None,
                refs: Vec::new(),
            }));
        }
        if kind == POST_KIND {
            let name = actor.strip_prefix("plugin:").unwrap_or(&actor).to_string();
            return Ok(Some(PluginFeedEvent {
                cursor: encode_cursor(seq),
                event_id,
                ts: fmt_ts(ts_ms),
                event: s(&payload, "event").unwrap_or_else(|| "plugin.report".into()),
                source: "plugin".into(),
                emitted_by: Some(actor),
                plugin: Some(name),
                project: s(&payload, "project"),
                agent: None,
                item: None,
                scope: s(&payload, "scope"),
                lane: s(&payload, "lane"),
                pane: None,
                pr: s(&payload, "pr"),
                head_sha: s(&payload, "head_sha"),
                status: s(&payload, "status"),
                receipt_path: s(&payload, "receipt_path"),
                subject: None,
                summary: s(&payload, "summary"),
                path: None,
                node_id,
                pid: None,
                process_started_at: None,
                liveness: None,
                leases: Vec::new(),
                leases_more: 0,
                holds: Vec::new(),
                holds_more: 0,
                title: s(&payload, "title"),
                body: s(&payload, "body"),
                refs: serde_json::from_value(
                    payload
                        .get("refs")
                        .cloned()
                        .unwrap_or(Value::Array(Vec::new())),
                )
                .unwrap_or_default(),
            }));
        }
        if matches!(
            kind.as_str(),
            "agent.presence" | "agent.orphaned" | "agent.orphan_cleared"
        ) {
            let agent_id = s(&payload, "agent_id").unwrap_or_default();
            let agent = agent_address(self, &agent_id)?;
            let mut feed = PluginFeedEvent {
                cursor: encode_cursor(seq),
                event_id,
                ts: fmt_ts(ts_ms),
                event: kind.clone(),
                source: "another".into(),
                emitted_by: None,
                plugin: None,
                project: project_of(&agent),
                agent: Some(agent),
                item: None,
                scope: None,
                lane: None,
                pane: None,
                pr: None,
                head_sha: None,
                status: None,
                receipt_path: None,
                subject: None,
                summary: presence_summary(&kind, &payload),
                path: None,
                node_id,
                pid: payload
                    .get("pid")
                    .and_then(Value::as_u64)
                    .and_then(|pid| u32::try_from(pid).ok()),
                process_started_at: payload.get("started").and_then(as_process_started),
                liveness: s(&payload, "liveness").or_else(|| match kind.as_str() {
                    "agent.presence" | "agent.orphan_cleared" => Some("live".into()),
                    "agent.orphaned" => Some("orphaned".into()),
                    _ => None,
                }),
                leases: plugin_leases(&payload),
                leases_more: payload
                    .get("leases_more")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                holds: plugin_holds(&payload),
                holds_more: payload
                    .get("holds_more")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize,
                title: None,
                body: None,
                refs: Vec::new(),
            };
            if feed.project.is_none() {
                feed.project = payload
                    .get("project")
                    .and_then(Value::as_str)
                    .map(str::to_string);
            }
            return Ok(Some(feed));
        }
        let event = match kind.as_str() {
            "session.ended" => "agent.done",
            "queue.proposed" => "queue.proposed",
            "queue.admitted" => "queue.admitted",
            "queue.claimed" => "queue.claimed",
            "queue.completed" => "queue.done",
            "queue.rejected" => "queue.done",
            "queue.released" => "queue.released",
            "queue.handoff" => "queue.released",
            alerts::DELIVERY_FAILED_KIND => alerts::DELIVERY_FAILED_KIND,
            _ => return Ok(None),
        };
        let status = match kind.as_str() {
            "queue.completed" => Some("completed".to_string()),
            "queue.rejected" => Some("rejected".to_string()),
            "queue.released" => Some("released".to_string()),
            "queue.handoff" => Some("handoff".to_string()),
            _ => s(&payload, "status"),
        };
        let mut feed = PluginFeedEvent {
            cursor: encode_cursor(seq),
            event_id,
            ts: fmt_ts(ts_ms),
            event: event.to_string(),
            source: "another".into(),
            emitted_by: None,
            plugin: None,
            project: None,
            agent: None,
            item: None,
            scope: None,
            lane: s(&payload, "lane"),
            pane: s(&payload, "pane"),
            pr: s(&payload, "pr"),
            head_sha: s(&payload, "head_sha"),
            status,
            receipt_path: s(&payload, "receipt_path"),
            subject: s(&payload, "subject"),
            summary: s(&payload, "summary"),
            path: s(&payload, "path"),
            node_id,
            pid: None,
            process_started_at: None,
            liveness: None,
            leases: Vec::new(),
            leases_more: 0,
            holds: Vec::new(),
            holds_more: 0,
            title: None,
            body: None,
            refs: Vec::new(),
        };
        if actor != "owner" && actor != "system" {
            feed.agent = Some(actor.clone());
            feed.project = project_of(&actor);
        }
        if feed.event.starts_with("queue.") {
            let item_id = s(&payload, "item_id").unwrap_or_default();
            if !item_id.is_empty() {
                let found: Option<(i64, Option<String>)> = self.read(|conn| {
                    Ok(conn
                        .query_row(
                            "SELECT seq, scope FROM queue_items WHERE item_id = ?1",
                            [&item_id],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()?)
                })?;
                let (seq, scope) = found.unwrap_or((
                    payload.get("seq").and_then(Value::as_i64).unwrap_or(0),
                    None,
                ));
                if seq > 0 {
                    feed.item = Some(format!("Q{seq}"));
                }
                feed.scope = scope.or_else(|| s(&payload, "scope"));
            }
        }
        Ok(Some(feed))
    }
}

fn s(payload: &Value, key: &str) -> Option<String> {
    payload.get(key).and_then(Value::as_str).map(str::to_string)
}

fn as_process_started(value: &Value) -> Option<String> {
    value
        .as_u64()
        .map(|value| value.to_string())
        .or_else(|| value.as_i64().map(|value| value.to_string()))
        .or_else(|| value.as_str().map(str::to_string))
}

fn plugin_leases(payload: &Value) -> Vec<PluginHeldLease> {
    payload
        .get("leases")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|lease| {
            Some(PluginHeldLease {
                lease_id: lease.get("lease_id")?.as_str()?.to_string(),
                kind: lease.get("kind")?.as_str()?.to_string(),
                name: lease.get("name")?.as_str()?.to_string(),
                expires_at: fmt_ts(lease.get("expires_at")?.as_i64()?),
            })
        })
        .collect()
}

fn plugin_holds(payload: &Value) -> Vec<PluginHeldHold> {
    payload
        .get("holds")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|hold| {
            Some(PluginHeldHold {
                hold_id: hold.get("hold_id")?.as_str()?.to_string(),
                project: hold.get("project")?.as_str()?.to_string(),
                pattern: hold.get("pattern")?.as_str()?.to_string(),
                expires_at: fmt_ts(hold.get("expires_at")?.as_i64()?),
            })
        })
        .collect()
}

fn presence_summary(kind: &str, payload: &Value) -> Option<String> {
    match kind {
        "agent.presence" => Some("agent presence updated".into()),
        "agent.orphaned" => {
            let reason = s(payload, "reason").unwrap_or_else(|| "process gone".into());
            Some(format!("agent appears orphaned ({reason})"))
        }
        "agent.orphan_cleared" => Some("agent presence returned; orphan flag cleared".into()),
        _ => None,
    }
}

fn agent_address(store: &Store, id: &str) -> Result<String> {
    store.read(|conn| {
        Ok(conn
            .query_row(
                "SELECT address FROM agents WHERE agent_id = ?1",
                [id],
                |row| row.get::<_, String>(0),
            )
            .optional()?
            .unwrap_or_else(|| id.to_string()))
    })
}

fn project_of(address: &str) -> Option<String> {
    let mut parts = address.split('@');
    parts.next()?;
    parts
        .next()
        .filter(|project| !project.is_empty())
        .map(str::to_string)
}

fn encode_cursor(seq: i64) -> String {
    format!("{CURSOR_PREFIX}{seq}")
}

fn parse_cursor(cursor: &str) -> Result<i64> {
    let Some(value) = cursor.strip_prefix(CURSOR_PREFIX) else {
        return Err(Error::Forbidden(
            "CURSOR_GONE: this cursor is not valid on this node".into(),
        ));
    };
    value
        .parse::<i64>()
        .map_err(|_| Error::Forbidden("CURSOR_GONE: this cursor is not valid on this node".into()))
}

struct ReadFilter<'a> {
    events: BTreeSet<&'a str>,
    statuses: Option<BTreeSet<&'a str>>,
    projects: BTreeSet<&'a str>,
    projectless: bool,
    agents: Option<BTreeSet<&'a str>>,
    nodes: Option<BTreeSet<&'a str>>,
}

impl<'a> ReadFilter<'a> {
    fn new(
        grant: &'a PluginReadGrant,
        request: &'a PluginFeedReadRequest,
        local_node: &'a str,
    ) -> Result<Self> {
        if grant.events.is_empty() || (grant.projects.is_empty() && !grant.projectless) {
            return Err(Error::Forbidden(
                "FORBIDDEN: this plugin identity has no feed read permission".into(),
            ));
        }
        let events = select_filter(&grant.events, &request.events, "event", |value| {
            if readable_event(value) {
                Ok(())
            } else {
                Err(invalid(format!("unknown event type {value:?}")))
            }
        })?;
        let statuses = optional_filter(
            &grant.statuses,
            &request.statuses,
            "status",
            validate_status,
        )?;
        let projects = select_filter(
            &grant.projects,
            &request.projects,
            "project",
            validate_project_slug,
        )?;
        let projectless = match request.projectless {
            Some(true) if !grant.projectless => {
                return Err(Error::Forbidden(
                    "FORBIDDEN: this plugin identity may not read projectless events".into(),
                ));
            }
            Some(value) => value,
            None if !request.projects.is_empty() => false,
            None => grant.projectless,
        };
        let agents = optional_filter(&grant.agents, &request.agents, "agent", |value| {
            valid_one_line("agent", value, 200)
        })?;
        let nodes = optional_filter(&grant.nodes, &request.nodes, "node", |value| {
            valid_one_line("node", value, 200)
        })?;
        let _ = local_node;
        Ok(Self {
            events,
            statuses,
            projects,
            projectless,
            agents,
            nodes,
        })
    }

    fn matches(&self, event: &PluginFeedEvent) -> bool {
        if !self.events.contains(event.event.as_str()) {
            return false;
        }
        match event.project.as_deref() {
            Some(project) if !self.projects.is_empty() && !self.projects.contains(project) => {
                return false;
            }
            None if !self.projectless => return false,
            _ => {}
        }
        if let Some(statuses) = &self.statuses {
            let Some(status) = event.status.as_deref() else {
                return false;
            };
            if !statuses.contains(status) {
                return false;
            }
        }
        if let Some(agents) = &self.agents {
            let Some(agent) = event.agent.as_deref() else {
                return false;
            };
            if !agents.contains(agent) {
                return false;
            }
        }
        if let Some(nodes) = &self.nodes {
            if !nodes.contains(event.node_id.as_str()) {
                return false;
            }
        }
        true
    }
}

fn select_filter<'a>(
    grant: &'a [String],
    request: &'a [String],
    what: &str,
    validate: impl Fn(&str) -> Result<()>,
) -> Result<BTreeSet<&'a str>> {
    let granted: BTreeSet<&str> = grant.iter().map(String::as_str).collect();
    if request.is_empty() {
        return Ok(granted);
    }
    let mut selected = BTreeSet::new();
    for value in request {
        validate(value)?;
        if !granted.contains(value.as_str()) {
            return Err(Error::Forbidden(format!(
                "FORBIDDEN: this plugin identity may not read {what} {value:?}"
            )));
        }
        selected.insert(value.as_str());
    }
    Ok(selected)
}

fn optional_filter<'a>(
    grant: &'a [String],
    request: &'a [String],
    what: &str,
    validate: impl Fn(&str) -> Result<()>,
) -> Result<Option<BTreeSet<&'a str>>> {
    if grant.is_empty() {
        if request.is_empty() {
            return Ok(None);
        }
        for value in request {
            validate(value)?;
        }
        return Ok(Some(request.iter().map(String::as_str).collect()));
    }
    let selected = select_filter(grant, request, what, validate)?;
    Ok(Some(selected))
}

pub fn public_plugin_scope(scope: &AlertScope) -> Option<&str> {
    match scope {
        AlertScope::Plugin(name) => Some(name),
        _ => None,
    }
}
