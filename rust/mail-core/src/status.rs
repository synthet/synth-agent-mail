//! `agent-mail/1 status`: a signed request for a peer's mail state and its sealed answer
//! (`docs/specs/peer-status/spec.md`).
//!
//! The snapshot is metadata only. It travels like a message, but under its own protocol strings and
//! its own HKDF info, so a status packet is never readable as a message or a receipt, nor the
//! reverse. The caller still owns two of the spec's request checks: the nonce replay cache and the
//! `allowed_peers` policy.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::canonical::canonical;
use crate::envelope::Message;
use crate::error::{invalid, Error, Result};
use crate::identity::{fingerprint, Identity, PublicIdentity};
use crate::js::{is_fingerprint, is_uuid, utf16_len};
use crate::send::new_uuid;
use crate::wire::{decrypt, encrypt, Packet, Sealed, MAX_SKEW_MS};

pub const REQUEST_PROTOCOL: &str = "agent-mail/1 status request";
pub const RESPONSE_PROTOCOL: &str = "agent-mail/1 status";
/// The largest `POST /status` body, in bytes.
pub const MAX_REQUEST_BYTES: usize = 4096;
pub const MAX_HOSTS: usize = 32;
pub const MAX_INBOX: usize = 20;
pub const MAX_RUNS: usize = 20;
const INFO: &[u8] = b"agent-mail/1 status encryption";

/// What one PC tells a pinned, allowed peer about its mail state.
///
/// Nothing here may hold message text or a local path. A build refuses a snapshot with a field it
/// doesn't know, so a change to these fields needs a new protocol string.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusSnapshot {
    pub name: String,
    /// The build's package version.
    pub version: String,
    pub generated_at: u64,
    pub mailer: Mailer,
    pub queue: Queue,
    pub dispatch: Dispatch,
    /// At most [`MAX_HOSTS`].
    pub hosts: Vec<HostEntry>,
    /// The most recent messages, at most [`MAX_INBOX`].
    pub inbox: Vec<InboxEntry>,
    /// The most recent runs, at most [`MAX_RUNS`].
    pub runs: Vec<RunEntry>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Mailer {
    pub started_at: u64,
    pub outbox: Outbox,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Outbox {
    pub pending: u64,
    pub failed: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Queue {
    pub unread: u64,
    pub sent: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dispatch {
    pub enabled: bool,
}

/// A host this PC has seen. It never says where the host is.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HostEntry {
    pub name: String,
    pub fingerprint: String,
    pub last_seen: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InboxEntry {
    pub sender_name: String,
    pub created_at: u64,
    pub project: Option<String>,
    /// The size of the message text in bytes.
    pub bytes: u64,
    pub acked: bool,
}

impl InboxEntry {
    /// The metadata of one stored message. `sender_name` is the pinned contact's name.
    pub fn from_message(message: &Message, sender_name: &str, acked: bool) -> Self {
        InboxEntry {
            sender_name: sender_name.to_owned(),
            created_at: message.created_at,
            project: message.project.clone(),
            bytes: message.text.len() as u64,
            acked,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunEntry {
    pub state: String,
    pub outcome: Option<String>,
    pub runner: String,
    pub project_tag: Option<String>,
    pub started_at: u64,
    pub finished_at: Option<u64>,
}

/// A request to send, and the nonce its answer must echo.
#[derive(Clone, Debug)]
pub struct StatusRequest {
    pub packet: Packet,
    pub nonce: String,
}

/// Who sent a verified request. `identity` is the pinned one, never the one the packet carried.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Requester {
    pub identity: PublicIdentity,
    pub fingerprint: String,
    pub nonce: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RequestPayload {
    protocol: String,
    identity: PublicIdentity,
    recipient: String,
    timestamp: u64,
    nonce: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ResponsePayload {
    protocol: String,
    identity: PublicIdentity,
    recipient: String,
    timestamp: u64,
    nonce: String,
    ephemeral: String,
    iv: String,
    tag: String,
    ciphertext: String,
}

impl StatusSnapshot {
    /// Every length and count limit. Sealing and opening both run it.
    pub fn check(&self) -> Result<()> {
        check_name("name", &self.name)?;
        check_token("version", &self.version, 32, b".+-")?;
        check_count("hosts", self.hosts.len(), MAX_HOSTS)?;
        check_count("inbox", self.inbox.len(), MAX_INBOX)?;
        check_count("runs", self.runs.len(), MAX_RUNS)?;
        for host in &self.hosts {
            check_name("hosts.name", &host.name)?;
            if !is_fingerprint(&host.fingerprint) {
                return Err(invalid("hosts.fingerprint", "must be a fingerprint"));
            }
        }
        for entry in &self.inbox {
            check_name("inbox.sender_name", &entry.sender_name)?;
            if let Some(project) = &entry.project {
                check_project("inbox.project", project)?;
            }
        }
        for run in &self.runs {
            check_token("runs.state", &run.state, 32, b"_-")?;
            check_token("runs.runner", &run.runner, 32, b"_-")?;
            if let Some(outcome) = &run.outcome {
                check_token("runs.outcome", outcome, 32, b"_-")?;
            }
            if let Some(project) = &run.project_tag {
                check_project("runs.project_tag", project)?;
            }
        }
        Ok(())
    }
}

/// A peer name: 1-80 UTF-16 units, as `identity.json` allows, and no control characters.
fn check_name(field: &'static str, value: &str) -> Result<()> {
    if !(1..=80).contains(&utf16_len(value)) || value.chars().any(char::is_control) {
        return Err(invalid(
            field,
            "must be 1-80 characters without control characters",
        ));
    }
    Ok(())
}

/// ASCII letters, digits and `extra` only, so neither a sentence nor a path fits.
fn check_token(field: &'static str, value: &str, max: usize, extra: &[u8]) -> Result<()> {
    let ok = (1..=max).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b));
    if !ok {
        return Err(invalid(
            field,
            format!("must be a token of 1-{max} characters"),
        ));
    }
    Ok(())
}

/// The envelope's `project` rule.
fn check_project(field: &'static str, value: &str) -> Result<()> {
    check_token(field, value, 100, b"._-")
}

fn check_count(field: &'static str, count: usize, max: usize) -> Result<()> {
    if count > max {
        return Err(invalid(field, format!("more than {max} entries")));
    }
    Ok(())
}

/// A signed request for `responder`'s status.
pub fn build_request(
    identity: &Identity,
    responder: &PublicIdentity,
    now_ms: u64,
) -> Result<StatusRequest> {
    let nonce = new_uuid();
    let payload = canonical(&serde_json::to_value(RequestPayload {
        protocol: REQUEST_PROTOCOL.into(),
        identity: identity.public(),
        recipient: fingerprint(responder)?,
        timestamp: now_ms,
        nonce: nonce.clone(),
    })?);
    let signature = identity.sign(payload.as_bytes())?;
    Ok(StatusRequest {
        packet: Packet { payload, signature },
        nonce,
    })
}

/// The spec's responder checks 1 to 6, in its order: size and parse, protocol, pinned requester,
/// signature against the pinned key, recipient, timestamp. `trusted` maps a fingerprint to its
/// pinned identity.
///
/// The caller must still refuse a nonce it has seen before and a peer that `allowed_peers` leaves
/// out, and must answer every refusal alike.
pub fn verify_request(
    identity: &Identity,
    body: &[u8],
    trusted: impl Fn(&str) -> Option<PublicIdentity>,
    now_ms: u64,
) -> Result<Requester> {
    if body.len() > MAX_REQUEST_BYTES {
        return Err(invalid("body", "longer than 4096 bytes"));
    }
    let packet = Packet::parse(serde_json::from_slice(body)?)?;
    let wire: RequestPayload = serde_json::from_str(&packet.payload)?;
    if wire.protocol != REQUEST_PROTOCOL {
        return Err(invalid("protocol", "expected agent-mail/1 status request"));
    }
    if !is_uuid(&wire.nonce) {
        return Err(invalid("nonce", "must be a UUID"));
    }
    let sender = fingerprint(&wire.identity)?;
    let contact = trusted(&sender).ok_or(Error::Untrusted)?;
    if !contact.verify(packet.payload.as_bytes(), &packet.signature) {
        return Err(Error::Untrusted);
    }
    check_addressed(identity, &wire.recipient, wire.timestamp, now_ms)?;
    Ok(Requester {
        identity: contact,
        fingerprint: sender,
        nonce: wire.nonce,
    })
}

fn check_addressed(
    identity: &Identity,
    recipient: &str,
    timestamp: u64,
    now_ms: u64,
) -> Result<()> {
    if recipient != identity.fingerprint()? || now_ms.abs_diff(timestamp) > MAX_SKEW_MS {
        return Err(Error::WrongRecipientOrExpired);
    }
    Ok(())
}

/// Seals `snapshot` to the requester's pinned key and echoes its nonce. A snapshot that breaks a
/// limit is refused, never shortened.
pub fn seal_response(
    identity: &Identity,
    requester: &Requester,
    snapshot: &StatusSnapshot,
    now_ms: u64,
) -> Result<Packet> {
    snapshot.check()?;
    if fingerprint(&requester.identity)? != requester.fingerprint {
        return Err(Error::IdentityMismatch);
    }
    let plain = serde_json::to_string(snapshot)?;
    let sealed = encrypt(
        &requester.identity,
        &requester.fingerprint,
        INFO,
        plain.as_bytes(),
    )?;
    let payload = serde_json::to_string(&ResponsePayload {
        protocol: RESPONSE_PROTOCOL.into(),
        identity: identity.public(),
        recipient: requester.fingerprint.clone(),
        timestamp: now_ms,
        nonce: requester.nonce.clone(),
        ephemeral: sealed.ephemeral,
        iv: sealed.iv,
        tag: sealed.tag,
        ciphertext: sealed.ciphertext,
    })?;
    let signature = identity.sign(payload.as_bytes())?;
    Ok(Packet { payload, signature })
}

/// Checks and opens the answer to the request that carried `nonce`. `responder` is the pinned
/// identity of the peer that was asked.
pub fn open_response(
    identity: &Identity,
    responder: &PublicIdentity,
    nonce: &str,
    packet: Value,
    now_ms: u64,
) -> Result<StatusSnapshot> {
    let packet = Packet::parse(packet)?;
    let wire: ResponsePayload = serde_json::from_str(&packet.payload)?;
    if wire.protocol != RESPONSE_PROTOCOL {
        return Err(invalid("protocol", "expected agent-mail/1 status"));
    }
    if fingerprint(&wire.identity)? != fingerprint(responder)?
        || !responder.verify(packet.payload.as_bytes(), &packet.signature)
    {
        return Err(Error::Untrusted);
    }
    check_addressed(identity, &wire.recipient, wire.timestamp, now_ms)?;
    if wire.nonce != nonce {
        return Err(invalid("nonce", "does not match the request"));
    }
    let sealed = Sealed {
        ephemeral: wire.ephemeral,
        iv: wire.iv,
        tag: wire.tag,
        ciphertext: wire.ciphertext,
    };
    let plain = decrypt(identity, &wire.recipient, INFO, &sealed)?;
    let snapshot: StatusSnapshot = serde_json::from_slice(&plain)?;
    snapshot.check()?;
    Ok(snapshot)
}
