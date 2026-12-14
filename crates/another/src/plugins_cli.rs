//! `another plugin`: owner-approved local plugin identities, feed reads and bounded
//! informational posts. Another never runs plugin code.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use another_core::{
    ApprovedPlugin, PluginFeedReadRequest, PluginPostGrant, PluginPostRequest, PluginReadGrant,
    PluginRef, PluginView, Store,
};
use anyhow::Context;
use clap::{Args, Subcommand};

use crate::cli::emit;

pub const PLUGIN_CREDENTIAL_VAR: &str = "ANOTHER_PLUGIN_CREDENTIAL";

#[derive(Debug, Subcommand)]
pub enum PluginCmd {
    /// Approve one local plugin identity and mint its private credential file (--owner only).
    Approve {
        name: String,
        #[arg(long)]
        owner: bool,
        #[arg(long = "read-project", value_delimiter = ',')]
        read_projects: Vec<String>,
        #[arg(long = "read-projectless")]
        read_projectless: bool,
        #[arg(long = "read-event", value_delimiter = ',')]
        read_events: Vec<String>,
        #[arg(long = "read-agent", value_delimiter = ',')]
        read_agents: Vec<String>,
        #[arg(long = "read-node", value_delimiter = ',')]
        read_nodes: Vec<String>,
        #[arg(long = "read-status", value_delimiter = ',')]
        read_statuses: Vec<String>,
        #[arg(long = "post-project", value_delimiter = ',')]
        post_projects: Vec<String>,
        #[arg(long = "post-event", value_delimiter = ',')]
        post_events: Vec<String>,
        #[arg(long, default_value_t = another_core::DEFAULT_MAX_BODY_BYTES)]
        max_body_bytes: usize,
        #[arg(long, default_value_t = another_core::DEFAULT_MAX_POSTS_PER_MINUTE)]
        max_posts_per_minute: u32,
    },
    /// Revoke one plugin identity and delete its credential file (--owner only).
    Revoke {
        name: String,
        #[arg(long)]
        owner: bool,
    },
    /// List approved plugin identities.
    List,
    /// Show one approved plugin identity.
    Show { name: String },
    /// Read or post through the local plugin feed.
    #[command(subcommand)]
    Feed(FeedCmd),
}

#[derive(Debug, Subcommand)]
pub enum FeedCmd {
    /// Read the public feed with a plugin credential.
    Read {
        #[arg(long, env = PLUGIN_CREDENTIAL_VAR)]
        credential: PathBuf,
        #[arg(long)]
        cursor: Option<String>,
        #[arg(long)]
        replay: Option<String>,
        #[arg(long = "event", value_delimiter = ',')]
        events: Vec<String>,
        #[arg(long = "status", value_delimiter = ',')]
        statuses: Vec<String>,
        #[arg(long = "project", value_delimiter = ',')]
        projects: Vec<String>,
        #[arg(long)]
        projectless: bool,
        #[arg(long = "agent", value_delimiter = ',')]
        agents: Vec<String>,
        #[arg(long = "node", value_delimiter = ',')]
        nodes: Vec<String>,
        #[arg(long)]
        limit: Option<u32>,
    },
    /// Post bounded information into the feed with a plugin credential.
    Post {
        #[arg(long, env = PLUGIN_CREDENTIAL_VAR)]
        credential: PathBuf,
        #[arg(long)]
        event: String,
        #[arg(long)]
        project: Option<String>,
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        lane: Option<String>,
        #[arg(long)]
        pr: Option<String>,
        #[arg(long)]
        head_sha: Option<String>,
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        title: Option<String>,
        #[arg(long)]
        summary: String,
        /// Body text; pass - to read stdin.
        #[arg(long)]
        body: Option<String>,
        /// Typed public pointer, for example pr:tamler/another#392 or path:docs/README.md.
        #[arg(long = "ref")]
        refs: Vec<String>,
        #[arg(long)]
        dedupe_key: Option<String>,
    },
}

#[derive(Debug, Args)]
pub struct PluginCredentialArg {
    #[arg(long, env = PLUGIN_CREDENTIAL_VAR)]
    credential: PathBuf,
}

fn owner_only(owner: bool, what: &str) -> anyhow::Result<()> {
    if !owner {
        anyhow::bail!(
            "plugin approval is the owner's alone: run the command with --owner at a terminal"
        )
    }
    crate::queue_cli::owner_terminal()?;
    crate::queue_cli::owner_confirm(what)
}

fn approved_line(plugin: &PluginView) -> String {
    let mut line = plugin.name.to_string();
    if plugin.paused {
        line.push_str("  (paused)");
    }
    line.push_str(&format!(
        "\n  created {} by {}",
        plugin.created_at, plugin.created_by
    ));
    if let Some(read) = &plugin.read {
        let projects = if read.projects.is_empty() {
            String::new()
        } else {
            read.projects.join(",")
        };
        let projectless = if read.projectless {
            if projects.is_empty() {
                "projectless".to_string()
            } else {
                format!("{projects},projectless")
            }
        } else {
            projects
        };
        line.push_str(&format!(
            "\n  read  events {}  projects {}",
            read.events.join(","),
            if projectless.is_empty() {
                "(none)"
            } else {
                &projectless
            }
        ));
    }
    if let Some(post) = &plugin.post {
        line.push_str(&format!(
            "\n  post  events {}  projects {}  max body {} bytes  max {} per minute",
            post.events.join(","),
            if post.projects.is_empty() {
                "(any projectless or explicit project)".to_string()
            } else {
                post.projects.join(",")
            },
            post.max_body_bytes,
            post.max_posts_per_minute
        ));
    }
    line
}

fn read_grant(
    read_projects: Vec<String>,
    read_projectless: bool,
    read_events: Vec<String>,
    read_agents: Vec<String>,
    read_nodes: Vec<String>,
    read_statuses: Vec<String>,
) -> Option<PluginReadGrant> {
    if read_projects.is_empty()
        && !read_projectless
        && read_events.is_empty()
        && read_agents.is_empty()
        && read_nodes.is_empty()
        && read_statuses.is_empty()
    {
        return None;
    }
    Some(PluginReadGrant {
        projects: read_projects,
        projectless: read_projectless,
        events: read_events,
        agents: read_agents,
        nodes: read_nodes,
        statuses: read_statuses,
    })
}

fn post_grant(
    post_projects: Vec<String>,
    post_events: Vec<String>,
    max_body_bytes: usize,
    max_posts_per_minute: u32,
) -> Option<PluginPostGrant> {
    if post_projects.is_empty() && post_events.is_empty() {
        return None;
    }
    Some(PluginPostGrant {
        projects: post_projects,
        events: post_events,
        max_body_bytes,
        max_posts_per_minute,
    })
}

fn parse_refs(values: &[String]) -> anyhow::Result<Vec<PluginRef>> {
    values
        .iter()
        .map(|value| {
            let (kind, value) = value
                .split_once(':')
                .context("refs use kind:value, for example pr:tamler/another#392")?;
            Ok(PluginRef {
                kind: kind.to_string(),
                value: value.to_string(),
            })
        })
        .collect()
}

fn maybe_body(body: Option<String>) -> anyhow::Result<Option<String>> {
    match body.as_deref() {
        Some("-") => {
            let mut text = String::new();
            std::io::stdin().read_to_string(&mut text)?;
            Ok(Some(text))
        }
        Some(text) => Ok(Some(text.to_string())),
        None => Ok(None),
    }
}

pub fn run_plugin(
    store: &Store,
    home: &Path,
    cmd: PluginCmd,
    json: bool,
) -> anyhow::Result<ExitCode> {
    Ok(match cmd {
        PluginCmd::Approve {
            name,
            owner,
            read_projects,
            read_projectless,
            read_events,
            read_agents,
            read_nodes,
            read_statuses,
            post_projects,
            post_events,
            max_body_bytes,
            max_posts_per_minute,
        } => {
            owner_only(owner, &format!("Approve the plugin identity {name}"))?;
            let approved = store.approve_plugin(
                home,
                &name,
                read_grant(
                    read_projects,
                    read_projectless,
                    read_events,
                    read_agents,
                    read_nodes,
                    read_statuses,
                ),
                post_grant(
                    post_projects,
                    post_events,
                    max_body_bytes,
                    max_posts_per_minute,
                ),
            )?;
            emit(json, &approved, |approved: &ApprovedPlugin| {
                format!(
                    "approved {}\ncredential path: {}\nkeep the file private; Another will not print its contents again",
                    approved.plugin.name, approved.credential_path
                )
            })
        }
        PluginCmd::Revoke { name, owner } => {
            owner_only(owner, &format!("Revoke the plugin identity {name}"))?;
            let revoked = store.revoke_plugin(home, &name)?;
            emit(json, &revoked, |plugin| format!("revoked {}", plugin.name))
        }
        PluginCmd::List => {
            let plugins = another_core::load_plugins(home)?;
            let public: Vec<PluginView> = plugins.iter().map(PluginView::from).collect();
            emit(json, &public, |plugins| {
                if plugins.is_empty() {
                    return "no approved plugins".into();
                }
                plugins
                    .iter()
                    .map(approved_line)
                    .collect::<Vec<_>>()
                    .join("\n")
            })
        }
        PluginCmd::Show { name } => {
            let plugins = another_core::load_plugins(home)?;
            let plugin = plugins
                .iter()
                .find(|plugin| plugin.name.eq_ignore_ascii_case(&name))
                .map(PluginView::from)
                .with_context(|| format!("no plugin {name:?}"))?;
            emit(json, &plugin, approved_line)
        }
        PluginCmd::Feed(FeedCmd::Read {
            credential,
            cursor,
            replay,
            events,
            statuses,
            projects,
            projectless,
            agents,
            nodes,
            limit,
        }) => {
            let result = store.plugin_feed_read(
                home,
                &credential,
                PluginFeedReadRequest {
                    cursor,
                    replay,
                    events,
                    statuses,
                    projects,
                    projectless: projectless.then_some(true),
                    agents,
                    nodes,
                    limit,
                },
            )?;
            emit(json, &result, |result| {
                if result.events.is_empty() {
                    return format!(
                        "{} next cursor {}\nno events",
                        result.plugin, result.next_cursor
                    );
                }
                let mut lines = vec![format!(
                    "{} next cursor {}",
                    result.plugin, result.next_cursor
                )];
                lines.extend(result.events.iter().map(|event| {
                    let mut line = format!(
                        "{}  {}  {}  {}",
                        event.ts, event.event, event.source, event.event_id
                    );
                    if let Some(plugin) = &event.plugin {
                        line.push_str(&format!("  plugin {plugin}"));
                    }
                    if let Some(project) = &event.project {
                        line.push_str(&format!("  project {project}"));
                    }
                    if let Some(status) = &event.status {
                        line.push_str(&format!("  status {status}"));
                    }
                    if let Some(summary) = &event.summary {
                        line.push_str(&format!("  {summary}"));
                    }
                    line
                }));
                lines.join("\n")
            })
        }
        PluginCmd::Feed(FeedCmd::Post {
            credential,
            event,
            project,
            scope,
            lane,
            pr,
            head_sha,
            status,
            title,
            summary,
            body,
            refs,
            dedupe_key,
        }) => {
            let result = store.plugin_feed_post(
                home,
                &credential,
                PluginPostRequest {
                    event,
                    project,
                    scope,
                    lane,
                    pr,
                    head_sha,
                    status,
                    title,
                    summary: Some(summary),
                    body: maybe_body(body)?,
                    refs: parse_refs(&refs)?,
                    dedupe_key,
                },
            )?;
            emit(json, &result, |result| {
                let verb = if result.created { "posted" } else { "replayed" };
                format!("{verb} {} ({})", result.event, result.event_id)
            })
        }
    })
}
