//! The answer to a peer's `POST /status` (`docs/specs/peer-status/spec.md`).
//!
//! `mail_core::status::verify_request` does the spec's checks 1 to 6. This module adds the nonce
//! cache and `allowed_peers`, and only then reads the mail state into a snapshot.

use std::collections::{HashMap, HashSet};

use mail_core::outbox::Counts;
use mail_core::policy::{peer_allowed, Policy};
use mail_core::runs::Run;
use mail_core::status::{
    seal_response, verify_request, Dispatch, HostEntry, InboxEntry, Mailer, Outbox, Queue,
    RunEntry, StatusSnapshot, MAX_HOSTS, MAX_INBOX, MAX_RUNS,
};
use mail_core::store::{now_ms, Store};

use crate::http::Receiver;

/// A request is valid from 300 s before its timestamp to 300 s after it, so a nonce kept this long
/// outlives every request that carries it.
const NONCE_TTL_MS: u64 = 10 * 60_000;
/// Nonces kept per peer. A peer that sends more within the time above is refused until some expire.
const MAX_NONCES_PER_PEER: usize = 1024;
/// How far back a host counts as seen, as on the tray dashboard.
const HOSTS_WITHIN_MS: u64 = 10 * 60_000;

/// The nonces of recent requests by peer, in memory only. Only correctly signed requests from
/// pinned peers get in, so a stranger can neither fill it nor use up someone else's nonce.
#[derive(Default)]
pub struct NonceCache {
    seen: HashMap<String, HashMap<String, u64>>,
}

impl NonceCache {
    /// Records `nonce`. False when this peer already used it, or has too many on record.
    fn insert(&mut self, peer: &str, nonce: &str, now: u64) -> bool {
        self.seen.retain(|_, nonces| {
            nonces.retain(|_, at| now.saturating_sub(*at) <= NONCE_TTL_MS);
            !nonces.is_empty()
        });
        let nonces = self.seen.entry(peer.to_owned()).or_default();
        if nonces.contains_key(nonce) || nonces.len() >= MAX_NONCES_PER_PEER {
            return false;
        }
        nonces.insert(nonce.to_owned(), now);
        true
    }
}

pub(crate) enum Failure {
    /// Some check failed. The caller must not learn which.
    Refused,
    /// The peer passed every check, but its answer couldn't be built.
    Internal(mail_core::Error),
}

/// Checks a request body and seals the answer. Blocks on SQLite, so call it off the async workers.
pub(crate) fn answer(receiver: &Receiver, body: &[u8]) -> Result<String, Failure> {
    let store = receiver
        .store
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    // Read after taking the lock, so time spent waiting for it counts against the timestamp.
    let now = now_ms();
    let trusted = |fp: &str| match store.contact(fp) {
        Ok(contact) => contact.map(|contact| contact.identity),
        Err(error) => {
            crate::log!("agent-maild: status contact lookup failed: {error}");
            None
        }
    };
    let requester =
        verify_request(&receiver.identity, body, trusted, now).map_err(|_| Failure::Refused)?;
    let fresh = receiver
        .nonces
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(&requester.fingerprint, &requester.nonce, now);
    if !fresh {
        return Err(Failure::Refused);
    }
    // No policy.json, or an invalid one, allows nobody.
    let policy = Policy::load(&receiver.home).map_err(|_| Failure::Refused)?;
    if !peer_allowed(&requester.fingerprint, &policy, &store) {
        return Err(Failure::Refused);
    }
    let snapshot = snapshot(receiver, &store, &policy, now).map_err(Failure::Internal)?;
    drop(store);
    let packet = seal_response(&receiver.identity, &requester, &snapshot, now_ms())
        .map_err(Failure::Internal)?;
    serde_json::to_string(&packet).map_err(|error| Failure::Internal(error.into()))
}

/// `seal_response` refuses a snapshot that breaks a limit, so everything here is made to fit:
/// otherwise one odd host name would stop every answer.
fn snapshot(
    receiver: &Receiver,
    store: &Store,
    policy: &Policy,
    now: u64,
) -> mail_core::Result<StatusSnapshot> {
    let Counts {
        pending,
        unread,
        sent,
    } = store.counts()?;
    let names: HashMap<String, String> = store
        .contacts()?
        .into_iter()
        .map(|contact| (contact.fingerprint, contact.identity.name))
        .collect();
    let mut listed = HashSet::new();
    let hosts = store
        .hosts(now.saturating_sub(HOSTS_WITHIN_MS))?
        .into_iter()
        // A host has one row per endpoint; the most recent comes first.
        .filter(|host| listed.insert(host.fingerprint.clone()))
        .take(MAX_HOSTS)
        .map(|host| HostEntry {
            name: clean_name(&host.name, &host.fingerprint),
            fingerprint: host.fingerprint,
            last_seen: host.last_seen,
        })
        .collect();
    let inbox = store
        .recent_inbox(MAX_INBOX)?
        .iter()
        .map(|(message, acked)| {
            let name = names.get(&message.sender).map_or("", String::as_str);
            InboxEntry::from_message(message, &clean_name(name, &message.sender), *acked)
        })
        .collect();
    let runs = store
        .recent_runs(MAX_RUNS)?
        .into_iter()
        .filter_map(run_entry)
        .collect();
    Ok(StatusSnapshot {
        name: clean_name(&receiver.identity.name, &receiver.identity.fingerprint()?),
        version: env!("CARGO_PKG_VERSION").into(),
        generated_at: now,
        mailer: Mailer {
            started_at: receiver.started_at,
            outbox: Outbox {
                pending,
                failed: store.expired_count()?,
            },
        },
        queue: Queue { unread, sent },
        dispatch: Dispatch {
            enabled: policy
                .dispatch
                .get("enabled")
                .and_then(serde_json::Value::as_bool)
                .unwrap_or(false),
        },
        hosts,
        inbox,
        runs,
    })
}

/// A name the snapshot accepts: no control characters, at most 80 UTF-16 units. Without any usable
/// character it is the start of the fingerprint.
fn clean_name(name: &str, fp: &str) -> String {
    let mut units = 0;
    let clean: String = name
        .chars()
        .filter(|c| !c.is_control())
        .take_while(|c| {
            units += c.len_utf16();
            units <= 80
        })
        .collect();
    if clean.is_empty() {
        fp.chars().take(12).collect()
    } else {
        clean
    }
}

/// A run's metadata. An outcome or tag that isn't a plain token is left out, as it could hold text
/// or a path. A run whose state or runner isn't one is skipped.
fn run_entry(run: Run) -> Option<RunEntry> {
    if !is_token(&run.state, 32, b"_-") || !is_token(&run.runner, 32, b"_-") {
        return None;
    }
    Some(RunEntry {
        state: run.state,
        outcome: run.outcome.filter(|value| is_token(value, 32, b"_-")),
        runner: run.runner,
        project_tag: run.project.filter(|value| is_token(value, 100, b"._-")),
        started_at: run.created_at,
        finished_at: run.finished_at,
    })
}

/// The token rule of `StatusSnapshot::check`.
fn is_token(value: &str, max: usize, extra: &[u8]) -> bool {
    (1..=max).contains(&value.len())
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || extra.contains(&b))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_nonce_is_refused_for_ten_minutes() {
        let mut cache = NonceCache::default();
        let start = 1_000_000;
        assert!(cache.insert("alice", "n", start));
        assert!(!cache.insert("alice", "n", start));
        assert!(!cache.insert("alice", "n", start + NONCE_TTL_MS));
        assert!(cache.insert("alice", "n", start + NONCE_TTL_MS + 1));
        // A clock set back doesn't free it.
        assert!(!cache.insert("alice", "n", start));
    }

    #[test]
    fn the_ttl_covers_the_whole_window_of_a_request() {
        const { assert!(NONCE_TTL_MS >= 2 * mail_core::wire::MAX_SKEW_MS) }
    }

    #[test]
    fn nonces_are_separate_and_capped_per_peer() {
        let mut cache = NonceCache::default();
        for n in 0..MAX_NONCES_PER_PEER {
            assert!(cache.insert("alice", &n.to_string(), 0));
        }
        assert!(!cache.insert("alice", "one more", 0));
        assert!(cache.insert("bob", "0", 0));
        assert!(cache.insert("alice", "one more", NONCE_TTL_MS + 1));
        assert_eq!(cache.seen.len(), 1, "expired peers are dropped");
    }

    #[test]
    fn names_are_made_to_fit() {
        assert_eq!(clean_name("pc\r\n-1", "f"), "pc-1");
        assert_eq!(clean_name("\u{7}", "0123456789abcdef"), "0123456789ab");
        assert_eq!(clean_name(&"x".repeat(90), "f"), "x".repeat(80));
        // Two UTF-16 units each.
        assert_eq!(clean_name(&"😀".repeat(50), "f"), "😀".repeat(40));
    }
}
