//! Two deliberate file edits in an operator-authorized, per-pair private directory.
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use another_core::{crypto::sha256_hex, ActorProof, OutboxSubmission, Store};
use anyhow::{bail, ensure, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::hooks::{Client, HookInput};

const ROOT: &str = "native-outbox";
const LIMIT: usize = 16 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Draft {
    id: String,
    subject: String,
    body: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Submit {
    op: String,
    id: String,
    sha256: String,
    attempt: String,
}

fn hex(s: &str, len: usize) -> bool {
    s.len() == len
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn logical_id(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
}

fn draft(bytes: &[u8]) -> Result<Draft> {
    let value: Draft = serde_json::from_slice(bytes).context("invalid outbox draft")?;
    ensure!(
        logical_id(&value.id) && !value.subject.is_empty() && !value.body.is_empty(),
        "invalid outbox draft id, subject or body"
    );
    Ok(value)
}

fn submit(bytes: &[u8]) -> Result<Submit> {
    let value: Submit = serde_json::from_slice(bytes).context("invalid outbox submit request")?;
    ensure!(
        value.op == "send"
            && logical_id(&value.id)
            && logical_id(&value.attempt)
            && hex(&value.sha256, 64),
        "invalid outbox submit request"
    );
    Ok(value)
}

fn private_directory(path: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(meta.is_dir(), "outbox requires a private directory");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or memory preconditions.
        ensure!(
            meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o077 == 0,
            "outbox directory must be private to its owner"
        );
    }
    Ok(())
}

fn make_private(path: &Path) -> Result<()> {
    let builder = fs::DirBuilder::new();
    #[cfg(unix)]
    let builder = {
        use std::os::unix::fs::DirBuilderExt;
        let mut builder = builder;
        builder.mode(0o700);
        builder
    };
    if let Err(error) = builder.create(path) {
        if error.kind() != std::io::ErrorKind::AlreadyExists {
            return Err(error.into());
        }
    }
    private_directory(path)
}

pub(crate) fn allow(store: &Store, home: &Path, from: &str, to: &str) -> Result<Value> {
    ensure!(
        cfg!(unix),
        "native outbox requires Unix private-file checks"
    );
    let home = home.canonicalize()?;
    private_directory(&home)?;
    let root = home.join(ROOT);
    make_private(&root)?;
    let grant = store.allow_native_outbox(from, to, |id| {
        make_private(&root.join(id)).map_err(|e| another_core::Error::Invalid(e.to_string()))
    })?;
    let directory = root.join(&grant);
    Ok(
        json!({"grant_id":grant,"from":from,"to":to,"draft":directory.join("draft.json"),"submit":directory.join("submit.json")}),
    )
}

pub(crate) fn revoke(store: &Store, grant: &str) -> Result<Value> {
    ensure!(hex(grant, 32), "invalid outbox grant ID");
    Ok(json!({"grant_id":grant,"revoked":store.revoke_native_outbox(grant)?}))
}

fn regular(meta: &fs::Metadata) -> Result<()> {
    ensure!(meta.is_file(), "outbox requires regular files");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: geteuid has no arguments or memory preconditions.
        ensure!(
            meta.uid() == unsafe { libc::geteuid() } && meta.nlink() == 1,
            "outbox files must be owned and have exactly one link inside the private directory"
        );
    }
    Ok(())
}

fn read_file(path: &Path) -> Result<Vec<u8>> {
    let mut opts = OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(path)?;
    regular(&file.metadata()?)?;
    let mut bytes = Vec::new();
    file.take(LIMIT as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= LIMIT, "outbox file exceeds 16 KiB");
    Ok(bytes)
}

pub(crate) fn targets_outbox(home: &Path, targets: &[String]) -> bool {
    if !cfg!(unix) {
        return false;
    }
    let root = crate::hooks::resolve_existing(&home.join(ROOT));
    targets
        .iter()
        .any(|target| Path::new(target).starts_with(&root))
}

enum NativeEdit<'a> {
    Claude,
    Codex {
        patch: &'a str,
        previous: Option<&'a str>,
    },
}

// The stock patch tool writes a final LF. Keep that byte in the digest and
// in both file comparisons. Only the observed single-file forms carry mail.
fn codex_patch(patch: &str) -> Option<(&str, &str, NativeEdit<'_>)> {
    if patch.contains('\r') {
        return None;
    }
    let body = patch
        .strip_suffix('\n')
        .unwrap_or(patch)
        .strip_prefix("*** Begin Patch\n")?
        .strip_suffix("*** End Patch")?;
    let (header, lines) = body.split_once('\n')?;
    let (path, previous, addition) = if let Some(path) = header.strip_prefix("*** Add File: ") {
        (path, None, lines)
    } else {
        let path = header.strip_prefix("*** Update File: ")?;
        let change = lines.strip_prefix("@@\n-")?;
        let boundary = change.find('\n')? + 1;
        (path, Some(&change[..boundary]), &change[boundary..])
    };
    let content = addition.strip_prefix('+')?;
    if content.strip_suffix('\n')?.contains('\n') {
        return None;
    }
    Some((path, content, NativeEdit::Codex { patch, previous }))
}

pub(crate) struct WriteCall<'a> {
    path: &'a str,
    grant: &'a str,
    content: &'a str,
    is_draft: bool,
    root: PathBuf,
    edit: NativeEdit<'a>,
}

impl<'a> WriteCall<'a> {
    pub(crate) fn missing_receipt(&self) -> Value {
        let detail = if matches!(self.edit, NativeEdit::Codex { .. }) {
            "Check the grant and current file contents. If the file exists, use a whole-line Update. For an unconfirmed send, keep the same draft ID and digest and use a fresh attempt. Check the original recipient before using a new ID."
        } else if self.is_draft {
            "Draft preparation is unconfirmed. Check the grant and rewrite the draft before submitting."
        } else {
            "Delivery is unconfirmed. Check the grant and draft digest. Retry with the same draft ID. Check the original recipient before using a new ID."
        };
        json!({"outbox":"no_receipt","detail":detail})
    }

    pub(crate) fn recognize(home: &Path, client: Client, input: &'a HookInput) -> Option<Self> {
        if !cfg!(unix) {
            return None;
        }
        let args = input.raw["tool_input"].as_object()?;
        let (path, content, edit) = match (client, input.tool_name.as_deref()) {
            (Client::Claude, Some("Write")) if args.len() == 2 => (
                args.get("file_path")?.as_str()?,
                args.get("content")?.as_str()?,
                NativeEdit::Claude,
            ),
            (Client::Codex, Some("apply_patch"))
                if args.len() == 1 && input.raw["tool_name"] == "apply_patch" =>
            {
                codex_patch(args.get("command")?.as_str()?)?
            }
            _ => return None,
        };
        let full = Path::new(path);
        let is_draft = match full.file_name()?.to_str()? {
            "draft.json" => true,
            "submit.json" => false,
            _ => return None,
        };
        let directory = full.parent()?;
        let grant = directory.file_name()?.to_str()?;
        if !hex(grant, 32) || directory.parent()?.file_name()? != ROOT {
            return None;
        }
        let root = home.canonicalize().ok()?.join(ROOT);
        let exact = root.join(grant).join(if is_draft {
            "draft.json"
        } else {
            "submit.json"
        });
        if exact.to_str() != Some(path) {
            return None;
        }
        Some(Self {
            path,
            grant,
            content,
            is_draft,
            root,
            edit,
        })
    }

    pub(crate) fn admission_id(&self, native: &str) -> Result<String> {
        let (prefix, input) = match self.edit {
            NativeEdit::Claude => ("outbox-write", self.content),
            NativeEdit::Codex { patch, .. } => ("outbox-patch", patch),
        };
        let bytes = serde_json::to_vec(&(native, self.path, input))?;
        Ok(format!("{prefix}/{}", sha256_hex(&bytes)))
    }

    fn directories(&self) -> Result<()> {
        private_directory(self.root.parent().context("missing outbox home")?)?;
        private_directory(&self.root)?;
        private_directory(&self.root.join(self.grant))
    }

    fn check_request(&self, store: &Store, proof: &ActorProof) -> Result<()> {
        store.check_native_outbox(proof, self.grant)?;
        self.directories()?;
        ensure!(self.content.len() <= LIMIT, "outbox write exceeds 16 KiB");
        match fs::symlink_metadata(self.path) {
            Ok(meta) => regular(&meta)?,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => (),
            Err(error) => return Err(error.into()),
        }
        if self.is_draft {
            draft(self.content.as_bytes())?;
        } else {
            submit(self.content.as_bytes())?;
        }
        Ok(())
    }

    pub(crate) fn pre(&self, store: &Store, proof: &ActorProof) -> Result<()> {
        self.check_request(store, proof)?;
        if let NativeEdit::Codex { previous, .. } = self.edit {
            match previous {
                Some(old) => ensure!(
                    read_file(Path::new(self.path))? == old.as_bytes(),
                    "outbox Update must replace the exact previous line"
                ),
                None => ensure!(
                    matches!(fs::symlink_metadata(self.path), Err(e) if e.kind() == std::io::ErrorKind::NotFound),
                    "outbox Add requires a new file"
                ),
            }
        }
        Ok(())
    }

    pub(crate) fn confirmed(&self, native: &str, raw: &Value) -> bool {
        if raw["hook_event_name"] != "PostToolUse" || raw["tool_use_id"] != native {
            return false;
        }
        let response = &raw["tool_response"];
        match self.edit {
            NativeEdit::Claude => {
                matches!(response["type"].as_str(), Some("create" | "update"))
                    && response["filePath"] == self.path
                    && response["content"] == self.content
            }
            NativeEdit::Codex { previous, .. } => {
                let kind = if previous.is_some() { "M" } else { "A" };
                let expected = format!("Exit code: 0\nWall time: 0 seconds\nOutput:\nSuccess. Updated the following files:\n{kind} {}\n", self.path);
                response.as_str() == Some(&expected)
            }
        }
    }

    pub(crate) fn post(
        &self,
        store: &Store,
        proof: &ActorProof,
        native: &str,
        receipt: &another_core::EditReceipt,
        raw: &Value,
    ) -> Result<Value> {
        ensure!(
            self.confirmed(native, raw),
            "missing successful native Write confirmation"
        );
        self.check_request(store, proof)?;
        ensure!(
            read_file(Path::new(self.path))? == self.content.as_bytes(),
            "outbox file differs from the confirmed Write"
        );
        if self.is_draft {
            let [target] = receipt.targets.as_slice() else {
                bail!("missing exact outbox draft admission")
            };
            ensure!(
                store.check_right(proof, target)?.matches_file(self.path)?,
                "missing exact outbox draft admission"
            );
            let draft = draft(self.content.as_bytes())?;
            return Ok(
                json!({"outbox":"draft","id":draft.id,"sha256":sha256_hex(self.content.as_bytes())}),
            );
        }
        let submission = submit(self.content.as_bytes())?;
        let bytes = read_file(&self.root.join(self.grant).join("draft.json"))?;
        ensure!(
            sha256_hex(&bytes) == submission.sha256,
            "outbox draft digest changed"
        );
        let draft = draft(&bytes)?;
        if draft.id != submission.id {
            bail!("outbox draft ID changed")
        }
        let id = store.submit_native_outbox(
            proof,
            OutboxSubmission {
                grant_id: self.grant,
                native_call: native,
                admission_id: &receipt.call_id,
                submit_path: self.path,
                draft_id: &draft.id,
                digest: &submission.sha256,
                subject: &draft.subject,
                body: &draft.body,
            },
        )?;
        Ok(json!({"outbox":"sent","id":draft.id,"message_id":id}))
    }
}
