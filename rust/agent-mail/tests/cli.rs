//! The `agent-mail` CLI with in-process mailers, and against the TypeScript peer (`dist/`).
//! Every home is a temp folder and every listener binds 127.0.0.1 on a random port.

use std::collections::BTreeMap;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agent_maild::{start, Config, Mailer};
use serde_json::{json, Value};
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, BufReader};

struct Run {
    code: i32,
    out: Value,
    err: String,
}

fn cli_sync(home: &Path, args: &[&str]) -> Run {
    let output = Command::new(env!("CARGO_BIN_EXE_agent-mail"))
        .arg("--home")
        .arg(home)
        .args(args)
        .env_remove("AGENT_MAIL_HARNESS")
        .env_remove("AGENT_MAIL_AGENT_NAME")
        .env_remove("AGENT_MAIL_MODEL")
        .env_remove("AGENT_MAIL_SESSION")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .output()
        .unwrap();
    Run {
        code: output.status.code().unwrap_or(-1),
        out: serde_json::from_slice(&output.stdout).unwrap_or(Value::Null),
        err: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// `cli_sync` run from `cwd` with extra environment, off the runtime like `cli`.
async fn cli_in(home: &Path, cwd: &Path, env: &[(&str, &str)], args: &[&str]) -> Run {
    let mut command = Command::new(env!("CARGO_BIN_EXE_agent-mail"));
    command
        .arg("--home")
        .arg(home)
        .args(args)
        .current_dir(cwd)
        .env_remove("AGENT_MAIL_HARNESS")
        .env_remove("AGENT_MAIL_AGENT_NAME")
        .env_remove("AGENT_MAIL_MODEL")
        .env_remove("AGENT_MAIL_SESSION")
        .env_remove("CLAUDE_CODE_SESSION_ID");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = tokio::task::spawn_blocking(move || command.output().unwrap())
        .await
        .unwrap();
    Run {
        code: output.status.code().unwrap_or(-1),
        out: serde_json::from_slice(&output.stdout).unwrap_or(Value::Null),
        err: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

/// CLI calls block, and `send` waits on a mailer running on this runtime, so run them off it.
async fn cli(home: &Path, args: &[&str]) -> Run {
    let home = home.to_path_buf();
    let args: Vec<String> = args.iter().map(|arg| arg.to_string()).collect();
    tokio::task::spawn_blocking(move || {
        cli_sync(&home, &args.iter().map(String::as_str).collect::<Vec<_>>())
    })
    .await
    .unwrap()
}

fn node_cli(home: &Path, args: &[&str]) -> Run {
    let cli = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../dist/cli.js");
    assert!(
        cli.exists(),
        "dist/ is missing: run `npm run build` (or `npm run test:rust`) first"
    );
    let output = Command::new("node")
        .arg(cli)
        .arg("--home")
        .arg(home)
        .args(args)
        .env_remove("AGENT_MAIL_HOME")
        .output()
        .unwrap();
    Run {
        code: output.status.code().unwrap_or(-1),
        out: serde_json::from_slice(&output.stdout).unwrap_or(Value::Null),
        err: String::from_utf8_lossy(&output.stderr).into_owned(),
    }
}

fn public_file(dir: &Path, name: &str, identity: &Value) -> PathBuf {
    let path = dir.join(format!("{name}-public.json"));
    let public = json!({ "name": identity["name"], "signing_key": identity["signing_key"], "encryption_key": identity["encryption_key"] });
    std::fs::write(&path, public.to_string()).unwrap();
    path
}

fn allow(home: &Path, peers: &[&str]) {
    let mut policy: Value =
        serde_json::from_str(&std::fs::read_to_string(home.join("policy.json")).unwrap()).unwrap();
    policy["allowed_peers"] = json!(peers);
    std::fs::write(home.join("policy.json"), policy.to_string()).unwrap();
}

async fn mailer(home: &Path, deliver: bool) -> Mailer {
    let mut config = Config::receive_only(
        home.to_path_buf(),
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
    );
    config.deliver = deliver;
    start(config).await.unwrap()
}

struct Pair {
    dir: TempDir,
    alice: PathBuf,
    bob: PathBuf,
    bob_fp: String,
    bob_mailer: Mailer,
}

/// alice and bob pin each other; bob's mailer runs; alice's policy allows bob.
async fn pair() -> Pair {
    let dir = tempfile::tempdir().unwrap();
    let (alice, bob) = (dir.path().join("alice"), dir.path().join("bob"));
    let alice_id = cli(&alice, &["init", "--name", "alice"]).await.out;
    let bob_id = cli(&bob, &["init", "--name", "bob"]).await.out;
    let bob_mailer = mailer(&bob, false).await;
    let bob_fp = bob_id["fingerprint"].as_str().unwrap().to_owned();
    let alice_fp = alice_id["fingerprint"].as_str().unwrap().to_owned();
    let endpoint = format!("http://127.0.0.1:{}", bob_mailer.port);
    let bob_file = public_file(dir.path(), "bob", &bob_id);
    let alice_file = public_file(dir.path(), "alice", &alice_id);
    let trusted = cli(
        &alice,
        &[
            "trust",
            "--file",
            bob_file.to_str().unwrap(),
            "--fingerprint",
            &bob_fp,
            "--endpoint",
            &endpoint,
        ],
    )
    .await;
    assert_eq!(trusted.code, 0, "{}", trusted.err);
    assert_eq!(
        cli(
            &bob,
            &[
                "trust",
                "--file",
                alice_file.to_str().unwrap(),
                "--fingerprint",
                &alice_fp
            ]
        )
        .await
        .code,
        0
    );
    assert_eq!(cli(&alice, &["policy", "init"]).await.out["created"], true);
    allow(&alice, &["bob"]);
    Pair {
        dir,
        alice,
        bob,
        bob_fp,
        bob_mailer,
    }
}

async fn wait_for(mut done: impl FnMut() -> bool) {
    let started = Instant::now();
    while !done() {
        assert!(
            started.elapsed() < Duration::from_secs(15),
            "timed out waiting"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_while_the_mailer_is_down_then_drained() {
    let p = pair().await;
    let queued = cli(
        &p.alice,
        &["send", "bob", "--text", "first", "--project", "demo"],
    )
    .await;
    assert_eq!(queued.code, 2, "{}", queued.err);
    assert_eq!(queued.out["status"], "queued");
    assert!(queued.out["error"]
        .as_str()
        .unwrap()
        .contains("not running"));
    assert_eq!(cli(&p.alice, &["status"]).await.out["pending"], 1);

    let _alice_mailer = mailer(&p.alice, true).await;
    let alice = p.alice.clone();
    wait_for(|| cli_sync(&alice, &["status"]).out["pending"] == 0).await;
    let inbox = cli(&p.bob, &["inbox"]).await.out;
    assert_eq!(inbox[0]["text"], "first");
    assert_eq!(
        inbox[0]["project"], "demo",
        "Rust to Rust keeps the 1.2 tag"
    );

    let sent = cli(
        &p.alice,
        &[
            "send",
            &p.bob_fp,
            "--text",
            "second",
            "--message-id",
            "00000000-0000-4000-8000-0000000000b2",
        ],
    )
    .await;
    assert_eq!(sent.code, 0, "{} {}", sent.out, sent.err);
    assert_eq!(sent.out["status"], "delivered");
    let again = cli(
        &p.alice,
        &[
            "send",
            "bob",
            "--text",
            "second",
            "--message-id",
            "00000000-0000-4000-8000-0000000000b2",
        ],
    )
    .await;
    assert_eq!(
        (again.code, again.out["status"].clone()),
        (0, json!("delivered")),
        "a retry of a delivered id is a no-op"
    );
    let clash = cli(
        &p.alice,
        &[
            "send",
            "bob",
            "--text",
            "other",
            "--message-id",
            "00000000-0000-4000-8000-0000000000b2",
        ],
    )
    .await;
    assert_eq!(clash.code, 1);
    assert!(clash.err.contains("already used"), "{}", clash.err);
    assert_eq!(
        cli(&p.bob, &["inbox"]).await.out.as_array().unwrap().len(),
        2
    );
    assert_eq!(cli(&p.alice, &["status"]).await.out["sent"], 2);

    let id = "00000000-0000-4000-8000-0000000000b2";
    let unknown = cli(&p.bob, &["ack", id, "--sender", "carol"]).await;
    assert_eq!(unknown.code, 1);
    assert!(unknown.err.contains("carol"), "{}", unknown.err);
    let acked = cli(&p.bob, &["ack", id, "--sender", "Alice"]).await;
    assert_eq!(acked.code, 0, "{}", acked.err);
    let left = cli(&p.bob, &["inbox"]).await.out;
    assert_eq!(left.as_array().unwrap().len(), 1);
    assert_eq!(left[0]["text"], "first");

    cli(&p.bob, &["policy", "init"]).await;
    allow(&p.bob, &["alice"]);
    let first = left[0]["id"].as_str().unwrap();
    let reply = |sender| {
        [
            "reply",
            "--sender",
            sender,
            "--message-id",
            first,
            "--text",
            "got it",
            "--wait-ms",
            "0",
        ]
    };
    let unknown = cli(&p.bob, &reply("carol")).await;
    assert_eq!(unknown.code, 1);
    assert!(unknown.err.contains("carol"), "{}", unknown.err);
    assert_eq!(cli(&p.bob, &["status"]).await.out["pending"], 0);
    // Bob's mailer only receives, so his reply stays queued.
    let replied = cli(&p.bob, &reply("Alice")).await;
    assert_eq!(replied.code, 2, "{}", replied.err);
    assert_eq!(replied.out["status"], "queued");
    assert_eq!(cli(&p.bob, &["status"]).await.out["pending"], 1);
    drop(p.bob_mailer);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_task_for_a_peer_with_no_endpoint_still_expires() {
    let dir = tempfile::tempdir().unwrap();
    let (alice, nowhere) = (dir.path().join("alice"), dir.path().join("nowhere"));
    let alice_id = cli(&alice, &["init", "--name", "alice"]).await.out;
    let nowhere_id = cli(&nowhere, &["init", "--name", "nowhere"]).await.out;
    let nowhere_fp = nowhere_id["fingerprint"].as_str().unwrap().to_owned();
    let nowhere_file = public_file(dir.path(), "nowhere", &nowhere_id);
    // Pinned without an address, and no scan has seen it: the mailer has no endpoint to try.
    let trusted = cli(
        &alice,
        &[
            "trust",
            "--file",
            nowhere_file.to_str().unwrap(),
            "--fingerprint",
            &nowhere_fp,
        ],
    )
    .await;
    assert_eq!(trusted.code, 0, "{}", trusted.err);

    let old = mail_core::envelope::Message {
        id: "00000000-0000-4000-8000-00000000e0f0".into(),
        conversation_id: "00000000-0000-4000-8000-00000000e0f1".into(),
        sender: alice_id["fingerprint"].as_str().unwrap().to_owned(),
        recipient: nowhere_fp,
        text: "a task nobody can reach".into(),
        created_at: mail_core::store::now_ms() - mail_core::outbox::TASK_HOLD_LIMIT_MS - 60_000,
        origin: mail_core::send::local_origin(),
        agent: None,
        to_session: None,
        hop: None,
        auto_reply: None,
        in_reply_to: None,
        project: None,
        checkout: None,
        intent: Some(mail_core::envelope::Intent::Task),
        signature: String::new(),
    };
    mail_core::store::Store::open(&alice)
        .unwrap()
        .queue(&old, true)
        .unwrap();

    let _alice_mailer = mailer(&alice, true).await;
    let home = alice.clone();
    wait_for(move || {
        matches!(
            mail_core::store::Store::open(&home)
                .unwrap()
                .delivery("00000000-0000-4000-8000-00000000e0f0")
                .unwrap(),
            Some(mail_core::outbox::Delivery::Expired { .. })
        )
    })
    .await;
    let state = mail_core::store::Store::open(&alice)
        .unwrap()
        .delivery("00000000-0000-4000-8000-00000000e0f0")
        .unwrap()
        .unwrap();
    assert!(
        serde_json::to_string(&state)
            .unwrap()
            .contains("task_expired: the peer stayed unreachable"),
        "{state:?}"
    );
    assert_eq!(cli(&alice, &["status"]).await.out["pending"], 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn policy_refuses_before_anything_is_queued() {
    let p = pair().await;
    let token = format!("gh{}_{}", "p", "a".repeat(36));
    let secret = cli(
        &p.alice,
        &["send", "bob", "--text", &format!("use {token}")],
    )
    .await;
    assert_eq!(secret.code, 1);
    assert!(secret.err.contains("secret"), "{}", secret.err);

    allow(&p.alice, &["somebody-else"]);
    let unlisted = cli(&p.alice, &["send", "bob", "--text", "hi"]).await;
    assert_eq!(unlisted.code, 1);
    assert!(unlisted.err.contains("allowed_peers"), "{}", unlisted.err);

    std::fs::remove_file(p.alice.join("policy.json")).unwrap();
    let no_policy = cli(&p.alice, &["send", "bob", "--text", "hi"]).await;
    assert_eq!(no_policy.code, 1);
    assert!(no_policy.err.contains("policy init"), "{}", no_policy.err);

    assert_eq!(
        cli(&p.alice, &["status"]).await.out["pending"],
        0,
        "nothing was queued"
    );
    let _ = p.dir;
}

const TS_LISTEN: &str = r#"
const { loadIdentity, fingerprint } = await import(process.env.DIST + "/peer/identity.js");
const { Peer } = await import(process.env.DIST + "/peer/peer.js");
const identity = loadIdentity(process.env.TS_HOME);
const peer = new Peer(identity, process.env.TS_HOME, { tailscale: false });
const listener = await peer.listen({ port: 0, bind: "127.0.0.1", discovery: false });
console.log(JSON.stringify({ fingerprint: fingerprint(identity), port: listener.port }));
process.stdin.on("end", async () => { await listener.close(); process.exit(0); });
process.stdin.resume();
"#;

/// Starts a TS listener on an existing TS home; returns the child and its port.
async fn ts_listener(home: &Path) -> (tokio::process::Child, u16) {
    let dist = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../dist");
    let mut child = tokio::process::Command::new("node")
        .args(["--input-type=module", "-e", TS_LISTEN])
        .env(
            "DIST",
            format!("file:///{}", dist.to_string_lossy().replace('\\', "/")),
        )
        .env("TS_HOME", home)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let started: Value = serde_json::from_str(&lines.next_line().await.unwrap().unwrap()).unwrap();
    (child, started["port"].as_u64().unwrap() as u16)
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_delivers_to_a_typescript_peer_and_drops_the_project_tag() {
    let p = pair().await;
    let ts = p.dir.path().join("ts");
    let ts_id = node_cli(&ts, &["init", "--name", "tspeer"]);
    assert_eq!(ts_id.code, 0, "{}", ts_id.err);
    let ts_id = node_cli(&ts, &["identity"]).out;
    let (_listener, port) = ts_listener(&ts).await;

    let alice_id = cli(&p.alice, &["identity"]).await.out;
    let alice_file = public_file(p.dir.path(), "alice", &alice_id);
    assert_eq!(
        node_cli(
            &ts,
            &[
                "trust",
                "--file",
                alice_file.to_str().unwrap(),
                "--fingerprint",
                alice_id["fingerprint"].as_str().unwrap()
            ]
        )
        .code,
        0
    );
    let ts_file = public_file(p.dir.path(), "tspeer", &ts_id);
    let ts_fp = ts_id["fingerprint"].as_str().unwrap();
    let endpoint = format!("http://127.0.0.1:{port}");
    assert_eq!(
        cli(
            &p.alice,
            &[
                "trust",
                "--file",
                ts_file.to_str().unwrap(),
                "--fingerprint",
                ts_fp,
                "--endpoint",
                &endpoint
            ]
        )
        .await
        .code,
        0
    );
    allow(&p.alice, &["bob", "tspeer"]);

    let _alice_mailer = mailer(&p.alice, true).await;
    let sent = cli(
        &p.alice,
        &[
            "send",
            "tspeer",
            "--text",
            "hello TS from Rust",
            "--project",
            "demo",
            "--session",
            "s-1",
        ],
    )
    .await;
    assert_eq!(sent.code, 0, "{} {}", sent.out, sent.err);
    assert_eq!(sent.out["status"], "delivered");
    assert_eq!(
        sent.out["envelope_downgraded"], true,
        "TS lists only agent-mail/1.1"
    );

    let inbox = node_cli(&ts, &["inbox"]).out;
    assert_eq!(inbox[0]["text"], "hello TS from Rust");
    assert_eq!(inbox[0]["agent"]["session_id"], "s-1");
    assert!(inbox[0].get("project").is_none());

    // agent-mail/1.3: a task is held for a peer that can't take it, never sent as a plain message.
    let task = cli(
        &p.alice,
        &[
            "send",
            "tspeer",
            "--text",
            "do this",
            "--intent",
            "task",
            "--wait-ms",
            "3000",
        ],
    )
    .await;
    assert_eq!(task.code, 2, "{} {}", task.out, task.err);
    assert_eq!(task.out["status"], "queued");
    assert!(
        task.out["error"]
            .as_str()
            .unwrap_or("")
            .contains("task held"),
        "{}",
        task.out
    );
    assert_eq!(
        node_cli(&ts, &["inbox"]).out.as_array().unwrap().len(),
        1,
        "nothing else arrived"
    );

    // A task held past the limit stops retrying and reports why.
    let identity = mail_core::Identity::load(&p.alice).unwrap();
    let old = mail_core::envelope::Message {
        id: "00000000-0000-4000-8000-00000000e0e0".into(),
        conversation_id: "00000000-0000-4000-8000-00000000e0e1".into(),
        sender: identity.fingerprint().unwrap(),
        recipient: ts_fp.into(),
        text: "an old task".into(),
        created_at: mail_core::store::now_ms() - mail_core::outbox::TASK_HOLD_LIMIT_MS - 60_000,
        origin: mail_core::send::local_origin(),
        agent: None,
        to_session: None,
        hop: None,
        auto_reply: None,
        in_reply_to: None,
        project: None,
        checkout: None,
        intent: Some(mail_core::envelope::Intent::Task),
        signature: String::new(),
    };
    mail_core::store::Store::open(&p.alice)
        .unwrap()
        .queue(&old, true)
        .unwrap();
    cli(&p.alice, &["flush"]).await;
    let alice = p.alice.clone();
    wait_for(move || {
        matches!(
            mail_core::store::Store::open(&alice)
                .unwrap()
                .delivery("00000000-0000-4000-8000-00000000e0e0")
                .unwrap(),
            Some(mail_core::outbox::Delivery::Expired { .. })
        )
    })
    .await;
    let state = mail_core::store::Store::open(&p.alice)
        .unwrap()
        .delivery("00000000-0000-4000-8000-00000000e0e0")
        .unwrap()
        .unwrap();
    assert!(
        serde_json::to_string(&state)
            .unwrap()
            .contains("task_expired: the peer never accepted agent-mail/1.3"),
        "the peer answered 1.1, and the full reason is kept: {state:?}"
    );
    assert_eq!(
        node_cli(&ts, &["inbox"]).out.as_array().unwrap().len(),
        1,
        "the old task never arrived"
    );

    // A peer whose endpoint never answers: the reason says so instead of blaming its version.
    let ghost = p.dir.path().join("ghost");
    let ghost_id = cli(&ghost, &["init", "--name", "ghost"]).await.out;
    let ghost_file = public_file(p.dir.path(), "ghost", &ghost_id);
    let ghost_fp = ghost_id["fingerprint"].as_str().unwrap().to_owned();
    assert_eq!(
        cli(
            &p.alice,
            &[
                "trust",
                "--file",
                ghost_file.to_str().unwrap(),
                "--fingerprint",
                &ghost_fp,
                "--endpoint",
                "http://127.0.0.1:9"
            ]
        )
        .await
        .code,
        0
    );
    let mut lost = old.clone();
    lost.id = "00000000-0000-4000-8000-00000000e0e2".into();
    lost.conversation_id = "00000000-0000-4000-8000-00000000e0e3".into();
    lost.recipient = ghost_fp;
    mail_core::store::Store::open(&p.alice)
        .unwrap()
        .queue(&lost, true)
        .unwrap();
    cli(&p.alice, &["flush"]).await;
    let alice = p.alice.clone();
    wait_for(move || {
        matches!(
            mail_core::store::Store::open(&alice)
                .unwrap()
                .delivery("00000000-0000-4000-8000-00000000e0e2")
                .unwrap(),
            Some(mail_core::outbox::Delivery::Expired { .. })
        )
    })
    .await;
    let state = mail_core::store::Store::open(&p.alice)
        .unwrap()
        .delivery("00000000-0000-4000-8000-00000000e0e2")
        .unwrap()
        .unwrap();
    assert!(
        serde_json::to_string(&state)
            .unwrap()
            .contains("the peer stayed unreachable"),
        "{state:?}"
    );
}

/// Listens on `port` in front of a mailer: answers `GET /capabilities` with `capabilities` (a status
/// line and a body) when given, and passes everything else through.
fn front(port: u16, mailer_port: u16, capabilities: Option<(&'static str, &'static str)>) {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, port)).unwrap();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let mut client = client.unwrap();
            std::thread::spawn(move || {
                let mut head = [0u8; 4096];
                let read = client.read(&mut head).unwrap_or(0);
                if let (Some((status, body)), true) =
                    (capabilities, head.starts_with(b"GET /capabilities"))
                {
                    let length = body.len();
                    let _ = write!(
                        client,
                        "HTTP/1.1 {status}\r\ncontent-length: {length}\r\nconnection: close\r\n\r\n{body}"
                    );
                    return;
                }
                let mut mailer = TcpStream::connect((Ipv4Addr::LOCALHOST, mailer_port)).unwrap();
                mailer.write_all(&head[..read]).unwrap();
                let (mut from, mut to) = (client.try_clone().unwrap(), mailer.try_clone().unwrap());
                std::thread::spawn(move || std::io::copy(&mut from, &mut to));
                let _ = std::io::copy(&mut mailer, &mut client);
            });
        }
    });
}

/// A loopback port nothing listens on, saved as bob's address in alice's store.
fn move_bob_to_a_closed_port(p: &Pair) -> u16 {
    let port = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    mail_core::store::Store::open(&p.alice)
        .unwrap()
        .set_contact_endpoint(&p.bob_fp, &format!("http://127.0.0.1:{port}"))
        .unwrap();
    port
}

const TAGGED: &str = "00000000-0000-4000-8000-00000000d059";

/// alice sends bob a message with a 1.2 project tag.
async fn send_tagged(p: &Pair) -> Run {
    cli(
        &p.alice,
        &[
            "send",
            "bob",
            "--text",
            "tagged",
            "--project",
            "demo",
            "--message-id",
            TAGGED,
        ],
    )
    .await
}

async fn flush_until_delivered(p: &Pair) -> Value {
    cli(&p.alice, &["flush"]).await;
    let alice = p.alice.clone();
    wait_for(move || cli_sync(&alice, &["status"]).out["pending"] == 0).await;
    let state = mail_core::store::Store::open(&p.alice)
        .unwrap()
        .delivery(TAGGED)
        .unwrap()
        .unwrap();
    serde_json::to_value(state).unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn queued_for_an_unreachable_peer_keeps_the_project_tag() {
    let p = pair().await;
    let port = move_bob_to_a_closed_port(&p);
    let _alice_mailer = mailer(&p.alice, true).await;
    let queued = send_tagged(&p).await;
    assert_eq!(queued.code, 2, "{} {}", queued.out, queued.err);
    assert_eq!(queued.out["attempts"], 1, "{}", queued.out);

    front(port, p.bob_mailer.port, None);
    let delivered = flush_until_delivered(&p).await;
    assert_eq!(delivered["status"], "delivered");
    assert!(
        delivered
            .get("envelope_downgraded")
            .is_none_or(|v| v == false),
        "{delivered}"
    );
    let inbox = cli(&p.bob, &["inbox"]).await.out;
    assert_eq!(inbox[0]["project"], "demo", "{inbox}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_server_error_from_capabilities_is_not_a_1_0_peer() {
    let p = pair().await;
    let port = move_bob_to_a_closed_port(&p);
    front(
        port,
        p.bob_mailer.port,
        Some(("503 Service Unavailable", "")),
    );
    let _alice_mailer = mailer(&p.alice, true).await;
    let queued = send_tagged(&p).await;
    assert_eq!(queued.code, 2, "{} {}", queued.out, queued.err);
    let rows = mail_core::store::Store::open(&p.alice)
        .unwrap()
        .due_outbox(u64::MAX >> 1, 10)
        .unwrap();
    assert_eq!(rows[0].message.project.as_deref(), Some("demo"));
    assert!(rows[0].message.signature.is_empty(), "not signed yet");
    assert_eq!(cli(&p.bob, &["inbox"]).await.out, json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_2xx_from_capabilities_is_not_a_1_0_peer() {
    for answer in [
        ("200 OK", "<html>proxy</html>"),
        ("200 OK", "{}"),
        ("200 OK", r#"{"envelope":"agent-mail/1.2"}"#),
        ("200 OK", r#"{"envelope":[1,2]}"#),
    ] {
        let p = pair().await;
        let port = move_bob_to_a_closed_port(&p);
        front(port, p.bob_mailer.port, Some(answer));
        let _alice_mailer = mailer(&p.alice, true).await;
        let queued = send_tagged(&p).await;
        assert_eq!(queued.code, 2, "{answer:?}: {} {}", queued.out, queued.err);
        let rows = mail_core::store::Store::open(&p.alice)
            .unwrap()
            .due_outbox(u64::MAX >> 1, 10)
            .unwrap();
        assert_eq!(
            rows[0].message.project.as_deref(),
            Some("demo"),
            "{answer:?}"
        );
        assert!(
            rows[0].message.signature.is_empty(),
            "{answer:?}: not signed yet"
        );
        assert_eq!(cli(&p.bob, &["inbox"]).await.out, json!([]), "{answer:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_definite_1_0_answer_still_downgrades() {
    for answer in [
        ("404 Not Found", ""),
        ("200 OK", r#"{"envelope":["agent-mail/1"]}"#),
        ("200 OK", r#"{"envelope":[]}"#),
    ] {
        let p = pair().await;
        let port = move_bob_to_a_closed_port(&p);
        front(port, p.bob_mailer.port, Some(answer));
        let _alice_mailer = mailer(&p.alice, true).await;
        let sent = send_tagged(&p).await;
        assert_eq!(sent.code, 0, "{answer:?}: {} {}", sent.out, sent.err);
        assert_eq!(sent.out["envelope_downgraded"], true, "{answer:?}");
        let inbox = cli(&p.bob, &["inbox"]).await.out;
        assert_eq!(inbox[0]["text"], "tagged");
        assert!(inbox[0].get("project").is_none(), "{answer:?}: {inbox}");
    }
}

/// File name -> contents for every JSON file under the TS store areas.
fn snapshot(home: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut files = BTreeMap::new();
    for area in ["contacts", "inbox", "acked", "outbox", "sent"] {
        if let Ok(entries) = std::fs::read_dir(home.join(area)) {
            for entry in entries.flatten() {
                files.insert(
                    format!("{area}/{}", entry.file_name().to_string_lossy()),
                    std::fs::read(entry.path()).unwrap(),
                );
            }
        }
    }
    files
}

#[tokio::test(flavor = "multi_thread")]
async fn migrate_imports_a_typescript_store_once_and_leaves_it_untouched() {
    let dir = tempfile::tempdir().unwrap();
    let (x, y) = (dir.path().join("x"), dir.path().join("y"));
    assert_eq!(node_cli(&x, &["init", "--name", "x"]).code, 0);
    assert_eq!(node_cli(&y, &["init", "--name", "y"]).code, 0);
    let (x_id, y_id) = (
        node_cli(&x, &["identity"]).out,
        node_cli(&y, &["identity"]).out,
    );
    let (x_fp, y_fp) = (
        x_id["fingerprint"].as_str().unwrap(),
        y_id["fingerprint"].as_str().unwrap(),
    );
    let (listener, port) = ts_listener(&y).await;
    let endpoint = format!("http://127.0.0.1:{port}");
    assert_eq!(
        node_cli(
            &x,
            &[
                "trust",
                "--file",
                public_file(dir.path(), "y", &y_id).to_str().unwrap(),
                "--fingerprint",
                y_fp,
                "--endpoint",
                &endpoint
            ]
        )
        .code,
        0
    );
    assert_eq!(
        node_cli(
            &y,
            &[
                "trust",
                "--file",
                public_file(dir.path(), "x", &x_id).to_str().unwrap(),
                "--fingerprint",
                x_fp
            ]
        )
        .code,
        0
    );

    let quiet = ["--no-tailscale", "--timeout", "50"];
    let delivered = node_cli(
        &x,
        &[&["send", "y", "--text", "delivered by TS"][..], &quiet[..]].concat(),
    );
    assert_eq!(delivered.code, 0, "{}", delivered.err);
    let read = node_cli(
        &x,
        &[&["send", "y", "--text", "read by y"][..], &quiet[..]].concat(),
    );
    assert_eq!(read.code, 0);
    assert_eq!(
        node_cli(
            &y,
            &[
                "ack",
                read.out["message_id"].as_str().unwrap(),
                "--sender",
                x_fp
            ]
        )
        .code,
        0
    );
    drop(listener);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let queued = node_cli(
        &x,
        &[&["send", "y", "--text", "still queued"][..], &quiet[..]].concat(),
    );
    assert_eq!(queued.code, 2, "y is down, so this stays in x's outbox");

    let (x_before, y_before) = (snapshot(&x), snapshot(&y));
    let first = cli(&x, &["migrate"]).await;
    assert_eq!(first.code, 0, "{}", first.err);
    assert_eq!(first.out["contacts"]["imported"], 1);
    assert_eq!(first.out["sent"]["imported"], 2);
    assert_eq!(first.out["outbox"]["imported"], 1);
    let y_report = cli(&y, &["migrate"]).await.out;
    assert_eq!(
        (
            y_report["inbox"]["imported"].clone(),
            y_report["acked"]["imported"].clone()
        ),
        (json!(2), json!(1))
    );

    let again = cli(&x, &["migrate"]).await.out;
    for area in ["contacts", "inbox", "acked", "outbox", "sent"] {
        assert_eq!(
            again[area]["imported"], 0,
            "second run imports nothing new in {area}"
        );
        assert!(again[area]["invalid"].as_array().unwrap().is_empty());
    }
    assert_eq!(snapshot(&x), x_before, "x's JSON store is unchanged");
    assert_eq!(snapshot(&y), y_before, "y's JSON store is unchanged");

    let status = cli(&x, &["status"]).await.out;
    assert_eq!(
        (status["pending"].clone(), status["sent"].clone()),
        (json!(1), json!(2))
    );
    let inbox = cli(&y, &["inbox"]).await.out;
    assert_eq!(
        inbox.as_array().unwrap().len(),
        1,
        "the acked message stays read"
    );
    assert_eq!(inbox[0]["text"], "delivered by TS");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_second_mailer_on_the_same_home_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("solo");
    assert_eq!(cli(&home, &["init", "--name", "solo"]).await.code, 0);
    let first = mailer(&home, true).await;
    let mut config = Config::receive_only(home.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
    config.deliver = true;
    let second = start(config).await;
    assert!(second.is_err(), "two mailers would both drain one outbox");
    assert_eq!(cli(&home, &["status"]).await.out["mailer_running"], true);
    drop(first);
}

#[tokio::test(flavor = "multi_thread")]
async fn identity_output_can_be_passed_straight_to_trust() {
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    assert_eq!(cli(&a, &["init", "--name", "a"]).await.code, 0);
    let identity = cli(&b, &["init", "--name", "b"]).await.out;
    let file = dir.path().join("b-identity.json");
    std::fs::write(&file, identity.to_string()).unwrap();
    let fp = identity["fingerprint"].as_str().unwrap();
    let trusted = cli(
        &a,
        &[
            "trust",
            "--file",
            file.to_str().unwrap(),
            "--fingerprint",
            fp,
        ],
    )
    .await;
    assert_eq!(trusted.code, 0, "{}", trusted.err);
    std::fs::write(&file, json!({ "name": "b", "signing_key": identity["signing_key"], "encryption_key": identity["encryption_key"], "extra": 1 }).to_string()).unwrap();
    assert_eq!(
        cli(
            &a,
            &[
                "trust",
                "--file",
                file.to_str().unwrap(),
                "--fingerprint",
                fp
            ]
        )
        .await
        .code,
        1,
        "other fields are still refused"
    );
    let wrong = "0".repeat(64);
    std::fs::write(&file, identity.to_string()).unwrap();
    assert_eq!(
        cli(
            &a,
            &[
                "trust",
                "--file",
                file.to_str().unwrap(),
                "--fingerprint",
                &wrong
            ]
        )
        .await
        .code,
        1,
        "fingerprint must match"
    );
}

fn git_repo(dir: &Path, origin: &str) {
    std::fs::create_dir_all(dir).unwrap();
    for args in [
        vec!["init", "-q"],
        vec![
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.invalid",
            "commit",
            "-q",
            "--allow-empty",
            "-m",
            "root",
        ],
        vec!["remote", "add", "origin", origin],
    ] {
        let status = Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(&args)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn rust_to_rust_carries_the_checkout_intent_and_claude_session() {
    let p = pair().await;
    let repo = p.dir.path().join("repos").join("app");
    git_repo(&repo, "git@github.com:Owner/App.git");
    let sub = repo.join("src");
    std::fs::create_dir_all(&sub).unwrap();
    let _alice_mailer = mailer(&p.alice, true).await;
    let sent = cli_in(
        &p.alice,
        &sub,
        &[("CLAUDE_CODE_SESSION_ID", "cc-session-1")],
        &[
            "send",
            "bob",
            "--text",
            "look at this",
            "--checkout",
            "auto",
            "--intent",
            "notify",
            "--harness",
            "claude",
        ],
    )
    .await;
    assert_eq!(sent.code, 0, "{} {}", sent.out, sent.err);
    assert_eq!(sent.out["status"], "delivered");
    assert!(
        sent.out
            .get("envelope_downgraded")
            .is_none_or(|v| v == false),
        "bob takes 1.3: {}",
        sent.out
    );

    let inbox = cli(&p.bob, &["inbox"]).await.out;
    let message = &inbox[0];
    assert_eq!(message["intent"], "notify");
    assert_eq!(message["checkout"]["origin"], "github.com/owner/app");
    assert_eq!(message["checkout"]["name"], "app");
    assert_eq!(message["checkout"]["roots"].as_array().unwrap().len(), 1);
    assert_eq!(message["agent"]["session_id"], "cc-session-1");
    let text = message.to_string();
    assert!(
        !text.contains(&*repo.to_string_lossy().replace('\\', "\\\\")),
        "no path leaves the PC"
    );

    let outside = cli_in(
        &p.alice,
        p.dir.path(),
        &[],
        &["send", "bob", "--text", "x", "--checkout", "auto"],
    )
    .await;
    assert_ne!(
        outside.code, 0,
        "--checkout auto outside a checkout is an error"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn another_harness_started_from_a_claude_shell_sends_no_claude_session_id() {
    let p = pair().await;
    let _alice_mailer = mailer(&p.alice, true).await;
    let sent = cli_in(
        &p.alice,
        p.dir.path(),
        &[("CLAUDE_CODE_SESSION_ID", "cc-parent")],
        &["send", "bob", "--text", "from codex", "--harness", "codex"],
    )
    .await;
    assert_eq!(sent.out["status"], "delivered", "{} {}", sent.out, sent.err);
    let inbox = cli(&p.bob, &["inbox"]).await.out;
    let message = inbox
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["text"] == "from codex")
        .unwrap();
    assert_eq!(message["agent"]["harness"], "codex");
    assert!(message["agent"].get("session_id").is_none(), "{message}");
}

#[test]
fn policy_check_warns_when_live_has_no_checkout_roots() {
    let home = TempDir::new().unwrap();
    assert_eq!(
        cli_sync(home.path(), &["policy", "init"]).out["created"],
        true
    );
    let quiet = cli_sync(home.path(), &["policy", "check"]);
    assert_eq!(quiet.out["ok"], true, "{}", quiet.err);
    assert!(quiet.out.get("warnings").is_none(), "{}", quiet.out);
    let path = home.path().join("policy.json");
    let mut policy: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    policy["dispatch"]["live"] = json!({ "enabled": true });
    std::fs::write(&path, policy.to_string()).unwrap();
    let warned = cli_sync(home.path(), &["policy", "check"]);
    assert_eq!(warned.code, 0, "{}", warned.err);
    assert_eq!(warned.out["ok"], true);
    assert!(
        warned.out["warnings"][0]
            .as_str()
            .is_some_and(|warning| warning.contains("checkout_roots")),
        "{}",
        warned.out
    );
}
