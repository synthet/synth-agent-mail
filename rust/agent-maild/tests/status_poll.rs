//! The status poller (docs/specs/peer-status/spec.md, PS-4): home A asks its pinned, allowed peers
//! and keeps what they answer in `peer_status`.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use agent_maild::status_client::poll_once;
use agent_maild::{start, Config, Mailer};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use hkdf::Hkdf;
use mail_core::status::{
    seal_response, verify_request, Dispatch, Mailer as MailerStatus, Outbox, Queue, Requester,
    StatusSnapshot,
};
use mail_core::store::{now_ms, HostSource, PeerState, PeerStatus, Store};
use mail_core::{Identity, Packet};
use serde_json::{json, Value};
use sha2::Sha256;
use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use x25519_dalek::{PublicKey, StaticSecret};

const ALICE_ENCRYPTION_SEED: [u8; 32] = [2; 32];

/// Home A asks.
fn alice() -> Identity {
    Identity::from_seeds("alice", [1; 32], ALICE_ENCRYPTION_SEED)
}

/// The peer that answers.
fn bob() -> Identity {
    Identity::from_seeds("bob", [3; 32], [4; 32])
}

/// A home for `who` that pins `peer` and allows `allowed`.
fn home(
    dir: &TempDir,
    who: &Identity,
    peer: &Identity,
    at: Option<&str>,
    allowed: &[&str],
) -> PathBuf {
    let home = dir.path().join(&who.name);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join("identity.json"),
        serde_json::to_string_pretty(who).unwrap(),
    )
    .unwrap();
    allow(&home, allowed);
    Store::open(&home)
        .unwrap()
        .trust(&peer.public(), None, at)
        .unwrap();
    home
}

fn allow(home: &Path, peers: &[&str]) {
    let policy = json!({ "allowed_peers": peers, "max_bytes": 16384 });
    std::fs::write(home.join("policy.json"), policy.to_string()).unwrap();
}

fn rows(home: &Path) -> Vec<PeerStatus> {
    Store::open(home).unwrap().peer_statuses().unwrap()
}

fn only(home: &Path) -> PeerStatus {
    let mut rows = rows(home);
    assert_eq!(rows.len(), 1, "{rows:?}");
    rows.remove(0)
}

async fn poll(home: &Path) {
    poll_once(home, &alice()).await.unwrap();
}

async fn receiver(home: &Path) -> Mailer {
    let any = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
    start(Config::receive_only(home.to_path_buf(), any))
        .await
        .unwrap()
}

fn at(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// A peer that answers every request with what `answer` makes of its body.
struct Stub {
    port: u16,
    hits: Arc<AtomicUsize>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Stub {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn stub(answer: impl Fn(&str) -> (u16, String) + Send + 'static) -> Stub {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let hits = Arc::new(AtomicUsize::new(0));
    let count = hits.clone();
    let task = tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            count.fetch_add(1, Ordering::SeqCst);
            let mut seen = Vec::new();
            let body = loop {
                let mut chunk = [0u8; 4096];
                let n = stream.read(&mut chunk).await.unwrap();
                assert!(n > 0, "the request ended early");
                seen.extend_from_slice(&chunk[..n]);
                let text = String::from_utf8_lossy(&seen).into_owned();
                let Some((head, body)) = text.split_once("\r\n\r\n") else {
                    continue;
                };
                assert!(head.starts_with("POST /status HTTP/1.1"), "{head}");
                let length: usize = head
                    .lines()
                    .find_map(|line| {
                        let (name, value) = line.split_once(':')?;
                        name.eq_ignore_ascii_case("content-length")
                            .then(|| value.trim().parse().unwrap())
                    })
                    .expect("content-length");
                if body.len() >= length {
                    break body.to_owned();
                }
            };
            let (status, body) = answer(&body);
            let reply = format!(
                "HTTP/1.1 {status} X\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            // The client may hang up on an oversized answer.
            let _ = stream.write_all(reply.as_bytes()).await;
        }
    });
    Stub { port, hits, task }
}

fn snapshot(name: &str) -> StatusSnapshot {
    StatusSnapshot {
        name: name.into(),
        version: "0.1.0".into(),
        generated_at: now_ms(),
        mailer: MailerStatus {
            started_at: 1,
            outbox: Outbox {
                pending: 0,
                failed: 0,
            },
        },
        queue: Queue { unread: 0, sent: 0 },
        dispatch: Dispatch { enabled: false },
        hosts: vec![],
        inbox: vec![],
        runs: vec![],
    }
}

fn requester(body: &str) -> Requester {
    verify_request(
        &bob(),
        body.as_bytes(),
        |_: &str| Some(alice().public()),
        now_ms(),
    )
    .unwrap()
}

/// Bob's correct answer.
fn good(body: &str) -> (u16, String) {
    let packet = seal_response(&bob(), &requester(body), &snapshot("bob"), now_ms()).unwrap();
    (200, serde_json::to_string(&packet).unwrap())
}

/// Seals any JSON as Bob's answer, which `seal_response` would refuse to do.
fn sealed_by_hand(body: &str, plain: &Value) -> (u16, String) {
    let packet = seal_response(&bob(), &requester(body), &snapshot("bob"), now_ms()).unwrap();
    let ephemeral = StaticSecret::from([9; 32]);
    let alice_key = PublicKey::from(&StaticSecret::from(ALICE_ENCRYPTION_SEED));
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(
        Some(alice().fingerprint().unwrap().as_bytes()),
        ephemeral.diffie_hellman(&alice_key).as_bytes(),
    )
    .expand(b"agent-mail/1 status encryption", &mut key)
    .unwrap();
    let mut sealed = Aes256Gcm::new(&key.into())
        .encrypt(Nonce::from_slice(&[0; 12]), plain.to_string().as_bytes())
        .unwrap();
    let tag = sealed.split_off(sealed.len() - 16);
    let mut payload: Value = serde_json::from_str(&packet.payload).unwrap();
    // An identity built from the same seed has the ephemeral key's PEM.
    payload["ephemeral"] = json!(Identity::from_seeds("e", [9; 32], [9; 32]).encryption_key);
    payload["iv"] = json!(BASE64.encode([0; 12]));
    payload["tag"] = json!(BASE64.encode(tag));
    payload["ciphertext"] = json!(BASE64.encode(sealed));
    let payload = payload.to_string();
    let signature = bob().sign(payload.as_bytes()).unwrap();
    (
        200,
        serde_json::to_string(&Packet { payload, signature }).unwrap(),
    )
}

#[tokio::test]
async fn home_a_polls_home_b_on_the_scan_interval() {
    let dir = tempfile::tempdir().unwrap();
    let b = home(&dir, &bob(), &alice(), None, &["alice"]);
    let b_mailer = receiver(&b).await;
    let a = home(&dir, &alice(), &bob(), Some(&at(b_mailer.port)), &["bob"]);
    let mut config = Config::receive_only(a.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
    config.scan_interval = Some(Duration::from_millis(50));
    let before = now_ms();
    let _a_mailer = start(config).await.unwrap();

    let first = wait_for(&a, |row| row.state == PeerState::Ok).await;
    assert_eq!(first.fingerprint, bob().fingerprint().unwrap());
    assert_eq!(first.last_error, None);
    let got = first.snapshot.unwrap();
    assert_eq!(got.name, "bob");
    assert_eq!(got.version, env!("CARGO_PKG_VERSION"));
    let fetched = first.fetched_at.unwrap();
    assert!(fetched >= before && first.checked_at >= fetched);
    // It keeps asking, with a nonce that B accepts each time.
    wait_for(&a, |row| {
        row.state == PeerState::Ok && row.fetched_at > Some(fetched)
    })
    .await;
}

async fn wait_for(home: &Path, ready: impl Fn(&PeerStatus) -> bool) -> PeerStatus {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
    loop {
        let found = rows(home);
        if let Some(row) = found.iter().find(|row| ready(row)) {
            return row.clone();
        }
        assert!(tokio::time::Instant::now() < deadline, "{found:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[tokio::test]
async fn a_404_is_not_supported_and_not_a_failure() {
    let dir = tempfile::tempdir().unwrap();
    let peer = stub(|_| (404, String::new())).await;
    let a = home(&dir, &alice(), &bob(), Some(&at(peer.port)), &["bob"]);
    poll(&a).await;
    let row = only(&a);
    assert_eq!(row.state, PeerState::NotSupported);
    assert_eq!(row.last_error, None);
    assert_eq!((row.snapshot, row.fetched_at), (None, None));
    assert!(row.checked_at > 0);
}

#[tokio::test]
async fn a_peer_that_refuses_us_looks_like_one_without_the_route() {
    let dir = tempfile::tempdir().unwrap();
    let b = home(&dir, &bob(), &alice(), None, &[]);
    let b_mailer = receiver(&b).await;
    let a = home(&dir, &alice(), &bob(), Some(&at(b_mailer.port)), &["bob"]);
    poll(&a).await;
    assert_eq!(only(&a).state, PeerState::NotSupported);
    allow(&b, &["alice"]);
    poll(&a).await;
    assert_eq!(only(&a).state, PeerState::Ok);
}

#[tokio::test]
async fn a_snapshot_that_breaks_the_schema_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    // The same hand-made packet with a valid snapshot is accepted.
    let valid = stub(|body| {
        let plain = serde_json::to_value(snapshot("bob")).unwrap();
        sealed_by_hand(body, &plain)
    })
    .await;
    let a = home(&dir, &alice(), &bob(), Some(&at(valid.port)), &["bob"]);
    poll(&a).await;
    let good = only(&a);
    assert_eq!(good.state, PeerState::Ok);

    let bad = stub(|body| {
        let mut plain = serde_json::to_value(snapshot("bob")).unwrap();
        plain["x".repeat(5000)] = json!("not in the schema");
        sealed_by_hand(body, &plain)
    })
    .await;
    Store::open(&a)
        .unwrap()
        .trust(&bob().public(), None, Some(&at(bad.port)))
        .unwrap();
    poll(&a).await;
    let row = only(&a);
    assert_eq!(row.state, PeerState::Error);
    // The peer's own text can end up in the error, so it is kept short.
    let error = row.last_error.unwrap();
    assert!(!error.is_empty() && error.chars().count() <= 200, "{error}");
    assert_eq!(row.snapshot, good.snapshot, "the last good one stays");
    assert_eq!(row.fetched_at, good.fetched_at);
    assert!(row.checked_at >= good.checked_at);
}

#[tokio::test]
async fn other_bad_answers_are_errors() {
    type Answer = Box<dyn Fn(&str) -> (u16, String) + Send>;
    let cases: Vec<(&str, Answer)> = vec![
        ("HTTP 500", Box::new(|_| (500, String::new()))),
        ("not a packet", Box::new(|_| (200, "hello".into()))),
        ("oversized", Box::new(|_| (200, "x".repeat(200_000)))),
        (
            "signed by another key",
            Box::new(|body| {
                let mallory = Identity::from_seeds("bob", [5; 32], [6; 32]);
                let packet =
                    seal_response(&mallory, &requester(body), &snapshot("bob"), now_ms()).unwrap();
                (200, serde_json::to_string(&packet).unwrap())
            }),
        ),
    ];
    for (what, answer) in cases {
        let dir = tempfile::tempdir().unwrap();
        let peer = stub(answer).await;
        let a = home(&dir, &alice(), &bob(), Some(&at(peer.port)), &["bob"]);
        poll(&a).await;
        let row = only(&a);
        assert_eq!(row.state, PeerState::Error, "{what}");
        assert!(row.last_error.is_some(), "{what}");
        assert_eq!(row.snapshot, None, "{what}");
    }
}

#[tokio::test]
async fn an_unreachable_peer_keeps_its_last_good_snapshot() {
    let dir = tempfile::tempdir().unwrap();
    let a = home(&dir, &alice(), &bob(), None, &["bob"]);
    poll(&a).await;
    let row = only(&a);
    assert_eq!(row.state, PeerState::Unreachable, "no address is known");
    assert!(row.last_error.is_some());

    let peer = stub(good).await;
    Store::open(&a)
        .unwrap()
        .trust(&bob().public(), None, Some(&at(peer.port)))
        .unwrap();
    poll(&a).await;
    let good = only(&a);
    assert_eq!(good.state, PeerState::Ok);
    assert_eq!(good.last_error, None, "a good answer clears the error");

    peer.task.abort();
    while tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, peer.port))
        .await
        .is_ok()
    {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    poll(&a).await;
    let row = only(&a);
    assert_eq!(row.state, PeerState::Unreachable);
    assert!(row.last_error.is_some());
    assert_eq!(row.snapshot, good.snapshot);
    assert_eq!(row.fetched_at, good.fetched_at);
}

#[tokio::test]
async fn a_peer_the_policy_leaves_out_is_never_contacted() {
    let dir = tempfile::tempdir().unwrap();
    let peer = stub(good).await;
    let a = home(
        &dir,
        &alice(),
        &bob(),
        Some(&at(peer.port)),
        &["someone-else"],
    );
    poll(&a).await;
    std::fs::remove_file(a.join("policy.json")).unwrap();
    poll(&a).await;
    assert_eq!(peer.hits.load(Ordering::SeqCst), 0);
    assert_eq!(rows(&a), vec![]);
    allow(&a, &["bob"]);
    poll(&a).await;
    assert_eq!(peer.hits.load(Ordering::SeqCst), 1);
    assert_eq!(only(&a).state, PeerState::Ok);
}

#[tokio::test]
async fn an_address_from_a_scan_is_tried_after_the_saved_one() {
    let dir = tempfile::tempdir().unwrap();
    // Another mailer now has the saved address, and answers 404 as it doesn't know the request.
    let moved = stub(|_| (404, String::new())).await;
    let peer = stub(good).await;
    let a = home(&dir, &alice(), &bob(), Some(&at(moved.port)), &["bob"]);
    Store::open(&a)
        .unwrap()
        .saw_host(&bob().public(), &at(peer.port), HostSource::Static)
        .unwrap();
    poll(&a).await;
    assert_eq!(moved.hits.load(Ordering::SeqCst), 1);
    assert_eq!(only(&a).state, PeerState::Ok);
}

#[tokio::test]
async fn an_untrusted_peer_disappears() {
    let dir = tempfile::tempdir().unwrap();
    let peer = stub(good).await;
    let a = home(&dir, &alice(), &bob(), Some(&at(peer.port)), &["bob"]);
    poll(&a).await;
    assert_eq!(rows(&a).len(), 1);
    let fp = bob().fingerprint().unwrap();
    assert!(Store::open(&a).unwrap().untrust(&fp).unwrap());
    assert_eq!(rows(&a), vec![]);
}
