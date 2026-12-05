//! Node keys and signatures. Every node has an Ed25519 key pair; each event it authors is
//! signed, so events relayed through a hub can be checked against their origin node.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use sha2::{Digest, Sha256};

use crate::error::{Error, Result};

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// SHA-256 as lowercase hex. Token, OAuth, delegate-key and invite secrets are stored only
/// as this digest.
pub fn sha256_hex(bytes: &[u8]) -> String {
    hex(&Sha256::digest(bytes))
}

/// HMAC-SHA256 (RFC 2104) of `message` under `key`, as lowercase hex. Outbound alert
/// webhooks send it as `X-Hub-Signature-256: sha256=<hex>` over the exact body bytes.
pub fn hmac_sha256_hex(key: &[u8], message: &[u8]) -> String {
    const BLOCK: usize = 64;
    let mut block = [0u8; BLOCK];
    if key.len() > BLOCK {
        block[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(block.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(block.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    hex(&outer.finalize())
}

/// `n` bytes from the system's randomness.
pub fn random_bytes(n: usize) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; n];
    getrandom::fill(&mut buf)
        .map_err(|e| Error::Invalid(format!("no system randomness available: {e}")))?;
    Ok(buf)
}

/// `n` random bytes written as `2 * n` lowercase hex characters.
pub fn random_hex(n: usize) -> Result<String> {
    Ok(hex(&random_bytes(n)?))
}

/// Compare two digests without returning early at the first differing byte. A length
/// mismatch returns at once; callers compare fixed-length hex digests.
pub fn secrets_eq(a: &str, b: &str) -> bool {
    let a = a.as_bytes();
    let b = b.as_bytes();
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b) {
        diff |= x ^ y;
    }
    diff == 0
}

pub fn b64(bytes: &[u8]) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

pub fn unb64(text: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD
        .decode(text.trim())
        .map_err(|e| Error::Invalid(format!("invalid base64: {e}")))
}

pub fn generate_key() -> Result<SigningKey> {
    let seed: [u8; 32] = random_bytes(32)?
        .try_into()
        .map_err(|_| Error::Invalid("node secret key must be 32 bytes".into()))?;
    Ok(SigningKey::from_bytes(&seed))
}

/// A nonce for one push or pull request: 16 bytes from the system's randomness, written as
/// 32 lowercase hex characters. Every request gets a new one, a retry included.
pub fn request_nonce() -> Result<String> {
    random_hex(16)
}

pub fn decode_secret(text: &str) -> Result<SigningKey> {
    let bytes: [u8; 32] = unb64(text)?
        .try_into()
        .map_err(|_| Error::Invalid("node secret key must be 32 bytes".into()))?;
    Ok(SigningKey::from_bytes(&bytes))
}

pub fn decode_public(text: &str) -> Result<VerifyingKey> {
    let bytes: [u8; 32] = unb64(text)?
        .try_into()
        .map_err(|_| Error::Invalid("node public key must be 32 bytes".into()))?;
    VerifyingKey::from_bytes(&bytes).map_err(|e| Error::Invalid(format!("invalid public key: {e}")))
}

/// [`decode_public`] for another node's key, before it is pinned. A small-order ("weak")
/// key is refused: under one, the degenerate signature verifies for every message, so
/// anyone could sign as that node (FINDINGS-main-weak-keys).
pub fn decode_peer_public(text: &str) -> Result<VerifyingKey> {
    let key = decode_public(text)?;
    if key.is_weak() {
        return Err(Error::Invalid(
            "node public key is a weak (small-order) Ed25519 key".into(),
        ));
    }
    Ok(key)
}

pub fn public_of(key: &SigningKey) -> String {
    b64(key.verifying_key().as_bytes())
}

/// Short, human-comparable fingerprint of a public key.
pub fn fingerprint(public_b64: &str) -> String {
    let hex = sha256_hex(public_b64.as_bytes());
    hex.as_bytes()[..16]
        .chunks(4)
        .map(|c| String::from_utf8_lossy(c).into_owned())
        .collect::<Vec<_>>()
        .join("-")
}

/// The bytes an event signature covers.
pub fn event_message(
    event_id: &str,
    node_id: &str,
    ts: i64,
    actor: &str,
    kind: &str,
    payload: &str,
) -> Vec<u8> {
    format!(
        "another-event-v1\n{event_id}\n{node_id}\n{ts}\n{actor}\n{kind}\n{}",
        sha256_hex(payload.as_bytes())
    )
    .into_bytes()
}

/// The bytes a node-to-node HTTP request signature covers.
pub fn request_message(method: &str, path_and_query: &str, time_ms: i64, body: &[u8]) -> Vec<u8> {
    format!(
        "another-request-v1\n{method}\n{path_and_query}\n{time_ms}\n{}",
        sha256_hex(body)
    )
    .into_bytes()
}

/// Whether `text` is a request nonce as [`request_nonce`] writes it: 32 lowercase hex
/// characters.
pub fn is_request_nonce(text: &str) -> bool {
    text.len() == 32 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The bytes a node-to-node HTTP request signature of version 2 covers: the receiving hub's
/// id, the sending node's id, the method, the path with its query, the request time, the
/// request's nonce and the hash of its body. Bound to one hub and one nonce, so a hub that
/// records the nonces it accepted serves each signed request once, and no other hub serves
/// it at all. Fields are joined by one newline; none may contain one (the ids are node ids,
/// the nonce is checked by [`is_request_nonce`], and a request target holds no newline).
pub fn request_message_v2(
    hub_node_id: &str,
    node_id: &str,
    method: &str,
    path_and_query: &str,
    time_ms: i64,
    nonce: &str,
    body: &[u8],
) -> Vec<u8> {
    format!(
        "another-request-v2\n{hub_node_id}\n{node_id}\n{method}\n{path_and_query}\n{time_ms}\n\
         {nonce}\n{}",
        sha256_hex(body)
    )
    .into_bytes()
}

/// The bytes a pairing request signature covers, signed by the joining node's key. The hub
/// builds them from its own id and key and the secret hash it stored for the invite, so one
/// valid signature shows that the signer holds the node key, knows the hash of the invite's
/// secret, and meant this hub and this invite. Fields are joined by one newline; none may
/// contain one.
#[allow(clippy::too_many_arguments)]
pub fn pair_message(
    hub_node_id: &str,
    hub_public_key: &str,
    invite_id: &str,
    secret_hash: &str,
    node_id: &str,
    public_key: &str,
    display_name: &str,
    time_ms: i64,
) -> Vec<u8> {
    format!(
        "another-pair-v1\n{hub_node_id}\n{hub_public_key}\n{invite_id}\n{secret_hash}\n\
         {node_id}\n{public_key}\n{display_name}\n{time_ms}"
    )
    .into_bytes()
}

/// The bytes a pairing answer signature covers, signed by the hub's key. `perms` is each
/// permission's name, joined by `,` in the order the answer lists them.
pub fn pair_accept_message(
    invite_id: &str,
    secret_hash: &str,
    node_id: &str,
    public_key: &str,
    hub_display_name: &str,
    perms: &str,
) -> Vec<u8> {
    format!(
        "another-pair-accept-v1\n{invite_id}\n{secret_hash}\n{node_id}\n{public_key}\n\
         {hub_display_name}\n{perms}"
    )
    .into_bytes()
}

/// The bytes a hub's signature on a `200` answer to a push or a pull covers, signed by the
/// hub's key. `nonce` is the request's `x-another-nonce` header and `request_signature` the
/// text of its `x-another-signature` header, which commits to the method, the path with its
/// query, the request time and the request body; so one answer verifies for one request
/// only. `body` is the answer body as the hub serialized it, before any content encoding.
/// Fields are joined by one newline; none may contain one.
pub fn answer_message(
    hub_node_id: &str,
    spoke_node_id: &str,
    nonce: &str,
    request_signature: &str,
    body: &[u8],
) -> Vec<u8> {
    format!(
        "another-answer-v1\n{hub_node_id}\n{spoke_node_id}\n{nonce}\n{request_signature}\n{}",
        sha256_hex(body)
    )
    .into_bytes()
}

/// The bytes a hub's signature on an invite covers, signed by the hub's key: every field of
/// the invite, the format number and the address included. `secret_hash` is the SHA-256 of
/// the invite's secret, and `perms` each permission's name joined by `,`. Fields are joined
/// by one newline; none may contain one.
#[allow(clippy::too_many_arguments)]
pub fn invite_message(
    v: u8,
    hub_node_id: &str,
    hub_public_key: &str,
    hub_display_name: &str,
    hub_url: &str,
    invite_id: &str,
    secret_hash: &str,
    perms: &str,
    expires_at: i64,
) -> Vec<u8> {
    format!(
        "another-invite-v1\n{v}\n{hub_node_id}\n{hub_public_key}\n{hub_display_name}\n\
         {hub_url}\n{invite_id}\n{secret_hash}\n{perms}\n{expires_at}"
    )
    .into_bytes()
}

pub fn sign(key: &SigningKey, message: &[u8]) -> String {
    b64(&key.sign(message).to_bytes())
}

pub fn verify(public_b64: &str, message: &[u8], signature_b64: &str) -> bool {
    let Ok(key) = decode_public(public_b64) else {
        return false;
    };
    let Ok(sig_bytes) = unb64(signature_b64) else {
        return false;
    };
    let Ok(sig) = Signature::from_slice(&sig_bytes) else {
        return false;
    };
    key.verify(message, &sig).is_ok()
}

/// [`verify`] with Ed25519's strict rules: a small-order (weak) key or a non-canonical or
/// small-order signature component is refused. Signed requests between nodes and both
/// pairing signatures use it, because accepting a weak key would let a signature verify for
/// every message.
pub fn verify_strict(public_b64: &str, message: &[u8], signature_b64: &str) -> bool {
    let Ok(key) = decode_public(public_b64) else {
        return false;
    };
    if key.is_weak() {
        return false;
    }
    let Ok(sig_bytes) = unb64(signature_b64) else {
        return false;
    };
    let Ok(sig) = Signature::from_slice(&sig_bytes) else {
        return false;
    };
    key.verify_strict(message, &sig).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sign_and_verify() {
        let key = generate_key().unwrap();
        let public = public_of(&key);
        let msg = event_message("E", "N", 1, "a", "k", "{}");
        let sig = sign(&key, &msg);
        assert!(verify(&public, &msg, &sig));
        let tampered = event_message("E", "N", 1, "a", "k", "{\"x\":1}");
        assert!(!verify(&public, &tampered, &sig));
        let other = public_of(&generate_key().unwrap());
        assert!(!verify(&other, &msg, &sig));
        assert!(!verify("garbage", &msg, &sig));
        let round = decode_secret(&b64(key.as_bytes())).unwrap();
        assert_eq!(public_of(&round), public);
        assert_eq!(fingerprint(&public).len(), 19);
    }

    #[test]
    fn hmac_sha256_matches_rfc_4231() {
        // Test case 1.
        assert_eq!(
            hmac_sha256_hex(&[0x0b; 20], b"Hi There"),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        // Test case 2: a key shorter than the block.
        assert_eq!(
            hmac_sha256_hex(b"Jefe", b"what do ya want for nothing?"),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
        // Test case 6: a key longer than the block is hashed first.
        assert_eq!(
            hmac_sha256_hex(
                &[0xaa; 131],
                b"Test Using Larger Than Block-Size Key - Hash Key First"
            ),
            "60e431591ee0b67f0d8a26aacbf5b77f8e0bc6213728c5140546040f0ee37f54"
        );
    }

    /// Stored `secret_hash` and `key_hash` rows are this exact lowercase hex, so it must not
    /// change.
    #[test]
    fn sha256_hex_is_lowercase_hex() {
        assert_eq!(
            sha256_hex(b"abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn random_values_have_the_requested_size() {
        assert_eq!(random_bytes(8).unwrap().len(), 8);
        let hex = random_hex(32).unwrap();
        assert_eq!(hex.len(), 64);
        assert!(hex
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_ne!(random_hex(32).unwrap(), hex);
        let nonce = request_nonce().unwrap();
        assert_eq!(nonce.len(), 32);
        assert!(is_request_nonce(&nonce));
        for bad in [
            "",
            "00112233445566778899AABBCCDDEEFF",
            "0011",
            "0011223344556677889\naabbccddeeff",
        ] {
            assert!(!is_request_nonce(bad), "{bad:?}");
        }
    }

    /// Every field of a v2 request message changes the bytes, the hub and the nonce among
    /// them: a signature over one never verifies for another hub or another nonce.
    #[test]
    fn request_message_v2_binds_every_field() {
        let base = || request_message_v2("H", "N", "GET", "/fed/pull", 1, "n", b"");
        let variants = [
            request_message_v2("H2", "N", "GET", "/fed/pull", 1, "n", b""),
            request_message_v2("H", "N2", "GET", "/fed/pull", 1, "n", b""),
            request_message_v2("H", "N", "POST", "/fed/pull", 1, "n", b""),
            request_message_v2("H", "N", "GET", "/fed/push", 1, "n", b""),
            request_message_v2("H", "N", "GET", "/fed/pull", 2, "n", b""),
            request_message_v2("H", "N", "GET", "/fed/pull", 1, "m", b""),
            request_message_v2("H", "N", "GET", "/fed/pull", 1, "n", b"x"),
            request_message("GET", "/fed/pull", 1, b""),
        ];
        for v in variants {
            assert_ne!(v, base());
        }
        assert!(String::from_utf8(base())
            .unwrap()
            .starts_with("another-request-v2\nH\nN\n"));
    }

    #[test]
    fn secrets_eq_compares_whole_values() {
        assert!(secrets_eq("", ""));
        assert!(secrets_eq("abc", "abc"));
        assert!(!secrets_eq("abc", "abd"));
        assert!(!secrets_eq("abc", "ab"));
        assert!(!secrets_eq("ab", "abc"));
    }

    #[test]
    fn pairing_messages_are_the_documented_bytes() {
        assert_eq!(
            pair_message("H", "HK", "I", "S", "N", "NK", "name", -5),
            b"another-pair-v1\nH\nHK\nI\nS\nN\nNK\nname\n-5"
        );
        assert_eq!(
            pair_accept_message("I", "S", "N", "NK", "hub", "read_feed,send_mail"),
            b"another-pair-accept-v1\nI\nS\nN\nNK\nhub\nread_feed,send_mail"
        );
    }

    #[test]
    fn answer_message_is_the_documented_bytes() {
        assert_eq!(
            answer_message("H", "S", "0a", "SIG", b"{}"),
            b"another-answer-v1\nH\nS\n0a\nSIG\n\
              44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a"
        );
    }

    #[test]
    fn invite_message_is_the_documented_bytes() {
        assert_eq!(
            invite_message(
                2,
                "H",
                "HK",
                "hub",
                "https://hub.example",
                "I",
                "S",
                "read_feed,send_mail",
                -5
            ),
            b"another-invite-v1\n2\nH\nHK\nhub\nhttps://hub.example\nI\nS\nread_feed,send_mail\n-5"
        );
    }
}
