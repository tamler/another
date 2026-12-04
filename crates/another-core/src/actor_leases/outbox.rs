use super::*;

/// Inputs from a successful native submit Write. The hook has already hashed
/// the bounded draft bytes and parsed the subject and body from that same read.
pub struct OutboxSubmission<'a> {
    pub grant_id: &'a str,
    pub native_call: &'a str,
    pub admission_id: &'a str,
    pub submit_path: &'a str,
    pub draft_id: &'a str,
    pub digest: &'a str,
    pub subject: &'a str,
    pub body: &'a str,
}

fn inactive() -> Error {
    Error::Forbidden("outbox permission is absent, revoked or outside its live actor epochs".into())
}

fn recipient(conn: &Connection, actor: &ActorView, grant: &str) -> Result<String> {
    conn.query_row(
        "SELECT r.actor_id FROM native_outbox_grants g
         JOIN contract_actors r ON r.actor_id = g.recipient_id
         JOIN session_scopes s ON s.scope_id = r.session_scope_id
         WHERE g.grant_id = ?1 AND g.sender_id = ?2 AND g.sender_epoch = ?3
           AND r.retired_at IS NULL AND s.closed_at IS NULL AND g.recipient_epoch = s.epoch",
        params![grant, actor.actor_id, actor.session_epoch],
        |r| r.get(0),
    )
    .optional()?
    .ok_or_else(inactive)
}

impl Store {
    /// Operator-only setup. Both addresses must exactly match live contract actors.
    /// Prepare the private directory before committing the grant. The callback
    /// runs under the write transaction and must not reenter this store.
    pub fn allow_native_outbox(
        &self,
        from: &str,
        to: &str,
        prepare: impl FnOnce(&str) -> Result<()>,
    ) -> Result<String> {
        self.write(|tx| {
            let endpoint = |name: &str| -> Result<(String, i64)> {
                tx.query_row(
                    "SELECT a.actor_id, s.epoch FROM contract_actors a
                     JOIN session_scopes s ON s.scope_id = a.session_scope_id
                     WHERE a.name = ?1 AND a.retired_at IS NULL AND s.closed_at IS NULL",
                    [name], |r| Ok((r.get(0)?, r.get(1)?)),
                ).optional()?.ok_or_else(|| Error::Invalid("outbox requires exact live actor addresses".into()))
            };
            let (sender, sender_epoch) = endpoint(from)?;
            let (target, target_epoch) = endpoint(to)?;
            let existing: Option<String> = tx.query_row(
                "SELECT grant_id FROM native_outbox_grants WHERE sender_id=?1 AND sender_epoch=?2
                 AND recipient_id=?3 AND recipient_epoch=?4",
                params![sender, sender_epoch, target, target_epoch], |r| r.get(0),
            ).optional()?;
            if let Some(grant) = existing {
                prepare(&grant)?;
                return Ok(grant);
            }
            let grant = request_nonce()?;
            prepare(&grant)?;
            tx.execute("INSERT INTO native_outbox_grants
                (grant_id,sender_id,sender_epoch,recipient_id,recipient_epoch) VALUES (?1,?2,?3,?4,?5)",
                params![grant,sender,sender_epoch,target,target_epoch])?;
            Ok(grant)
        })
    }

    /// Serializes revocation with sends on this store.
    pub fn revoke_native_outbox(&self, grant: &str) -> Result<bool> {
        self.write(|tx| {
            Ok(tx.execute(
                "DELETE FROM native_outbox_grants WHERE grant_id=?1",
                [grant],
            )? == 1)
        })
    }

    pub fn check_native_outbox(&self, proof: &ActorProof, grant: &str) -> Result<()> {
        self.read(|conn| {
            let actor = check_actor(conn, proof, self.now(), true)?;
            recipient(conn, &actor, grant).map(|_| ())
        })
    }

    /// Check the live permission, authenticated completion and exact file
    /// generation, then commit the mail and both replay receipts together.
    pub fn submit_native_outbox(
        &self,
        proof: &ActorProof,
        input: OutboxSubmission<'_>,
    ) -> Result<String> {
        self.write(|tx| {
            let actor = check_actor(tx, proof, tx.now, true)?;
            let to = recipient(tx, &actor, input.grant_id)?;
            let result: Option<String> = tx.query_row(
                "SELECT result FROM actor_operations WHERE actor_id=?1 AND session_epoch=?2 AND call_id=?3",
                params![actor.actor_id,actor.session_epoch,input.admission_id], |r| r.get(0),
            ).optional()?.flatten();
            let receipt: EditReceipt = serde_json::from_str(&result.ok_or_else(inactive)?)?;
            let [reference] = receipt.targets.as_slice() else {return Err(inactive())};
            let lease = owned_live(tx, &actor, reference)?;
            if receipt.outcome != Some(EditOutcome::Success) || !lease.matches_file(input.submit_path)? {
                return Err(inactive());
            }
            let hash = fingerprint("outbox-send", &(input.grant_id, &to, input.draft_id, input.digest, input.subject, input.body))?;
            let call_key = format!("outbox-call/{}", sha256_hex(input.native_call.as_bytes()));
            let call_hash = fingerprint("outbox-call", &(&hash,input.admission_id))?;
            if let Some(id) = replay(tx, &actor, &call_key, &call_hash)? {
                return Ok(id);
            }
            let logical_key = format!("outbox-draft/{}", input.draft_id);
            let id = match replay::<String>(tx, &actor, &logical_key, &hash)? {
                Some(id) => id,
                None => {
                    let message = crate::mail::send_by_id_tx(tx, &actor.actor_id, &to, &crate::SendMessage {
                        subject:input.subject.to_owned(), body:input.body.to_owned(), ..Default::default()
                    }, true)?;
                    save(tx, &actor, &logical_key, &hash, &message.message_id)?;
                    message.message_id
                }
            };
            save(tx, &actor, &call_key, &call_hash, &id)?;
            Ok(id)
        })
    }
}
