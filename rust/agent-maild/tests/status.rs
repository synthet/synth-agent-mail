//! `POST /status` (docs/specs/peer-status/spec.md, PS-2 and PS-3): a pinned, allowed peer gets a
//! sealed snapshot, and every refusal looks like an unknown route.
//!
//! Each refusal test also sends the request that differs only in the refused property and expects
//! an answer, so no test passes because something else was wrong.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;

use agent_maild::{start, Config, Mailer};
use mail_core::envelope::{Envelope, Message, Origin};
use mail_core::runs::Run;
use mail_core::status::{
    build_request, open_response, StatusRequest, StatusSnapshot, MAX_HOSTS, MAX_INBOX,
    MAX_REQUEST_BYTES, MAX_RUNS,
};
use mail_core::store::{now_ms, HostSource, Store};
use mail_core::{seal, Identity, Packet};
use serde_json::{json, Value};
use tempfile::TempDir;

const MARKER: &str = "MARKER-do-not-leak";

struct Fixture {
    _dir: TempDir,
    home: PathBuf,
    mailer: Mailer,
    /// Answers.
    bob: Identity,
    /// Asks; pinned and allowed.
    alice: Identity,
}

/// What a caller can see of a reply, without the `date` header.
#[derive(Debug, PartialEq)]
struct Seen {
    status: u16,
    headers: Vec<(String, String)>,
    body: String,
}

fn allow(home: &std::path::Path, peers: &[&str]) {
    let policy = json!({ "allowed_peers": peers, "max_bytes": 16384 });
    std::fs::write(home.join("policy.json"), policy.to_string()).unwrap();
}

async fn fixture() -> Fixture {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("bob");
    std::fs::create_dir_all(&home).unwrap();
    let bob = Identity::generate("bob").unwrap();
    std::fs::write(
        home.join("identity.json"),
        serde_json::to_string_pretty(&bob).unwrap(),
    )
    .unwrap();
    let alice = Identity::generate("alice").unwrap();
    Store::open(&home)
        .unwrap()
        .trust(&alice.public(), None, None)
        .unwrap();
    allow(&home, &["alice"]);
    let mailer = start(Config::receive_only(
        home.clone(),
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
    ))
    .await
    .unwrap();
    Fixture {
        _dir: dir,
        home,
        mailer,
        bob,
        alice,
    }
}

impl Fixture {
    fn store(&self) -> Store {
        Store::open(&self.home).unwrap()
    }

    /// A valid request from alice to bob.
    fn request(&self) -> StatusRequest {
        build_request(&self.alice, &self.bob.public(), now_ms()).unwrap()
    }

    async fn post(&self, path: &str, body: String) -> Seen {
        let response = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{}{path}", self.mailer.port))
            .body(body)
            .send()
            .await
            .unwrap();
        let mut headers: Vec<(String, String)> = response
            .headers()
            .iter()
            .filter(|(name, _)| name.as_str() != "date")
            .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
            .collect();
        headers.sort();
        Seen {
            status: response.status().as_u16(),
            headers,
            body: response.text().await.unwrap(),
        }
    }

    async fn ask(&self, packet: &Packet) -> Seen {
        self.post("/status", text(packet)).await
    }

    /// The refusal is exactly what a route that doesn't exist answers.
    async fn assert_refused(&self, seen: Seen) {
        let unknown = self.post("/no-such-route", String::new()).await;
        assert_eq!(unknown.status, 404);
        assert_eq!(unknown.body, "");
        assert_eq!(seen, unknown);
    }

    /// Sends `request` and opens the answer as alice.
    async fn snapshot_for(&self, request: &StatusRequest) -> StatusSnapshot {
        let seen = self.ask(&request.packet).await;
        assert_eq!(seen.status, 200, "{seen:?}");
        open_response(
            &self.alice,
            &self.bob.public(),
            &request.nonce,
            serde_json::from_str(&seen.body).unwrap(),
            now_ms(),
        )
        .unwrap()
    }

    /// The control for a refusal test: a fresh valid request is answered.
    async fn snapshot(&self) -> StatusSnapshot {
        self.snapshot_for(&self.request()).await
    }
}

fn text(packet: &Packet) -> String {
    serde_json::to_string(packet).unwrap()
}

/// Changes a request's payload and signs it again as `signer`.
fn resigned(packet: &Packet, signer: &Identity, change: impl FnOnce(&mut Value)) -> Packet {
    let mut payload: Value = serde_json::from_str(&packet.payload).unwrap();
    change(&mut payload);
    let payload = payload.to_string();
    let signature = signer.sign(payload.as_bytes()).unwrap();
    Packet { payload, signature }
}

fn message(from: &Identity, to: &Identity, text: &str) -> Message {
    Message {
        id: uuid::Uuid::new_v4().to_string(),
        conversation_id: "00000000-0000-4000-8000-0000000000aa".into(),
        sender: from.fingerprint().unwrap(),
        recipient: to.fingerprint().unwrap(),
        text: text.into(),
        created_at: now_ms(),
        origin: Origin {
            hostname: "pc1".into(),
            platform: "win32".into(),
            arch: "x64".into(),
            addresses: vec![],
        },
        agent: None,
        to_session: None,
        hop: None,
        auto_reply: None,
        in_reply_to: None,
        project: Some("demo".into()),
        checkout: None,
        intent: None,
        signature: String::new(),
    }
    .sign(from, Envelope::V1_2)
    .unwrap()
}

fn run(id: &str, created_at: u64) -> Run {
    Run {
        run_id: id.into(),
        sender: "s".into(),
        message_id: "m".into(),
        conversation_id: "c".into(),
        project: Some("demo".into()),
        workspace: format!("C:\\{MARKER}\\checkout"),
        tier: "read".into(),
        runner: "claude".into(),
        state: "running".into(),
        outcome: None,
        cost_usd: None,
        reply_id: None,
        created_at,
        finished_at: None,
    }
}

#[tokio::test]
async fn a_pinned_allowed_peer_gets_the_snapshot() {
    let before = now_ms();
    let f = fixture().await;
    let mut store = f.store();
    for expired in [false, true, true] {
        let queued = message(&f.bob, &f.alice, "to alice");
        store.queue(&queued, false).unwrap();
        if expired {
            store.expire(&queued.id, "gave up").unwrap();
        }
    }
    store
        .receive(&message(&f.alice, &f.bob, "hello bob"))
        .unwrap();
    store
        .saw_host(
            &f.alice.public(),
            "http://192.0.2.7:47832",
            HostSource::Multicast,
        )
        .unwrap();
    store.start_run(&run("run-1", 5)).unwrap();
    store
        .finish_run("run-1", "done", "ok", Some(0.1), None)
        .unwrap();

    let got = f.snapshot().await;
    assert_eq!(got.name, "bob");
    assert_eq!(got.version, env!("CARGO_PKG_VERSION"));
    assert!((before..=now_ms()).contains(&got.mailer.started_at));
    assert!(got.generated_at >= got.mailer.started_at);
    assert_eq!(
        (got.mailer.outbox.pending, got.mailer.outbox.failed),
        (1, 2)
    );
    assert_eq!((got.queue.unread, got.queue.sent), (1, 0));
    assert!(!got.dispatch.enabled);
    assert_eq!(got.hosts.len(), 1);
    assert_eq!(got.hosts[0].name, "alice");
    assert_eq!(got.hosts[0].fingerprint, f.alice.fingerprint().unwrap());
    assert_eq!(got.inbox.len(), 1);
    assert_eq!(got.inbox[0].sender_name, "alice");
    assert_eq!(got.inbox[0].project.as_deref(), Some("demo"));
    assert_eq!(got.inbox[0].bytes, "hello bob".len() as u64);
    assert!(!got.inbox[0].acked);
    assert_eq!(got.runs.len(), 1);
    assert_eq!(got.runs[0].state, "done");
    assert_eq!(got.runs[0].outcome.as_deref(), Some("ok"));
    assert_eq!(got.runs[0].runner, "claude");
    assert_eq!(got.runs[0].project_tag.as_deref(), Some("demo"));
    assert_eq!(got.runs[0].started_at, 5);
    assert!(got.runs[0].finished_at.is_some());
}

#[tokio::test]
async fn refuses_an_oversize_body() {
    let f = fixture().await;
    // Trailing spaces keep the packet valid, so only the size differs.
    let padded = |size: usize| format!("{:<size$}", text(&f.request().packet));
    let largest = f.post("/status", padded(MAX_REQUEST_BYTES)).await;
    assert_eq!(largest.status, 200);
    let seen = f.post("/status", padded(MAX_REQUEST_BYTES + 1)).await;
    f.assert_refused(seen).await;
}

#[tokio::test]
async fn refuses_a_malformed_body() {
    let f = fixture().await;
    for body in ["", "not json", "{}", r#"{"payload":"{}","signature":""}"#] {
        let seen = f.post("/status", body.into()).await;
        f.assert_refused(seen).await;
    }
    f.snapshot().await;
}

#[tokio::test]
async fn refuses_another_protocol() {
    let f = fixture().await;
    let packet = resigned(&f.request().packet, &f.alice, |payload| {
        payload["protocol"] = json!("agent-mail/1 status");
    });
    f.assert_refused(f.ask(&packet).await).await;
    let sealed = seal(
        &f.alice,
        &f.bob.public(),
        &message(&f.alice, &f.bob, "hi"),
        now_ms(),
    )
    .unwrap();
    f.assert_refused(f.ask(&sealed).await).await;
    f.snapshot().await;
}

#[tokio::test]
async fn refuses_an_unknown_fingerprint() {
    let f = fixture().await;
    // Named like the allowed peer, but not pinned.
    let stranger = Identity::generate("alice").unwrap();
    let request = build_request(&stranger, &f.bob.public(), now_ms()).unwrap();
    f.assert_refused(f.ask(&request.packet).await).await;
    f.store().trust(&stranger.public(), None, None).unwrap();
    assert_eq!(f.ask(&request.packet).await.status, 200, "once pinned");
}

#[tokio::test]
async fn refuses_a_signature_by_another_key_and_keeps_the_nonce_free() {
    let f = fixture().await;
    let mallory = Identity::generate("mallory").unwrap();
    let request = f.request();
    let forged = resigned(&request.packet, &mallory, |_| {});
    f.assert_refused(f.ask(&forged).await).await;
    // A forger can't burn the nonce of the real request.
    f.snapshot_for(&request).await;
}

#[tokio::test]
async fn refuses_a_request_for_another_recipient() {
    let f = fixture().await;
    let carol = Identity::generate("carol").unwrap();
    let request = build_request(&f.alice, &carol.public(), now_ms()).unwrap();
    f.assert_refused(f.ask(&request.packet).await).await;
    f.snapshot().await;
}

#[tokio::test]
async fn refuses_an_expired_or_future_timestamp() {
    let f = fixture().await;
    for at in [now_ms() - 301_000, now_ms() + 330_000] {
        let request = build_request(&f.alice, &f.bob.public(), at).unwrap();
        f.assert_refused(f.ask(&request.packet).await).await;
    }
    for at in [now_ms() - 270_000, now_ms() + 270_000] {
        let request = build_request(&f.alice, &f.bob.public(), at).unwrap();
        assert_eq!(f.ask(&request.packet).await.status, 200);
    }
}

#[tokio::test]
async fn refuses_a_replayed_nonce() {
    let f = fixture().await;
    let request = f.request();
    f.snapshot_for(&request).await;
    f.assert_refused(f.ask(&request.packet).await).await;
    // The nonce is what counts, not the exact bytes.
    let again = resigned(&request.packet, &f.alice, |payload| {
        payload["timestamp"] = json!(now_ms() + 1000);
    });
    f.assert_refused(f.ask(&again).await).await;
    f.snapshot().await;
}

#[tokio::test]
async fn refuses_a_pinned_peer_the_policy_leaves_out() {
    let f = fixture().await;
    allow(&f.home, &["someone-else"]);
    f.assert_refused(f.ask(&f.request().packet).await).await;
    std::fs::remove_file(f.home.join("policy.json")).unwrap();
    f.assert_refused(f.ask(&f.request().packet).await).await;
    std::fs::write(f.home.join("policy.json"), "{").unwrap();
    f.assert_refused(f.ask(&f.request().packet).await).await;
    // The policy is read on every request, by fingerprint as well as by name.
    allow(&f.home, &[&f.alice.fingerprint().unwrap()]);
    f.snapshot().await;
}

#[tokio::test]
async fn other_methods_and_queries_stay_unknown_routes() {
    let f = fixture().await;
    let seen = f.post("/status?x=1", text(&f.request().packet)).await;
    f.assert_refused(seen).await;
    let get = reqwest::get(format!("http://127.0.0.1:{}/status", f.mailer.port))
        .await
        .unwrap();
    assert_eq!(get.status(), 404);
    f.snapshot().await;
}

#[tokio::test]
async fn message_text_and_paths_never_reach_the_plaintext() {
    let f = fixture().await;
    let sent = message(&f.alice, &f.bob, &format!("secret {MARKER} text"));
    let packet = seal(&f.alice, &f.bob.public(), &sent, now_ms()).unwrap();
    assert_eq!(f.post("/message", text(&packet)).await.status, 200);
    let mut store = f.store();
    store
        .queue(&message(&f.bob, &f.alice, MARKER), false)
        .unwrap();
    store.start_run(&run("run-1", now_ms())).unwrap();
    // An outcome or tag that isn't a plain token is left out, not passed on.
    let odd = Run {
        project: Some(format!("C:\\{MARKER}")),
        ..run("run-2", now_ms() + 1)
    };
    store.start_run(&odd).unwrap();
    store
        .finish_run("run-2", "failed", &format!("exit 1: {MARKER}"), None, None)
        .unwrap();

    let got = f.snapshot().await;
    // The strict schema refuses unknown fields, so this is all of the plaintext.
    let plain = serde_json::to_string(&got).unwrap();
    assert!(!plain.contains(MARKER), "{plain}");
    assert!(!plain.contains(&sent.id), "{plain}");
    assert_eq!(got.inbox.len(), 1);
    assert_eq!(got.inbox[0].bytes, sent.text.len() as u64);
    assert_eq!(got.runs.len(), 2);
    assert_eq!(got.runs[0].state, "failed");
    assert_eq!(
        (&got.runs[0].outcome, &got.runs[0].project_tag),
        (&None, &None)
    );
}

#[tokio::test]
async fn odd_names_and_long_lists_do_not_block_the_answer() {
    let f = fixture().await;
    let mut store = f.store();
    for n in 0..MAX_HOSTS + 3 {
        let host = Identity::generate(&format!("host-{n}")).unwrap();
        store
            .saw_host(&host.public(), "http://192.0.2.7:47832", HostSource::Static)
            .unwrap();
    }
    for n in 0..MAX_INBOX + 3 {
        store
            .receive(&message(&f.alice, &f.bob, &format!("n{n}")))
            .unwrap();
        store
            .start_run(&run(&format!("run-{n}"), n as u64))
            .unwrap();
    }
    let got = f.snapshot().await;
    assert_eq!(got.hosts.len(), MAX_HOSTS);
    assert_eq!(got.inbox.len(), MAX_INBOX);
    assert_eq!(got.runs.len(), MAX_RUNS);

    // Seen last, so it sorts first. Two endpoints are still one host.
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    let odd = Identity::generate("bad\nname\u{7}").unwrap();
    let blank = Identity::generate("\u{7}").unwrap();
    for endpoint in ["http://192.0.2.8:47832", "http://192.0.2.9:47832"] {
        for host in [&odd, &blank] {
            store
                .saw_host(&host.public(), endpoint, HostSource::Static)
                .unwrap();
        }
    }
    let got = f.snapshot().await;
    let names = |who: &Identity| -> Vec<String> {
        let fp = who.fingerprint().unwrap();
        got.hosts
            .iter()
            .filter(|host| host.fingerprint == fp)
            .map(|host| host.name.clone())
            .collect()
    };
    assert_eq!(names(&odd), ["badname"]);
    assert_eq!(names(&blank), [&blank.fingerprint().unwrap()[..12]]);
}
