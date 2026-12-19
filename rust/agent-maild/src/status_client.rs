//! Asks each pinned, allowed peer for its status and keeps the answer in `peer_status`
//! (`docs/specs/peer-status/spec.md`, PS-4). The tray reads that table and never contacts a peer.

use std::path::Path;
use std::time::Duration;

use mail_core::policy::{peer_allowed, Policy};
use mail_core::status::{build_request, open_response};
use mail_core::store::{now_ms, Contact, PeerAnswer, Store};
use mail_core::Identity;

use crate::outbox::endpoints_of;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(3);
/// For one peer, over all its addresses.
const PEER_TIMEOUT: Duration = Duration::from_secs(15);
/// The fullest snapshot is about 30 KB, and base64 adds a third.
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// One round: every peer that is pinned and passes `allowed_peers` is asked once, all at the same
/// time. Without a valid `policy.json` nobody is asked.
pub async fn poll_once(home: &Path, identity: &Identity) -> Result<(), BoxError> {
    let path = home.to_path_buf();
    let peers = tokio::task::spawn_blocking(move || peers_to_ask(&path)).await??;
    if peers.is_empty() {
        return Ok(());
    }
    // No proxy, no redirects: a request must reach exactly the address it names.
    let client = reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(REQUEST_TIMEOUT)
        .build()?;
    let mut asking = tokio::task::JoinSet::new();
    for (contact, endpoints) in peers {
        let (client, identity) = (client.clone(), identity.clone());
        asking.spawn(async move {
            let answer =
                tokio::time::timeout(PEER_TIMEOUT, ask(&client, &identity, &contact, &endpoints))
                    .await
                    .unwrap_or_else(|_| PeerAnswer::Unreachable("no answer in time".into()));
            (contact.fingerprint, answer, now_ms())
        });
    }
    let mut answers = Vec::new();
    while let Some(joined) = asking.join_next().await {
        answers.push(joined?);
    }
    let path = home.to_path_buf();
    tokio::task::spawn_blocking(move || {
        let store = Store::open(&path)?;
        for (fp, answer, at) in &answers {
            store.record_peer_status(fp, answer, *at)?;
        }
        mail_core::Result::Ok(())
    })
    .await??;
    Ok(())
}

fn peers_to_ask(home: &Path) -> mail_core::Result<Vec<(Contact, Vec<String>)>> {
    let Ok(policy) = Policy::load(home) else {
        return Ok(Vec::new());
    };
    let store = Store::open(home)?;
    store
        .contacts()?
        .into_iter()
        .filter(|contact| peer_allowed(&contact.fingerprint, &policy, &store))
        .map(|contact| {
            let endpoints = endpoints_of(&store, &contact)?;
            Ok((contact, endpoints))
        })
        .collect()
}

/// Tries the peer's addresses in turn until one gives a good answer. An old address may now belong
/// to another PC, so a bad answer or a 404 doesn't end the search. When none is good, the most
/// telling one counts: an error, then a 404, then no answer.
async fn ask(
    client: &reqwest::Client,
    identity: &Identity,
    contact: &Contact,
    endpoints: &[String],
) -> PeerAnswer {
    let rank = |answer: &PeerAnswer| match answer {
        PeerAnswer::Unreachable(_) => 0,
        PeerAnswer::NotSupported => 1,
        PeerAnswer::Error(_) => 2,
        PeerAnswer::Snapshot(_) => 3,
    };
    let mut best = PeerAnswer::Unreachable("no known address".into());
    for endpoint in endpoints {
        let answer = ask_at(client, identity, contact, endpoint).await;
        if matches!(answer, PeerAnswer::Snapshot(_)) {
            return answer;
        }
        if rank(&answer) >= rank(&best) {
            best = answer;
        }
    }
    best
}

async fn ask_at(
    client: &reqwest::Client,
    identity: &Identity,
    contact: &Contact,
    endpoint: &str,
) -> PeerAnswer {
    // Every request needs its own nonce: the peer refuses one it has seen.
    let request = match build_request(identity, &contact.identity, now_ms()) {
        Ok(request) => request,
        Err(error) => return PeerAnswer::Error(error.to_string()),
    };
    let body = serde_json::to_string(&request.packet).expect("packet serializes");
    let sent = client
        .post(format!("{}/status", endpoint.trim_end_matches('/')))
        .header("content-type", "application/json")
        .body(body)
        .send()
        .await;
    let mut response = match sent {
        Ok(response) => response,
        Err(error) => return PeerAnswer::Unreachable(error.to_string()),
    };
    match response.status().as_u16() {
        200 => {}
        404 => return PeerAnswer::NotSupported,
        status => return PeerAnswer::Error(format!("HTTP {status}")),
    }
    let mut body = Vec::new();
    loop {
        match response.chunk().await {
            Ok(Some(chunk)) => body.extend_from_slice(&chunk),
            Ok(None) => break,
            Err(error) => return PeerAnswer::Unreachable(error.to_string()),
        }
        if body.len() > MAX_RESPONSE_BYTES {
            return PeerAnswer::Error("the answer is too large".into());
        }
    }
    let opened = serde_json::from_slice(&body)
        .map_err(mail_core::Error::from)
        .and_then(|packet| {
            open_response(
                identity,
                &contact.identity,
                &request.nonce,
                packet,
                now_ms(),
            )
        });
    match opened {
        Ok(snapshot) => PeerAnswer::Snapshot(Box::new(snapshot)),
        Err(error) => PeerAnswer::Error(error.to_string()),
    }
}
