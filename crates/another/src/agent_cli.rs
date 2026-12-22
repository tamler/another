//! Short CLI commands backed by the guarded actor contract.

use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use another_core::{
    ActorProof, AgentEnvelope, AgentOperation, CompatibilityAction, InboxQuery, Store,
};
use anyhow::{Context, Result};
use serde::Serialize;
use serde_json::Value;

use crate::adapter_stdio::{load_joined_credential, no_actor};
use crate::cli::{
    body_arg, terminal_safe, write_stdout_line, Cli, Command, HoldCmd, EXIT_CONFLICT, EXIT_TIMEOUT,
};

const MAX_MAIL: u32 = 10;

pub(crate) fn handles(command: &Command) -> bool {
    matches!(
        command,
        Command::Inbox { .. }
            | Command::Send { .. }
            | Command::Ask { .. }
            | Command::Reply { .. }
            | Command::Ack { .. }
            | Command::Hold {
                command: None | Some(HoldCmd::Release { .. }),
                ..
            }
            | Command::Heartbeat {
                start: false,
                end: false,
                keep: false,
                ..
            }
    )
}

pub(crate) fn run(cli: &Cli) -> Result<Option<ExitCode>> {
    if !handles(&cli.command) {
        return Ok(None);
    }
    let home = cli
        .home
        .clone()
        .map_or_else(another_core::default_home, Ok)?;
    let open = || Store::open_quick(&home, Duration::from_millis(2000));
    let (store, proof) = if let Some(path) = &cli.credential {
        let store = open()?;
        let proof = match native_credential(&home, path) {
            Some(proof) => proof,
            None => load_joined_credential(&store, path)?.0,
        };
        (store, proof)
    } else {
        let proof = native_proof(&home).ok_or_else(no_actor)?;
        (open()?, proof)
    };
    let selected = match &cli.command {
        Command::Send { from, .. } | Command::Reply { from, .. } => from.as_deref(),
        Command::Inbox { agent, .. }
        | Command::Ack { agent, .. }
        | Command::Heartbeat { agent, .. }
        | Command::Hold {
            command: Some(HoldCmd::Release { agent, .. }),
            ..
        } => agent.agent.as_deref(),
        _ => None,
    };
    if let Some(selected) = selected {
        let caller = store.agent(&proof.actor_id)?;
        if selected != caller.address && selected != caller.agent_id {
            return Err(no_actor().into());
        }
    }
    let apply = |action| {
        call(
            &store,
            AgentOperation::Compatibility {
                actor: proof.clone(),
                action,
            },
        )
        .and_then(|mut response| {
            response["result"]
                .as_object_mut()
                .and_then(|result| result.remove("projection"))
                .context("actor contract returned no projection")
        })
    };

    let result = match &cli.command {
        Command::Inbox {
            new,
            unread,
            urgent,
            after,
            wait,
            limit,
            ..
        } => {
            let limit = (*limit).clamp(1, MAX_MAIL);
            anyhow::ensure!(!new || !urgent, "--new and --urgent cannot be combined");
            anyhow::ensure!(
                !new || (after.is_none() && wait.is_none()),
                "--new cannot be combined with --after or --wait"
            );
            if after.is_some() || wait.is_some() {
                let wait_secs = wait.unwrap_or(0).min(another_core::MAX_WAIT_SECONDS);
                let deadline = std::time::Instant::now() + Duration::from_secs(wait_secs);
                let page = loop {
                    let page = store.actor_inbox_after(
                        &proof,
                        after.as_deref(),
                        limit,
                        *unread,
                        *urgent,
                    )?;
                    if !page.messages.is_empty() || std::time::Instant::now() >= deadline {
                        break page;
                    }
                    let step = deadline
                        .saturating_duration_since(std::time::Instant::now())
                        .min(Duration::from_millis(250));
                    std::thread::sleep(step);
                };
                let now = store.now();
                let messages: Vec<_> = page
                    .messages
                    .into_iter()
                    .map(|item| {
                        let message = item.message;
                        let created = another_core::parse_ts(&message.created_at).unwrap_or(now);
                        MailLine {
                            id: message.message_id,
                            from: preview(&message.from, 120),
                            age_seconds: now.saturating_sub(created).max(0) / 1000,
                            subject: preview(&message.subject, 120),
                            preview: preview(&message.body, 120),
                        }
                    })
                    .collect();
                if cli.json {
                    write_stdout_line(
                        &serde_json::json!({
                            "messages": messages,
                            "next_cursor": page.next_cursor,
                            "has_more": page.has_more,
                        })
                        .to_string(),
                    )?;
                } else {
                    for item in &messages {
                        write_stdout_line(&format!(
                            "{} {} {}s {} | {}",
                            item.id, item.from, item.age_seconds, item.subject, item.preview
                        ))?;
                    }
                    if let Some(cursor) = page.next_cursor {
                        write_stdout_line(&format!("next_cursor: {cursor}"))?;
                    }
                }
                return Ok(Some(ExitCode::SUCCESS));
            }
            let page = if *new {
                store.take_actor_cli_mail(&proof, limit)?
            } else {
                store.actor_inbox(
                    &proof,
                    InboxQuery {
                        limit,
                        unread_only: *unread,
                        urgent_only: *urgent,
                    },
                )?
            };
            let now = store.now();
            let messages: Vec<_> = page
                .messages
                .into_iter()
                .map(|item| {
                    let message = item.message;
                    let created = another_core::parse_ts(&message.created_at).unwrap_or(now);
                    MailLine {
                        id: message.message_id,
                        from: preview(&message.from, 120),
                        age_seconds: now.saturating_sub(created).max(0) / 1000,
                        subject: preview(&message.subject, 120),
                        preview: preview(&message.body, 120),
                    }
                })
                .collect();
            if cli.json {
                write_stdout_line(&serde_json::json!({"messages": messages}).to_string())?;
            } else {
                for item in messages {
                    write_stdout_line(&format!(
                        "{} {} {}s {} | {}",
                        item.id, item.from, item.age_seconds, item.subject, item.preview
                    ))?;
                }
            }
            return Ok(Some(ExitCode::SUCCESS));
        }
        Command::Ask {
            recipient,
            subject,
            body,
            wait,
        } => {
            let sent = apply(CompatibilityAction::Send {
                to: vec![recipient.clone()],
                subject: subject.clone(),
                body: body_arg(body.clone())?,
                create_request: false,
                due_in_seconds: None,
            })?;
            let question_id = sent["message_id"]
                .as_str()
                .context("send returned no message_id")?
                .to_string();
            let thread_id = sent["thread_id"]
                .as_str()
                .unwrap_or(&question_id)
                .to_string();
            let wait_secs = (*wait).min(another_core::MAX_WAIT_SECONDS);
            let deadline = std::time::Instant::now() + Duration::from_secs(wait_secs);
            let reply = loop {
                if let Some(msg) =
                    store.actor_thread_reply_after(&proof, &thread_id, &question_id)?
                {
                    break Some(msg);
                }
                if std::time::Instant::now() >= deadline {
                    break None;
                }
                let step = deadline
                    .saturating_duration_since(std::time::Instant::now())
                    .min(Duration::from_millis(250));
                std::thread::sleep(step);
            };
            match reply {
                Some(msg) => {
                    if cli.json {
                        write_stdout_line(
                            &serde_json::json!({
                                "question_id": question_id,
                                "thread_id": thread_id,
                                "reply": msg,
                            })
                            .to_string(),
                        )?;
                    } else {
                        write_stdout_line(&format!(
                            "{} {} {} | {}",
                            msg.message_id,
                            preview(&msg.from, 120),
                            preview(&msg.subject, 120),
                            preview(&msg.body, 500)
                        ))?;
                    }
                    return Ok(Some(ExitCode::SUCCESS));
                }
                None => {
                    if cli.json {
                        write_stdout_line(
                            &serde_json::json!({
                                "error": {
                                    "code": "ASK_TIMEOUT",
                                    "message": format!("no reply received within {wait_secs}s"),
                                    "question_id": question_id,
                                    "thread_id": thread_id,
                                }
                            })
                            .to_string(),
                        )?;
                    } else {
                        eprintln!(
                            "another: ASK_TIMEOUT: no reply within {wait_secs}s (question {question_id}, thread {thread_id})"
                        );
                    }
                    return Ok(Some(ExitCode::from(EXIT_TIMEOUT)));
                }
            }
        }
        Command::Send {
            recipient,
            title,
            text,
            to,
            subject,
            body,
            cc,
            template,
            thread,
            importance,
            ack,
            request,
            due,
            ..
        } => {
            anyhow::ensure!(
                cc.is_empty()
                    && template.is_none()
                    && thread.is_none()
                    && importance == "normal"
                    && !ack,
                "use send <agent> <subject> [body]"
            );
            let to = match recipient {
                Some(recipient) if to.is_empty() => vec![recipient.clone()],
                None if !to.is_empty() => to.clone(),
                _ => anyhow::bail!("use send <agent> <subject> [body]"),
            };
            let subject = title
                .as_ref()
                .or(subject.as_ref())
                .context("send needs a subject")?;
            apply(CompatibilityAction::Send {
                to,
                subject: subject.clone(),
                body: body_arg(text.as_ref().unwrap_or(body).clone())?,
                create_request: *request || due.is_some(),
                due_in_seconds: *due,
            })?
        }
        Command::Reply {
            message_id,
            body,
            text,
            all,
            importance,
            ack,
            ..
        } => {
            anyhow::ensure!(
                !all && importance.is_none() && !ack,
                "use reply <id> <text>"
            );
            let body = text
                .as_ref()
                .or(body.as_ref())
                .context("reply needs a body")?;
            apply(CompatibilityAction::Reply {
                message_id: message_id.clone(),
                body: body_arg(body.clone())?,
            })?
        }
        Command::Ack {
            message_ids,
            mark_read_only,
            ..
        } => {
            anyhow::ensure!(message_ids.len() == 1 && !mark_read_only, "use ack <id>");
            apply(CompatibilityAction::Acknowledge {
                message_id: message_ids[0].clone(),
            })?
        }
        Command::Hold {
            command: None,
            paths,
        } => {
            anyhow::ensure!(!paths.is_empty(), "use hold <paths>");
            let cwd = std::env::current_dir()?;
            let project = if let Some(root) = another_core::git_root(&cwd, true) {
                crate::cli::project_dir(&store, &root)?
            } else {
                let directory = crate::cli::project_dir(&store, &cwd)?;
                store
                    .project_containing(&directory)?
                    .map_or(directory, |project| project.abs_path)
            };
            let project_root = another_core::resolve_existing(Path::new(&project));
            let paths = paths
                .iter()
                .map(|path| {
                    let target = another_core::resolve_existing(&cwd.join(path));
                    let relative = target
                        .strip_prefix(&project_root)
                        .with_context(|| format!("path {path:?} is outside the project"))?;
                    let relative = relative.to_str().context("hold paths must be UTF-8")?;
                    Ok(another_core::glob_literal(relative))
                })
                .collect::<Result<Vec<_>>>()?;
            apply(CompatibilityAction::Hold {
                paths,
                project,
                ttl_seconds: None,
            })?
        }
        Command::Hold {
            command: Some(HoldCmd::Release {
                project, targets, ..
            }),
            ..
        } => {
            let cwd = std::env::current_dir()?;
            let base = match project {
                Some(project) if crate::cli::looks_like_path(project) => cwd.join(project),
                Some(slug) => store.project(slug)?.abs_path.into(),
                None => cwd,
            };
            apply(CompatibilityAction::ReleaseHoldPaths {
                base,
                paths: targets.clone(),
            })?
        }
        Command::Heartbeat { .. } => {
            if store.is_joined_actor(&proof.actor_id)? {
                store.actor_heartbeat(&proof)?;
            } else {
                store.actor_activity(&proof)?;
            }
            return Ok(Some(ExitCode::SUCCESS));
        }
        _ => unreachable!("filtered above"),
    };
    let conflict = result["conflicts"]
        .as_array()
        .is_some_and(|items| !items.is_empty());
    if cli.json || conflict {
        write_stdout_line(&result.to_string())?;
    } else if let Some(id) = result["message_id"].as_str() {
        write_stdout_line(id)?;
    } else if let Some(ids) = result["released"].as_array() {
        if let Some(notes) = result["notes"].as_array() {
            for note in notes.iter().filter_map(Value::as_str) {
                eprintln!("another: {}", terminal_safe(note));
            }
        }
        write_stdout_line(&format!("{} released", ids.len()))?;
    } else if let Some(holds) = result["granted"].as_array() {
        write_stdout_line(&format!("{} held", holds.len()))?;
    } else if let Some(ids) = result["updated"].as_array() {
        write_stdout_line(&format!("{} acknowledged", ids.len()))?;
    } else {
        write_stdout_line("ok")?;
    }
    Ok(Some(if conflict {
        ExitCode::from(EXIT_CONFLICT)
    } else {
        ExitCode::SUCCESS
    }))
}

fn call(store: &Store, operation: AgentOperation) -> Result<Value> {
    Ok(store.agent_contract(AgentEnvelope {
        major: 1,
        minor: 0,
        request_id: another_core::crypto::request_nonce()?,
        required_features: Vec::new(),
        operation,
    })?)
}

#[derive(Serialize)]
struct MailLine {
    id: String,
    from: String,
    age_seconds: i64,
    subject: String,
    preview: String,
}

fn preview(text: &str, limit: usize) -> String {
    text.chars()
        .take(limit)
        .map(|c| {
            if another_core::is_unsafe_text_char(c) || c.is_whitespace() {
                ' '
            } else {
                c
            }
        })
        .collect()
}

#[cfg(unix)]
fn native_proof(home: &Path) -> Option<ActorProof> {
    use another_core::RegisteredActor;

    let mut matches = [
        ("claude", "CLAUDE_CODE_SESSION_ID"),
        ("codex", "CODEX_THREAD_ID"),
        ("grok", "GROK_SESSION_ID"),
        ("agy", "ANTIGRAVITY_CONVERSATION_ID"),
    ]
    .into_iter()
    .filter_map(|(client, variable)| {
        let id = std::env::var(variable).ok()?;
        if id.is_empty() || id.len() > 512 {
            return None;
        }
        let key = serde_json::to_string(&(client, id, None::<String>)).ok()?;
        let path = home.join("adapters/v1").join(client).join(format!(
            "{}.json",
            another_core::crypto::sha256_hex(key.as_bytes()),
        ));
        let registered: RegisteredActor =
            crate::adapter_stdio::read_private_actor_file(&path, 8192).ok()?;
        (registered.actor.native_key == key && registered.actor.parent_actor_id.is_none())
            .then_some(registered.proof)
    });
    let proof = matches.next()?;
    matches.next().is_none().then_some(proof)
}

#[cfg(unix)]
fn native_credential(home: &Path, path: &Path) -> Option<ActorProof> {
    let adapter_root = home.join("adapters/v1").canonicalize().ok()?;
    let directory = path.parent()?.canonicalize().ok()?;
    let client = directory.strip_prefix(&adapter_root).ok()?.to_str()?;
    if !matches!(client, "claude" | "codex" | "grok" | "agy" | "cursor") {
        return None;
    }
    let record: another_core::RegisteredActor =
        crate::adapter_stdio::read_private_actor_file(path, 8192).ok()?;
    let digest = another_core::crypto::sha256_hex(record.actor.native_key.as_bytes());
    (path.file_name()?.to_str()? == format!("{digest}.json")).then_some(record.proof)
}

#[cfg(not(unix))]
fn native_credential(_home: &Path, _path: &Path) -> Option<ActorProof> {
    None
}

#[cfg(not(unix))]
fn native_proof(_home: &Path) -> Option<ActorProof> {
    None
}
