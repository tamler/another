//! Reference native adapters. Private participant authority stays in Another's home;
//! native names and payload ids are correlation, never a replacement for that grant.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use another_core::{
    map_native_actor, EditOutcome, NativeProfile, ParticipantProof, RegisteredActor, Store,
};
use anyhow::{bail, Context, Result};
#[cfg(unix)]
use clap::Parser;
use serde_json::{json, Value};

use crate::hooks::{Client, HookEnv, HookEvent, HookInput};
use crate::mail_delivery::{self, Moment};

fn profile(client: Client) -> NativeProfile {
    match client {
        Client::Claude => NativeProfile::Claude21330,
        Client::Codex => NativeProfile::Codex0171,
        Client::Grok => NativeProfile::Grok1092,
        Client::Cursor => NativeProfile::Cursor20261122,
        Client::Agy => NativeProfile::Agy,
    }
}

fn private_dir(path: &Path) -> Result<()> {
    if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) {
        bail!("private adapter directory must not be a symlink");
    }
    fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

pub(crate) fn enroll(store: &Store, home: &Path) -> Result<Value> {
    let instance = home
        .join("adapters/v1/custom")
        .join(another_core::crypto::request_nonce()?);
    private_dir(&instance)?;
    let path = instance.join("participant.json");
    let grant = participant(store, &path)?;
    Ok(
        json!({"contract":"another.agent/1", "participant_id":grant.participant_id, "private_grant_path":path}),
    )
}

/// Privacy check: on Unix a grant readable or writable by group or others is refused.
/// On Windows there is no mode bit to check and Another adds no ACL code: the grant
/// inherits the ACL of the Another home, which under the default per-user profile
/// (`%USERPROFILE%\.another`) only that user and administrators can read. A home
/// placed in a shared folder (`ANOTHER_HOME`) is not protected; that is a stated limit.
fn read_participant(path: &Path) -> Result<Option<ParticipantProof>> {
    let meta = match fs::symlink_metadata(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        result => result?,
    };
    if !meta.is_file() {
        bail!("private adapter grant must be a regular file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o077 != 0 {
            bail!("private adapter grant is not private");
        }
    }
    let proof = serde_json::from_slice(&fs::read(path)?)
        .map_err(|_| anyhow::anyhow!("invalid private adapter grant"))?;
    Ok(Some(proof))
}

/// Create once. A concurrent reader of an unfinished write refuses the event and can
/// retry on a later hook without inventing a second identity or overwriting proof.
fn participant(store: &Store, path: &Path) -> Result<ParticipantProof> {
    if let Some(proof) = read_participant(path)? {
        return Ok(proof);
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(mut file) => {
            let proof = match store.enroll_participant() {
                Ok(proof) => proof,
                Err(error) => {
                    drop(file);
                    let _ = fs::remove_file(path);
                    return Err(error.into());
                }
            };
            file.write_all(&serde_json::to_vec(&proof)?)?;
            file.sync_all()?;
            Ok(proof)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            read_participant(path)?.context("private adapter grant is not ready")
        }
        Err(e) => Err(e.into()),
    }
}

fn binding_key(client: Client, root: &str, child: Option<&str>) -> String {
    // Native ids can contain delimiters; encoding the tuple prevents aliasing.
    serde_json::to_string(&(client.as_str(), root, child)).expect("string tuple")
}

fn retain_actor(
    instance: &Path,
    key: &str,
    registered: RegisteredActor,
) -> Result<RegisteredActor> {
    let path = instance.join(format!(
        "{}.json",
        another_core::crypto::sha256_hex(key.as_bytes())
    ));
    if let Ok(meta) = fs::symlink_metadata(&path) {
        if !meta.is_file() || meta.file_type().is_symlink() {
            bail!("private native actor record must be a regular file");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if meta.permissions().mode() & 0o077 != 0 {
                bail!("private native actor record is not private");
            }
        }
    }
    if path.is_file() {
        // A callback without an epoch cannot borrow a newer run's proof.
        return serde_json::from_slice(&fs::read(path)?)
            .map_err(|_| anyhow::anyhow!("invalid private native actor record"));
    }
    if registered.actor.session_epoch != 1 {
        bail!("NO_CALL_CONTEXT: a native callback cannot infer a resumed epoch without private carriage");
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(&path) {
        Ok(mut file) => {
            file.write_all(&serde_json::to_vec(&registered)?)?;
            file.sync_all()?;
            Ok(registered)
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            serde_json::from_slice(&fs::read(path)?)
                .map_err(|_| anyhow::anyhow!("native actor record is not ready"))
        }
        Err(e) => Err(e.into()),
    }
}

/// The event's actor, and the edit outcome its native payload reports. Both come from
/// one mapping that used the adapter's retained parent binding, so a child's
/// completion is never re-mapped without it.
fn actor(
    store: &Store,
    env: &HookEnv,
    client: Client,
    event: HookEvent,
    input: &HookInput,
) -> Result<(RegisteredActor, Option<EditOutcome>)> {
    let instance = env.another_home.join("adapters/v1").join(client.as_str());
    private_dir(&instance)?;
    let native_session = input
        .session_id
        .as_deref()
        .context("NO_ACTOR: no native session")?;
    let parent_path = instance.join(format!(
        "parent-{}.json",
        another_core::crypto::sha256_hex(native_session.as_bytes())
    ));
    let known_parent: Option<String> = if event == HookEvent::ChildStart && client == Client::Grok {
        Some(native_session.into())
    } else if parent_path.is_file() {
        Some(
            serde_json::from_slice(&fs::read(&parent_path)?)
                .map_err(|_| anyhow::anyhow!("invalid private child binding"))?,
        )
    } else {
        None
    };
    let binding = map_native_actor(profile(client), &input.raw, known_parent.as_deref())?;
    if client == Client::Agy && binding.root_session != native_session {
        bail!("NO_ACTOR: native identity is contradictory");
    }
    if event == HookEvent::ChildStart && binding.child_id.is_none() {
        bail!("NO_ACTOR: dependent start has no child discriminator");
    }
    let grant_path = instance.join("participant.json");
    // Late callbacks must not enroll a new participant.
    let participant = if matches!(
        event,
        HookEvent::Idle | HookEvent::PostTool | HookEvent::SessionEnd
    ) {
        read_participant(&grant_path)?
            .context("NO_ACTOR: native event has no private adapter registration")?
    } else {
        participant(store, &grant_path)?
    };
    let root_key = binding_key(client, &binding.root_session, None);
    if event == HookEvent::Idle || (event == HookEvent::SessionEnd && client == Client::Agy) {
        let key = binding_key(client, &binding.root_session, binding.child_id.as_deref());
        let registered = store.resolve_registered_actor(&participant, &key)?;
        return Ok((retain_actor(&instance, &key, registered)?, binding.outcome));
    }
    if (matches!(event, HookEvent::PostTool | HookEvent::SessionEnd)
        || (client == Client::Grok && event == HookEvent::PreEdit))
        && !store.has_native_actor(&participant, &root_key)?
    {
        bail!("NO_ACTOR: native event has no registered root");
    }
    let new_root = crate::join_grants::registration(
        store,
        &participant,
        &root_key,
        client.as_str(),
        env.join_grant_file.as_deref(),
    )?;
    let root = retain_actor(
        &instance,
        &root_key,
        store.register_actor(&participant, &root_key, client.as_str(), None)?,
    )?;
    if new_root {
        crate::join_grants::approve_actor(store, &root.actor.actor_id)?;
    }
    let outcome = binding.outcome;
    let Some(child) = binding.child_id.as_deref() else {
        return Ok((root, outcome));
    };
    let child_key = binding_key(client, &binding.root_session, Some(child));
    if matches!(event, HookEvent::PostTool | HookEvent::SessionEnd) {
        // Resolve retained proof even after the parent closed, without reopening it.
        let child = retain_actor(
            &instance,
            &child_key,
            store.resolve_registered_actor(&participant, &child_key)?,
        )?;
        return Ok((child, outcome));
    }
    let label = format!(
        "child-{}",
        &another_core::crypto::sha256_hex(child.as_bytes())[..12]
    );
    let new_child = crate::join_grants::registration(
        store,
        &participant,
        &child_key,
        &label,
        env.join_grant_file.as_deref(),
    )?;
    let registered = store.register_actor(&participant, &child_key, &label, Some(&root.proof))?;
    if new_child {
        crate::join_grants::approve_actor(store, &registered.actor.actor_id)?;
    }
    let registered = retain_actor(&instance, &child_key, registered)?;
    remember_parent(&instance, child, &binding.root_session)?;
    Ok((registered, outcome))
}

fn remember_parent(instance: &Path, child: &str, parent: &str) -> Result<()> {
    let path = instance.join(format!(
        "parent-{}.json",
        another_core::crypto::sha256_hex(child.as_bytes())
    ));
    if path.is_file() {
        let existing: String = serde_json::from_slice(&fs::read(&path)?)
            .map_err(|_| anyhow::anyhow!("invalid private child binding"))?;
        if existing != parent {
            bail!("native child has contradictory parent binding");
        }
        return Ok(());
    }
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    file.write_all(&serde_json::to_vec(parent)?)?;
    file.sync_all()?;
    Ok(())
}

pub fn deny(client: Client, reason: &str) -> String {
    if client == Client::Cursor {
        json!({"permission":"deny", "user_message":reason, "agent_message":reason}).to_string()
    } else {
        json!({"hookSpecificOutput":{"hookEventName":"PreToolUse", "permissionDecision":"deny", "permissionDecisionReason":reason}}).to_string()
    }
}

/// Write tools whose every target is one of the fields `HookInput::edit_paths` reads:
/// a single file path (Claude, Grok, Cursor edit tools) or the file headers of an
/// `apply_patch` patch (Codex).
fn known_write_tool(tool: &str) -> bool {
    matches!(
        tool,
        "Edit"
            | "Write"
            | "MultiEdit"
            | "NotebookEdit"
            | "apply_patch"
            | "search_replace"
            | "StrReplace"
            | "EditNotebook"
    )
}

fn shell(tool: &str) -> bool {
    matches!(
        tool,
        "Bash"
            | "Shell"
            | "exec_command"
            | "run_terminal_command"
            | "shell_command"
            | "functions.exec"
            | "functions.exec_command"
            | "mcp__exec_command"
    )
}

/// Parse only standalone literal words. Do not hand shell syntax to a shell parser:
/// quoting is supported for paths and message bodies, while expansion is always refused.
#[cfg(unix)]
fn literal_shell_words(mut command: &str) -> Option<Vec<&str>> {
    let space = |c| matches!(c, ' ' | '\t');
    let mut words = Vec::new();
    loop {
        command = command.trim_start_matches(space);
        let Some(first) = command.chars().next() else {
            return Some(words);
        };
        let (word, rest) = if matches!(first, '\'' | '"') {
            command[1..].split_once(first)?
        } else {
            let end = command.find(space).unwrap_or(command.len());
            let (word, rest) = command.split_at(end);
            if !word
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_./:@%+=,-".contains(&b))
            {
                return None;
            }
            (word, rest)
        };
        if !rest.is_empty() && !rest.starts_with(space) {
            return None;
        }
        if word.chars().any(|c| {
            c.is_control() || matches!(c, '$' | '`' | '\\' | ';' | '&' | '|' | '<' | '>' | '!')
        }) {
            return None;
        }
        words.push(word);
        command = rest;
    }
}

#[cfg(unix)]
fn direct_agent_cli(input: &HookInput, env: &HookEnv) -> bool {
    let Some(tool_input) = input.tool_input.as_ref() else {
        return false;
    };
    if ["shell", "env", "environment"]
        .iter()
        .any(|key| !tool_input[*key].is_null())
        || ["cmd", "script", "args", "argv"]
            .iter()
            .any(|key| tool_input.get(*key).is_some())
    {
        return false;
    }
    let Some(words) = tool_input["command"].as_str().and_then(literal_shell_words) else {
        return false;
    };
    let [program, ..] = words.as_slice() else {
        return false;
    };
    let path = Path::new(program);
    let exe = &env.exe;
    // A shell's startup can change PATH or define aliases and functions that the
    // hook cannot inspect. Require the actual executable path in the tool call.
    let exact = path.is_absolute()
        && (path == exe || path.file_name().is_some_and(|name| name == "another"))
        && path
            .canonicalize()
            .is_ok_and(|path| exe.canonicalize().is_ok_and(|exe| path == exe));
    if !exact {
        return false;
    }
    let Ok(cli) = crate::cli::Cli::try_parse_from(words) else {
        return false;
    };
    let home_matches = cli.home.as_ref().is_none_or(|home| {
        home.is_absolute()
            && home.canonicalize().is_ok_and(|home| {
                env.another_home
                    .canonicalize()
                    .is_ok_and(|active| home == active)
            })
    });
    home_matches
        && !cli.unguarded_repair
        && !cli.dev_migrate
        && crate::agent_cli::handles(&cli.command)
}

fn tool_context(event: HookEvent, text: String) -> String {
    let name = if event == HookEvent::PreEdit {
        "PreToolUse"
    } else {
        "PostToolUse"
    };
    json!({"hookSpecificOutput":{"hookEventName":name,"additionalContext":text}}).to_string()
}

/// The harness's Stop event: block the stop once for new mail so the agent carries on
/// with it. Never blocks when the harness says a Stop hook already kept it going, so a
/// message can cause at most one continuation (it is also claimed once). Fails open.
fn idle(store: &Store, client: Client, registered: &RegisteredActor, input: &HookInput) -> String {
    let active = ["stop_hook_active", "stopHookActive"]
        .iter()
        .any(|key| input.raw.get(*key).and_then(Value::as_bool) == Some(true));
    if active
        || client == Client::Cursor
        || registered.actor.parent_actor_id.is_some()
        || registered.actor.closed_at.is_some()
    {
        return String::new();
    }
    crate::mail_delivery::take(
        store,
        &registered.proof,
        crate::mail_delivery::Moment::Stop,
        client.as_str(),
    )
    .map(|text| crate::mail_delivery::stop_block(&text))
    .unwrap_or_default()
}

/// No implicit allow decision bypasses the client's own permission prompt.
pub fn event(
    store: &Store,
    env: &HookEnv,
    event: HookEvent,
    client: Client,
    input: &HookInput,
) -> Result<String> {
    if client == Client::Agy && event == HookEvent::PostTool {
        // PostToolUse has no injection envelope. Leave messages for PreInvocation.
        return Ok("{}".into());
    }
    if client == Client::Agy
        && !matches!(
            event,
            HookEvent::SessionStart | HookEvent::Prompt | HookEvent::Idle | HookEvent::SessionEnd
        )
    {
        bail!("unsupported agy hook event");
    }
    let (registered, native_outcome) = actor(store, env, client, event, input)?;
    let proof = &registered.proof;
    crate::join_grants::require(store, &proof.actor_id)?;
    let presence = crate::presence::helper_session_claim();
    if event == HookEvent::SessionEnd {
        store.note_actor_presence(proof, &presence, "hook")?;
        let id = input
            .raw
            .get("event_id")
            .and_then(Value::as_str)
            .unwrap_or("native-session-end");
        if let Some(session) = input.session_id.as_deref() {
            // Outside a pane the session keeps a resume row, marked ended (docs/WAKE.md).
            let _ = store.end_actor_resume_session(proof, session);
        }
        store.end_actor_session(proof, id)?;
        return Ok(if client == Client::Agy {
            "{}".into()
        } else {
            String::new()
        });
    }
    if event == HookEvent::Idle && client != Client::Agy {
        store.note_actor_presence(proof, &presence, "hook")?;
        return Ok(idle(store, client, &registered, input));
    }
    let patch = crate::native_patch::CodexPatch::parse(client, input);
    let inbox = crate::codex_inbox::ReadCall::recognize(
        store,
        &env.another_home,
        proof,
        patch,
        input.call_id.as_deref(),
    )?;
    let outbox =
        crate::native_outbox::WriteCall::recognize(&env.another_home, client, input, patch);
    let outbox_admission = match (&outbox, input.call_id.as_deref()) {
        (Some(write), Some(call)) => Some(write.admission_id(call)?),
        _ => None,
    };
    let mut mail_context = None;
    let mut structured_reply = false;
    if event == HookEvent::PostTool {
        if let Some(call_id) = input.call_id.as_deref() {
            // Finish an admitted edit even if the operator revoked its policy or the
            // request directory disappeared between callbacks. Never disclose mail here.
            let revoked = if inbox.is_none() {
                patch
                    .filter(|p| {
                        Path::new(p.path).starts_with(
                            crate::hooks::resolve_existing(&env.another_home)
                                .join(crate::codex_inbox::DIRECTORY),
                        )
                    })
                    .map(|p| crate::codex_inbox::admission_id(call_id, p))
                    .transpose()?
            } else {
                None
            };
            let mut outcome = native_outcome.unwrap_or(EditOutcome::Unknown);
            if client == Client::Codex
                && outcome == EditOutcome::Success
                && (revoked.is_some()
                    || inbox
                        .as_ref()
                        .is_some_and(|read| !read.confirmed(&input.raw))
                    || outbox
                        .as_ref()
                        .is_some_and(|write| !write.confirmed(call_id, &input.raw)))
            {
                outcome = EditOutcome::Unknown;
            }
            // A read, shell or denied Pre has no admitted operation. It cannot renew.
            let admission = inbox
                .as_ref()
                .map(|r| r.admission.as_str())
                .or(revoked.as_deref())
                .or(outbox_admission.as_deref())
                .unwrap_or(call_id);
            let completed = match store.complete_actor_edit(proof, admission, outcome) {
                Ok(receipt) => Some(receipt).filter(|r| r.outcome == Some(EditOutcome::Success)),
                Err(another_core::Error::Forbidden(_)) => None,
                Err(e) => return Err(e.into()),
            };
            if registered.actor.closed_at.is_none() {
                mail_context = if let Some(read) = &inbox {
                    if completed.is_some() && outcome == EditOutcome::Success {
                        read.post(store, proof)?
                    } else {
                        None
                    }
                } else {
                    match (&outbox, completed, outcome) {
                        (Some(write), Some(receipt), EditOutcome::Success) => {
                            let result = write
                                .post(store, proof, call_id, &receipt, &input.raw)
                                .unwrap_or_else(|_| write.missing_receipt());
                            Some(result.to_string())
                        }
                        (Some(write), _, _) if client == Client::Codex => {
                            Some(write.missing_receipt().to_string())
                        }
                        (_, _, EditOutcome::Success) if client == Client::Claude => {
                            match crate::native_inbox::read(store, &env.another_home, proof, input)?
                            {
                                Some(page) => Some(page),
                                None => crate::native_ready::read(
                                    store,
                                    &env.another_home,
                                    proof,
                                    input,
                                )?,
                            }
                        }
                        _ => None,
                    }
                };
            }
        }
        structured_reply = mail_context.is_some();
        // Ended epochs may record late outcomes, never activity/presence.
        if registered.actor.closed_at.is_some() {
            return Ok(String::new());
        }
    }
    let activity = store.actor_activity_with_presence(proof, Some(&presence))?;
    let setup_event = match (client, event) {
        (Client::Codex, HookEvent::SessionStart) => Some("SessionStart"),
        (Client::Codex, HookEvent::ChildStart) => Some("SubagentStart"),
        (Client::Codex, HookEvent::Prompt) => Some("UserPromptSubmit"),
        _ => None,
    };
    if setup_event.is_some() {
        mail_context = crate::codex_inbox::setup(store, &env.another_home, &registered)
            .unwrap_or_else(|_| Some("Another inbox unavailable. Ask the operator to check the private request directory.".into()));
    }
    let session_callback = matches!(event, HookEvent::SessionStart | HookEvent::Prompt)
        && !(client == Client::Cursor && event == HookEvent::Prompt);
    if session_callback {
        let capture = registered.actor.parent_actor_id.is_none()
            && another_core::alerts::load_subscriptions(&env.another_home).is_ok_and(|subs| {
                subs.iter().any(|sub| {
                    !sub.paused
                        && sub.subscriber == registered.actor.name
                        && sub
                            .channels
                            .contains(&another_core::alerts::AlertChannel::Wake)
                })
            });
        if capture {
            // In a Herdr pane the row is the pane; anywhere else it is a resume row with
            // the evidence of the session's process (headless resume or one notification).
            let place = match std::env::var("HERDR_PANE_ID") {
                Ok(pane) if !pane.trim().is_empty() => ("herdr", pane),
                _ => (
                    crate::transport::resume::NAME,
                    crate::transport::resume::live_target(),
                ),
            };
            if let (Some(session), Some(cwd)) = (input.session_id.as_deref(), input.cwd.as_deref())
            {
                let cwd = another_core::resolve_dir(cwd);
                if let Err(error) = store.stamp_actor_transport_session(
                    proof,
                    session,
                    place.0,
                    &place.1,
                    client.as_str(),
                    &cwd,
                ) {
                    tracing::debug!(%error, "could not bind actor wake target");
                }
            }
        }
    }
    if client == Client::Agy {
        let moment = match event {
            HookEvent::SessionStart => Some(Moment::SessionStart),
            HookEvent::Prompt => Some(Moment::Prompt),
            HookEvent::Idle
                if input.raw["hookEventName"] == "Stop"
                    && input.raw["terminationReason"] == "NO_TOOL_CALL"
                    && (input.raw["error"].is_null() || input.raw["error"] == "")
                    && input.raw["continuationActive"].as_bool() == Some(false) =>
            {
                Some(Moment::Stop)
            }
            _ => None,
        };
        let text = moment
            .filter(|_| {
                registered.actor.parent_actor_id.is_none() && registered.actor.closed_at.is_none()
            })
            .and_then(|moment| mail_delivery::take(store, proof, moment, client.as_str()));
        return Ok(match event {
            HookEvent::Idle => mail_delivery::agy_stop(text.as_deref()),
            _ => text
                .as_deref()
                .map_or_else(|| "{}".into(), mail_delivery::agy_inject),
        });
    }
    if session_callback {
        match store.take_actor_alerts(
            &env.another_home,
            proof,
            &another_core::alerts::AlertChannel::Hook,
        ) {
            Ok(alerts) if !alerts.is_empty() => {
                let notices = alerts
                    .iter()
                    .map(another_core::alerts::native_line)
                    .collect::<Vec<_>>()
                    .join("\n");
                mail_context = Some(match mail_context {
                    Some(context) => format!("{context}\n{notices}"),
                    None => notices,
                });
            }
            Err(error) => tracing::warn!(%error, "could not read hook alerts"),
            _ => {}
        }
    }
    // New mail goes in through the harness's own hook output, in any terminal. A subagent
    // never claims the session's mail, and Cursor's prompt hook can only answer
    // `continue`, so it claims nothing there.
    let moment = match event {
        HookEvent::SessionStart => Some(crate::mail_delivery::Moment::SessionStart),
        HookEvent::Prompt if client != Client::Cursor => Some(crate::mail_delivery::Moment::Prompt),
        HookEvent::PostTool => Some(crate::mail_delivery::Moment::PostTool),
        _ => None,
    };
    // A failed tool call's reply cannot carry the mail with a matching event name, so it
    // claims none: the mail goes out on the next hook. A structured inbox or outbox reply
    // stays as it is.
    let failure_name = |name: &str| matches!(name, "PostToolUseFailure" | "postToolUseFailure");
    let failed = ["hook_event_name", "event", "eventName"]
        .iter()
        .filter_map(|key| input.raw.get(*key).and_then(Value::as_str))
        .any(failure_name)
        || input
            .raw
            .get("postToolUseFailure")
            .is_some_and(|v| !v.is_null() && v != &Value::Bool(false))
        || std::env::var("GROK_HOOK_EVENT").is_ok_and(|name| failure_name(&name));
    if let Some(moment) = moment.filter(|_| {
        registered.actor.parent_actor_id.is_none()
            && registered.actor.closed_at.is_none()
            && !failed
            && !structured_reply
    }) {
        if let Some(mail) = crate::mail_delivery::take(store, proof, moment, client.as_str()) {
            mail_context = Some(match mail_context {
                Some(context) => format!("{context}\n{mail}"),
                None => mail,
            });
        }
    }
    let setup_event = setup_event.filter(|_| mail_context.is_some());
    let mut reminder = match (activity, mail_context) {
        (Some(reminder), Some(mail)) => Some(format!("{reminder}\n{mail}")),
        (reminder, mail) => reminder.or(mail),
    };
    if client == Client::Cursor && event == HookEvent::PostTool {
        if let Some(child) = another_core::cursor_task_child(&input.raw) {
            if let Some(parent) = input.session_id.as_deref() {
                remember_parent(&env.another_home.join("adapters/v1/cursor"), &child, parent)?;
            }
        }
    }
    if event == HookEvent::PreEdit {
        if client == Client::Cursor {
            return Ok(deny(
                client,
                "NO_ACTOR: Cursor is unguarded and has no tested shell-proof route",
            ));
        }
        let tool = input
            .tool_name
            .as_deref()
            .context("NO_CALL_CONTEXT: missing native tool")?;
        if shell(tool) {
            #[cfg(unix)]
            {
                if direct_agent_cli(input, env) {
                    return Ok(reminder
                        .map(|text| tool_context(event, text))
                        .unwrap_or_default());
                }
                if input
                    .tool_input
                    .as_ref()
                    .and_then(|value| value["command"].as_str())
                    .and_then(literal_shell_words)
                    .is_some_and(|words| words.first() == Some(&"another"))
                {
                    return Ok(deny(
                        client,
                        &format!(
                            "NO_CALL_CONTEXT: run one Another agent CLI command with literal arguments using {}",
                            env.exe.display()
                        ),
                    ));
                }
            }
            return Ok(deny(client, "NO_CALL_CONTEXT: guarded shell execution needs an authenticated exact-target call declaration; no native shell carriage is implemented"));
        }
        // Only a tool whose whole write set `edit_paths` is known to parse is admitted
        // from its extracted paths. Any other tool that happens to carry a familiar
        // path key may write elsewhere too, so it is refused, never guessed.
        let paths = if known_write_tool(tool) {
            match input.edit_paths() {
                Ok(paths) => paths,
                Err(reason) => return Ok(deny(client, reason)),
            }
        } else {
            Vec::new()
        };
        if !paths.is_empty() {
            let call_id = input
                .call_id
                .as_deref()
                .context("NO_CALL_CONTEXT: edit has no native call id")?;
            let cwd = input
                .cwd
                .as_ref()
                .context("NO_CALL_CONTEXT: edit has no working directory")?;
            let mut targets = Vec::new();
            for path in paths {
                for target in crate::hooks::edit_targets(&cwd.join(path)) {
                    if target.is_dir() {
                        bail!("exact file targets required");
                    }
                    let target = target.to_string_lossy().into_owned();
                    if !targets.contains(&target) {
                        targets.push(target);
                    }
                }
            }
            if let Some(write) = &outbox {
                write.pre(store, proof)?;
            } else if crate::native_outbox::targets_outbox(&env.another_home, &targets) {
                // Any other writing tool on the outbox, from any client, is refused: only
                // the recognized canonical write is checked against the grant.
                return Ok(deny(
                    client,
                    if client == Client::Codex {
                        "Outbox edits require one canonical Add or whole-line Update of the granted draft or submit file."
                    } else {
                        "Outbox edits require one Write of the whole granted draft or submit file at its exact path."
                    },
                ));
            }
            let admission = if let Some(read) = &inbox {
                read.pre(store, proof, &targets)?;
                read.admission.as_str()
            } else {
                if crate::native_patch::targets_directory(
                    &env.another_home,
                    crate::codex_inbox::DIRECTORY,
                    &targets,
                ) {
                    return Ok(deny(client, "Inbox reads require one canonical whole-line Update to your own request file. For ready work, use the same file and the generation from the current setup."));
                }
                let admission = outbox_admission.as_deref().unwrap_or(call_id);
                store.begin_actor_edit(proof, admission, &targets, None)?;
                admission
            };
            store.check_actor_edit(proof, admission)?;
            match store.sibling_hold_warnings(&proof.actor_id, &targets) {
                Ok(warnings) if !warnings.is_empty() => {
                    let text = warnings
                        .into_iter()
                        .map(|warning| {
                            let quoted = |value| crate::hooks::quoted_to(value, 240);
                            let machine = warning.machine.as_deref().map_or_else(String::new, |name| {
                                format!(" on machine {}", quoted(name))
                            });
                            format!(
                                "warning: {} overlaps an exclusive hold by {} in checkout {}{} (holds are checkout-local; coordinate)",
                                quoted(&warning.path),
                                quoted(&warning.holder),
                                quoted(&warning.checkout),
                                machine,
                            )
                        })
                        .collect::<Vec<_>>()
                        .join("\n");
                    reminder = Some(match reminder {
                        Some(context) => format!("{context}\n{text}"),
                        None => text,
                    });
                }
                Err(error) => tracing::debug!(%error, "could not check holds in other checkouts"),
                _ => {}
            }
        } else if !matches!(
            tool,
            "Read" | "read_file" | "Glob" | "Grep" | "Search" | "list_dir" | "Task" | "Agent"
        ) {
            return Ok(deny(
                client,
                "NO_CALL_CONTEXT: unsupported tool with unknown write targets",
            ));
        }
    }
    Ok(match (client, reminder) {
        (Client::Cursor, _) if event == HookEvent::Prompt => json!({"continue":true}).to_string(),
        (Client::Cursor, Some(text)) => json!({"additional_context":text}).to_string(),
        (_, Some(text)) if setup_event.is_some() => {
            json!({"hookSpecificOutput":{"hookEventName":setup_event,"additionalContext":text}})
                .to_string()
        }
        (_, Some(text)) if event.is_tool_event() => tool_context(event, text),
        (_, Some(text)) => text,
        _ => String::new(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use another_core::Clock;

    #[cfg(unix)]
    #[test]
    fn a_grant_readable_by_others_is_refused() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory(Clock::System).unwrap();
        let path = dir.path().join("participant.json");
        participant(&store, &path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let Err(refused) = participant(&store, &path) else {
            panic!("a group- or world-readable grant was accepted");
        };
        let refused = refused.to_string();
        assert!(refused.contains("not private"), "{refused}");
    }

    /// The stated Windows limit: no mode check exists, so the grant is created once,
    /// read back unchanged and kept inside the Another home whose ACL it inherits.
    #[cfg(windows)]
    #[test]
    fn a_windows_grant_stays_inside_the_home_and_is_reused() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open_in_memory(Clock::System).unwrap();
        let path = dir.path().join("adapters").join("participant.json");
        private_dir(path.parent().unwrap()).unwrap();
        let first = participant(&store, &path).unwrap();
        let again = participant(&store, &path).unwrap();
        assert_eq!(first.participant_id, again.participant_id);
        assert!(path.starts_with(dir.path()));
    }
}
