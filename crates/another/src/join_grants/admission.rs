use super::{directory, read_private, validate, write_private, Ticket, REFUSED};
use another_core::{crypto, AgentOperation, ParticipantProof, Store};
use anyhow::{bail, ensure, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Request {
    pub name: String,
    pub kind: String,
    pub created_at: i64,
    digest: String,
}

fn dir(store: &Store) -> Result<PathBuf> {
    directory(
        store
            .db_path()
            .and_then(Path::parent)
            .context("missing Another home")?,
    )
}

fn actor_path(store: &Store, id: &str) -> Result<PathBuf> {
    ensure!(
        id.len() == 26
            && id
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit()),
        "invalid actor ID"
    );
    Ok(dir(store)?.join(format!("{id}.actor")))
}

pub fn approve_actor(store: &Store, id: &str) -> Result<()> {
    let path = actor_path(store, id)?;
    write_private(&path, &(store.node_id(), id))
}

pub(super) fn approved(store: &Store, id: &str) -> bool {
    actor_path(store, id)
        .and_then(|path| read_private::<(String, String)>(&path))
        .is_ok_and(|(node, actor)| node == store.node_id() && actor == id)
}

pub(crate) fn require(store: &Store, id: &str) -> Result<()> {
    ensure!(approved(store, id), "NO_ACTOR: approval required or revoked. Ask the owner to review another join grants and run another join approve ACTOR_ID --owner");
    Ok(())
}

pub(crate) fn clear_actor_approval(store: &Store, id: &str) -> Result<bool> {
    match fs::remove_file(actor_path(store, id)?) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn revoke_actor(store: &Store, id: &str) -> Result<()> {
    ensure!(clear_actor_approval(store, id)?, "no such approved actor");
    Ok(())
}

// A CLI request gets a fresh private receipt. Native and custom integrations
// can reproduce their receipt only with the same private participant and key.
pub(super) fn request(
    store: &Store,
    name: &str,
    binding: Option<(&ParticipantProof, &str)>,
) -> Result<()> {
    validate(name)?;
    let dir = dir(store)?;
    let (ticket, retry, kind) = if let Some((participant, key)) = binding {
        let input = serde_json::to_vec(&(
            "another.join/1",
            store.node_id(),
            &participant.participant_id,
            key,
            name,
        ))?;
        let secret = crypto::hmac_sha256_hex(participant.secret.as_bytes(), &input);
        let id = crypto::sha256_hex(secret.as_bytes())[..32].to_owned();
        (
            Ticket { id, secret },
            "Retry from this same session.".to_owned(),
            "binding",
        )
    } else {
        let ticket = Ticket {
            id: crypto::request_nonce()?,
            secret: crypto::random_hex(32)?,
        };
        let path = dir
            .canonicalize()?
            .join(format!("{}.receipt", crypto::request_nonce()?));
        write_private(&path, &ticket)?;
        (
            ticket,
            format!(
                "Retry with ANOTHER_JOIN_GRANT_FILE set to {}",
                path.display()
            ),
            "local",
        )
    };
    let id = &ticket.id;
    if dir.join(format!("{id}.accepted")).try_exists()? {
        return redeem(store, name, &ticket, kind);
    }
    let path = dir.join(format!("{id}.request"));
    if !path.try_exists()? {
        write_private(
            &path,
            &Request {
                name: name.into(),
                kind: kind.into(),
                created_at: another_core::now_ms(),
                digest: crypto::sha256_hex(ticket.secret.as_bytes()),
            },
        )?;
    }
    bail!(
        "Pending join grant {id}. Ask the owner to run another join approve {id} --owner. {retry}"
    )
}

pub(super) fn redeem(store: &Store, name: &str, ticket: &Ticket, kind: &str) -> Result<()> {
    let path = dir(store)?.join(format!("{}.accepted", ticket.id));
    let request: Request = read_private(&path)?;
    ensure!(
        request.name == name
            && request.kind == kind
            && crypto::secrets_eq(
                &request.digest,
                &crypto::sha256_hex(ticket.secret.as_bytes())
            ),
        "{REFUSED}"
    );
    fs::remove_file(path)?;
    Ok(())
}

pub(crate) fn registration(
    store: &Store,
    participant: &ParticipantProof,
    key: &str,
    name: &str,
    file: Option<&Path>,
) -> Result<bool> {
    if store.has_native_actor(participant, key)? {
        let bound = store.resolve_registered_actor(participant, key)?;
        require(store, &bound.actor.actor_id)?;
        return Ok(false);
    }
    let file = match file {
        Some(path)
            if !path.try_exists()?
                && store
                    .contract_actors()?
                    .into_iter()
                    .any(|actor| actor.participant_id == participant.participant_id) =>
        {
            None
        }
        other => other,
    };
    if file.is_some() {
        super::consume(store, name, file)?;
    } else {
        request(store, name, Some((participant, key)))?;
    }
    Ok(true)
}

pub(crate) fn contract(store: &Store, op: &AgentOperation) -> Result<bool> {
    use AgentOperation::*;
    match op {
        Register {
            participant,
            native_key,
            label,
            parent,
        } => {
            if let Some(proof) = parent {
                require(store, &proof.actor_id)?;
            }
            return registration(
                store,
                participant,
                native_key,
                label,
                super::env_file().as_deref(),
            );
        }
        Resolve {
            participant,
            native_key,
        } => {
            let actor = store.resolve_registered_actor(participant, native_key)?;
            require(store, &actor.actor.actor_id)?;
        }
        Resume { actor, parent } => {
            require(store, &actor.actor_id)?;
            if let Some(proof) = parent {
                require(store, &proof.actor_id)?;
            }
        }
        Inbox { actor }
        | Check { actor, .. }
        | CheckEdit { actor, .. }
        | Compatibility { actor, .. }
        | Checkout { actor, .. }
        | Renew { actor, .. }
        | Release { actor, .. }
        | EditBegin { actor, .. }
        | EditComplete { actor, .. }
        | Activity { actor }
        | Heartbeat { actor }
        | SetStatus { actor, .. }
        | SetAwayAfter { actor, .. }
        | SetWork { actor, .. }
        | Progress { actor }
        | SessionEnd { actor } => require(store, &actor.actor_id)?,
        Status => {}
    }
    Ok(false)
}
