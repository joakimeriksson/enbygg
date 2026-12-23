//! The MQTT protocol between enbygg and its PLC nodes: topics, and signed messages.
//!
//! Every topic is under `enbygg/plc/<node>/`. Programs and commands from the server, and calls
//! from the node, are signed with the node's key: HMAC-SHA256 over a counter and the message,
//! so a message cannot be forged or replayed. The envelope is JSON:
//! `{"c": <counter>, "m": "<the message, as JSON text>", "s": "<hex signature>"}`; the message is
//! carried as text so that both sides sign exactly the same bytes.

use serde_json::{Value as Json, json};
use sha2::{Digest, Sha256};

/// The prefix of every node topic.
pub const PREFIX: &str = "enbygg/plc";
/// Where the server publishes the states of entities a node's program reads.
pub const STATE_PREFIX: &str = "enbygg/state";
/// Version of this protocol, sent in `hello`.
pub const VERSION: u32 = 1;

/// A topic of one node: `enbygg/plc/<node>/<leaf>`.
pub fn topic(node: &str, leaf: &str) -> String {
    format!("{PREFIX}/{node}/{leaf}")
}

/// The topic carrying an entity's state for nodes.
pub fn state_topic(entity_id: &str) -> String {
    format!("{STATE_PREFIX}/{entity_id}")
}

/// A node's key, derived from the server's master key and the node's id, so the server needs
/// to keep only one secret. Written to the node with its Wi-Fi settings.
pub fn node_key(master: &[u8], node: &str) -> [u8; 32] {
    hmac_sha256(master, format!("enbygg plc node key\n{node}").as_bytes())
}

/// Bytes as lowercase hex.
pub fn to_hex(bytes: &[u8]) -> String {
    hex(bytes)
}

/// Lowercase or uppercase hex to bytes.
pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    let text = text.trim();
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(text.get(i..i + 2)?, 16).ok())
        .collect()
}

/// SHA-256, as lowercase hex.
pub fn sha256_hex(data: &[u8]) -> String {
    hex(&Sha256::digest(data))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// HMAC-SHA256 (RFC 2104).
pub fn hmac_sha256(key: &[u8], message: &[u8]) -> [u8; 32] {
    let mut k = [0u8; 64];
    if key.len() > 64 {
        k[..32].copy_from_slice(&Sha256::digest(key));
    } else {
        k[..key.len()].copy_from_slice(key);
    }
    let mut inner = Sha256::new();
    inner.update(k.map(|b| b ^ 0x36));
    inner.update(message);
    let mut outer = Sha256::new();
    outer.update(k.map(|b| b ^ 0x5c));
    outer.update(inner.finalize());
    outer.finalize().into()
}

fn signature(key: &[u8], counter: u64, text: &str) -> String {
    let mut msg = counter.to_string().into_bytes();
    msg.push(b'\n');
    msg.extend_from_slice(text.as_bytes());
    hex(&hmac_sha256(key, &msg))
}

/// Wrap a message in a signed envelope. Without a key the envelope carries no signature, which
/// a node only accepts while it has no key of its own.
pub fn seal(key: Option<&[u8]>, counter: u64, message: &Json) -> Vec<u8> {
    let text = message.to_string();
    let mut env = json!({"c": counter, "m": text});
    if let Some(key) = key {
        env["s"] = json!(signature(key, counter, &text));
    }
    env.to_string().into_bytes()
}

/// Why a message was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refused {
    /// Not an envelope, or the message inside is not JSON.
    Malformed,
    /// Signed with another key, or not signed while a key is required.
    BadSignature,
    /// Its counter is not above the last one accepted: a replay, or an old message.
    Replayed,
}

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Refused::Malformed => "not a valid message",
            Refused::BadSignature => "the signature does not match this node's key",
            Refused::Replayed => "an old or repeated message",
        })
    }
}

/// Open an envelope: check its signature (when `key` is set) and that its counter is above
/// `last`. Returns the counter and the message.
pub fn open(key: Option<&[u8]>, last: u64, payload: &[u8]) -> Result<(u64, Json), Refused> {
    let env: Json = serde_json::from_slice(payload).map_err(|_| Refused::Malformed)?;
    let counter = env["c"].as_u64().ok_or(Refused::Malformed)?;
    let text = env["m"].as_str().ok_or(Refused::Malformed)?;
    if let Some(key) = key {
        let given = env["s"].as_str().ok_or(Refused::BadSignature)?;
        if !constant_time_eq(given.as_bytes(), signature(key, counter, text).as_bytes()) {
            return Err(Refused::BadSignature);
        }
    }
    if counter <= last {
        return Err(Refused::Replayed);
    }
    let message = serde_json::from_str(text).map_err(|_| Refused::Malformed)?;
    Ok((counter, message))
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}
