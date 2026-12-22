//! The tray dashboard over a temp home: loopback only, Host-checked, TS JSON shape, and a kill
//! switch that changes `dispatch.enabled` and nothing else.

use std::net::{Ipv4Addr, SocketAddr};
use std::path::Path;

use agent_mail_tray::dashboard::{start, switch_dispatch, SwitchError, SwitchSource};
use mail_core::envelope::{Envelope, Message, Origin};
use mail_core::status::{Dispatch, InboxEntry, Mailer, Outbox, Queue, RunEntry, StatusSnapshot};
use mail_core::store::{now_ms, PeerAnswer, Store};
use mail_core::Identity;
use serde_json::{json, Value};

/// A home with one contact, one received message and one queued message.
fn home(dir: &Path) -> std::path::PathBuf {
    let home = dir.join("tray-home");
    std::fs::create_dir_all(&home).unwrap();
    let me = Identity::generate("this-pc").unwrap();
    std::fs::write(
        home.join("identity.json"),
        serde_json::to_string(&me).unwrap(),
    )
    .unwrap();
    let peer = Identity::generate("pc2").unwrap();
    let mut store = Store::open(&home).unwrap();
    store.trust(&peer.public(), None, None).unwrap();
    let message = |from: &Identity, to: &Identity, id: &str, text: &str| Message {
        id: id.into(),
        conversation_id: "00000000-0000-4000-8000-00000000c0de".into(),
        sender: from.fingerprint().unwrap(),
        recipient: to.fingerprint().unwrap(),
        text: text.into(),
        created_at: now_ms(),
        origin: Origin {
            hostname: "pc2".into(),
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
    };
    let received = message(
        &peer,
        &me,
        "00000000-0000-4000-8000-000000000001",
        "build is green",
    )
    .sign(&peer, Envelope::V1_2)
    .unwrap();
    store.receive(&received).unwrap();
    store
        .queue(
            &message(&me, &peer, "00000000-0000-4000-8000-000000000002", "thanks"),
            false,
        )
        .unwrap();
    home
}

async fn get(
    port: u16,
    path: &str,
    host: Option<&str>,
) -> (u16, String, reqwest::header::HeaderMap) {
    let mut request = reqwest::Client::new().get(format!("http://127.0.0.1:{port}{path}"));
    if let Some(host) = host {
        request = request.header("host", host);
    }
    let response = request.send().await.unwrap();
    let (status, headers) = (response.status().as_u16(), response.headers().clone());
    (status, response.text().await.unwrap(), headers)
}

async fn post_dispatch(port: u16, body: &str, action: bool, origin: Option<&str>) -> (u16, String) {
    let mut request = reqwest::Client::new()
        .post(format!("http://127.0.0.1:{port}/api/dispatch"))
        .header("content-type", "application/json")
        .body(body.to_owned());
    if action {
        request = request.header("x-agent-mail-action", "1");
    }
    if let Some(origin) = origin {
        request = request.header("origin", origin);
    }
    let response = request.send().await.unwrap();
    (response.status().as_u16(), response.text().await.unwrap())
}

#[tokio::test]
async fn serves_the_ts_shape_from_mail_db_on_loopback_only() {
    let dir = tempfile::tempdir().unwrap();
    let home = home(dir.path());
    assert!(
        start(home.clone(), SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)))
            .await
            .is_err(),
        "non-loopback bind is refused"
    );
    let (port, _server) = start(home, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();

    let (status, body, _) = get(port, "/api/dashboard", None).await;
    assert_eq!(status, 200);
    let view: Value = serde_json::from_str(&body).unwrap();
    for key in [
        "mode",
        "generated_at",
        "agent",
        "mailbox",
        "wake",
        "agents",
        "remote",
        "local",
        "recent",
        "outbox",
        "log",
        "version",
        "hosts",
        "mailer",
        "dispatch",
        "peers",
    ] {
        assert!(view.get(key).is_some(), "missing {key}");
    }
    assert_eq!(view["agent"]["id"], "this-pc");
    assert_eq!(
        view["mailbox"]["connected"], false,
        "no mailer runs for this temp home"
    );
    assert_eq!(view["remote"]["inbox"]["unread"], 1);
    assert_eq!(view["local"]["pending"], 1);
    assert_eq!(view["recent"][0]["message"]["sender"], "pc2");
    assert_eq!(
        view["recent"][0]["message"]["body"]["text"],
        "build is green"
    );
    assert_eq!(view["recent"][0]["message"]["project"], "demo");
    assert_eq!(view["outbox"][0]["recipient"], "pc2");
    assert_eq!(
        view["dispatch"]["enabled"],
        Value::Null,
        "no policy.json yet"
    );

    let (status, page, headers) = get(port, "/dashboard", None).await;
    assert_eq!(status, 200);
    assert!(page.contains("renderHosts") && page.contains("/api/dashboard"));
    assert!(headers["content-security-policy"]
        .to_str()
        .unwrap()
        .contains("default-src 'none'"));

    for path in ["/dashboard", "/api/dashboard", "/favicon.ico"] {
        assert_eq!(
            get(port, path, Some(&format!("evil.example:{port}")))
                .await
                .0,
            403,
            "{path} needs a loopback Host"
        );
    }
    assert_eq!(get(port, "/health", Some("anything")).await.0, 200);
}

/// What a peer answered, with `name` as its own name and as the sender of its one message.
fn answer(name: &str) -> PeerAnswer {
    PeerAnswer::Snapshot(Box::new(StatusSnapshot {
        name: name.into(),
        version: "0.1.0".into(),
        generated_at: 1,
        mailer: Mailer {
            started_at: 1,
            outbox: Outbox {
                pending: 2,
                failed: 1,
            },
        },
        queue: Queue {
            unread: 4,
            sent: 31,
        },
        dispatch: Dispatch { enabled: true },
        hosts: vec![],
        inbox: vec![InboxEntry {
            sender_name: name.into(),
            created_at: 1,
            project: Some("demo".into()),
            bytes: 120,
            acked: false,
        }],
        runs: vec![RunEntry {
            state: "done".into(),
            outcome: None,
            runner: "claude".into(),
            project_tag: Some("demo".into()),
            started_at: 1,
            finished_at: Some(2),
        }],
    }))
}

#[tokio::test]
async fn the_peers_tab_data_says_how_far_each_stored_answer_can_be_trusted() {
    const MARKUP: &str = "<script>alert(1)</script>";
    let dir = tempfile::tempdir().unwrap();
    let home = home(dir.path());
    let now = now_ms();
    let old = now - 60 * 60_000;
    {
        let store = Store::open(&home).unwrap();
        let pin = |name: &str, answers: &[(PeerAnswer, u64)]| {
            let peer = Identity::generate(name).unwrap().public();
            store.trust(&peer, None, None).unwrap();
            let fp = mail_core::identity::fingerprint(&peer).unwrap();
            for (answer, at) in answers {
                store.record_peer_status(&fp, answer, *at).unwrap();
            }
        };
        pin(MARKUP, &[(answer(MARKUP), now)]);
        pin("silent", &[(answer("silent"), old)]);
        pin(
            "off",
            &[
                (answer("off"), old),
                (PeerAnswer::Unreachable("no answer in time".into()), now),
            ],
        );
        pin("older-build", &[(PeerAnswer::NotSupported, now)]);
        pin("broken", &[(PeerAnswer::Error(MARKUP.into()), now)]);
        pin("removed", &[(answer("removed"), now)]);
    }
    let (port, _server) = start(home.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let peers = || async {
        let (status, body, headers) = get(port, "/api/dashboard", None).await;
        assert_eq!(status, 200);
        assert_eq!(headers["content-type"], "application/json");
        assert_eq!(headers["x-content-type-options"], "nosniff");
        serde_json::from_str::<Value>(&body).unwrap()["peers"]
            .as_array()
            .unwrap()
            .clone()
    };
    for peer in peers().await {
        assert_eq!(
            peer["state"], "not_asked",
            "nobody is asked without a policy"
        );
    }

    let policy = json!({
        "allowed_peers": ["pc2", MARKUP, "silent", "off", "older-build", "broken"],
        "max_bytes": 4096, "forbid_action_requests": true,
    });
    std::fs::write(home.join("policy.json"), policy.to_string()).unwrap();
    let peers = peers().await;
    assert_eq!(peers.len(), 7, "every pinned peer has a row");
    let peer = |name: &str| {
        peers
            .iter()
            .find(|peer| peer["name"] == name)
            .unwrap_or_else(|| panic!("no row for {name}"))
    };
    for (name, state) in [
        (MARKUP, "ok"),
        ("silent", "stale"),
        ("off", "unreachable"),
        ("older-build", "not_supported"),
        ("broken", "error"),
        ("removed", "not_asked"),
        ("pc2", "not_checked"),
    ] {
        assert_eq!(peer(name)["state"], state, "{name}");
    }

    let ok = peer(MARKUP);
    assert_eq!(ok["fetched_at"], mail_core::js::iso(now));
    assert_eq!(ok["snapshot"]["queue"], json!({ "unread": 4, "sent": 31 }));
    assert_eq!(
        ok["snapshot"]["mailer"]["outbox"],
        json!({ "pending": 2, "failed": 1 })
    );
    assert_eq!(ok["snapshot"]["dispatch"]["enabled"], true);
    assert_eq!(ok["snapshot"]["inbox"][0]["sender_name"], MARKUP);
    assert_eq!(ok["snapshot"]["runs"][0]["runner"], "claude");
    assert_eq!(peer("broken")["last_error"], MARKUP);
    assert_eq!(peer("pc2")["checked_at"], Value::Null);

    let off = peer("off");
    assert_eq!(off["last_error"], "no answer in time");
    assert_eq!(off["checked_at"], mail_core::js::iso(now));
    assert_eq!(
        off["fetched_at"],
        mail_core::js::iso(old),
        "the last good snapshot stays, with its own time"
    );
    assert_eq!(off["snapshot"]["name"], "off");

    let (_, page, _) = get(port, "/dashboard", None).await;
    assert!(page.contains("data-filter=\"peers\"") && !page.contains(MARKUP));
    let (status, body, _) = get(port, "/api/dashboard", Some("evil.example")).await;
    assert_eq!((status, body.as_str()), (403, "Forbidden host"));
}

const TURN_ON: &str = r#"{"enabled":true,"confirm":true}"#;
const TURN_OFF: &str = r#"{"enabled":false}"#;

fn write_policy(home: &Path, enabled: bool) {
    let policy = json!({
        "allowed_peers": ["pc2"], "max_bytes": 4096, "forbid_action_requests": true,
        "dispatch": { "enabled": enabled, "peers": {} }
    });
    std::fs::write(home.join("policy.json"), policy.to_string()).unwrap();
}

fn policy_enabled(home: &Path) -> Value {
    let text = std::fs::read_to_string(home.join("policy.json")).unwrap();
    serde_json::from_str::<Value>(&text).unwrap()["dispatch"]["enabled"].clone()
}

fn ledger(home: &Path) -> Vec<Value> {
    std::fs::read_to_string(home.join("ledger.jsonl"))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[tokio::test]
async fn every_dispatch_change_is_logged_and_the_dashboard_shows_the_last_one() {
    let dir = tempfile::tempdir().unwrap();
    let home = home(dir.path());
    write_policy(&home, false);
    let (port, _server) = start(home.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let last_change = || async {
        let body = get(port, "/api/dashboard", None).await.1;
        serde_json::from_str::<Value>(&body).unwrap()["dispatch"]["last_change"].clone()
    };
    assert_eq!(last_change().await, Value::Null, "nothing recorded yet");

    let (status, body) = post_dispatch(port, TURN_ON, true, None).await;
    assert_eq!(status, 200, "{body}");
    let lines = ledger(&home);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0]["tool"], "dispatch:switch");
    assert_eq!(lines[0]["decision"], "enabled");
    assert_eq!(lines[0]["source"], "dashboard");
    assert!(lines[0]["ts"].as_str().unwrap().ends_with('Z'));
    assert_eq!(
        last_change().await,
        json!({ "at": lines[0]["ts"], "enabled": true, "source": "dashboard" })
    );

    assert_eq!(post_dispatch(port, TURN_ON, true, None).await.0, 200);
    assert_eq!(ledger(&home).len(), 1, "no change, no line");

    assert_eq!(
        post_dispatch(port, TURN_OFF, true, None).await.0,
        200,
        "turning off needs no confirmation"
    );
    assert_eq!(policy_enabled(&home), false);
    let lines = ledger(&home);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1]["decision"], "disabled");

    // Other ledger lines and a torn last line don't hide the last change.
    let mut text = std::fs::read_to_string(home.join("ledger.jsonl")).unwrap();
    text.push_str(
        "{\"tool\":\"dispatch\",\"decision\":\"skip: dispatch:switch\"}\n{\"tool\":\"dispatch:sw",
    );
    std::fs::write(home.join("ledger.jsonl"), text).unwrap();
    assert_eq!(
        last_change().await,
        json!({ "at": lines[1]["ts"], "enabled": false, "source": "dashboard" })
    );
}

#[test]
fn the_tray_menu_goes_through_the_same_confirmation_and_record() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path();
    write_policy(home, false);
    let switch = |on, confirmed| switch_dispatch(home, on, confirmed, SwitchSource::Tray);

    assert_eq!(switch(true, false), Err(SwitchError::Unconfirmed));
    assert_eq!(policy_enabled(home), false);
    assert!(ledger(home).is_empty());

    assert_eq!(switch(true, true), Ok(None));
    assert_eq!(policy_enabled(home), true);
    assert_eq!(switch(false, false), Ok(None));
    assert_eq!(policy_enabled(home), false);
    let lines = ledger(home);
    assert_eq!(lines.len(), 2);
    for (line, decision) in lines.iter().zip(["enabled", "disabled"]) {
        assert_eq!(line["source"], "tray");
        assert_eq!(line["decision"], decision);
    }
}

#[tokio::test]
async fn an_unwritable_ledger_blocks_turning_on_but_never_turning_off() {
    let dir = tempfile::tempdir().unwrap();
    let home = home(dir.path());
    // A folder in the file's place can't be opened for appending.
    std::fs::create_dir(home.join("ledger.jsonl")).unwrap();
    let (port, _server) = start(home.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();

    write_policy(&home, false);
    let (status, body) = post_dispatch(port, TURN_ON, true, None).await;
    assert_eq!(status, 409, "{body}");
    assert!(body.contains("ledger.jsonl"), "{body}");
    assert_eq!(policy_enabled(&home), false);

    write_policy(&home, true);
    let (status, body) = post_dispatch(port, TURN_OFF, true, None).await;
    assert_eq!(status, 200, "{body}");
    assert_eq!(policy_enabled(&home), false);
    let reply: Value = serde_json::from_str(&body).unwrap();
    assert!(
        reply["warning"].as_str().unwrap().contains("ledger.jsonl"),
        "{body}"
    );
}

#[tokio::test]
async fn kill_switch_needs_its_header_and_changes_only_dispatch_enabled() {
    let dir = tempfile::tempdir().unwrap();
    let home = home(dir.path());
    let (port, _server) = start(home.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();

    assert_eq!(
        post_dispatch(port, TURN_ON, true, None).await.0,
        409,
        "no policy.json to change"
    );
    let policy = json!({
        "allowed_peers": ["pc2"],
        "max_bytes": 4096,
        "forbid_action_requests": true,
        "dispatch": { "enabled": false, "limits": { "concurrency": 1, "per_peer_per_minute": 2, "timeout_ms": 60000, "budget_usd": 0.25 }, "peers": {} }
    });
    let original = serde_json::to_string_pretty(&policy).unwrap();
    std::fs::write(home.join("policy.json"), &original).unwrap();

    assert_eq!(
        post_dispatch(port, TURN_ON, false, None).await.0,
        403,
        "the custom header is required"
    );
    assert_eq!(
        post_dispatch(port, TURN_ON, true, Some("http://evil.example"))
            .await
            .0,
        403,
        "a foreign Origin is refused"
    );
    assert_eq!(
        post_dispatch(port, r#"{"on":true}"#, true, None).await.0,
        400
    );
    for unconfirmed in [
        r#"{"enabled":true}"#,
        r#"{"enabled":true,"confirm":false}"#,
        r#"{"enabled":true,"confirm":"yes"}"#,
    ] {
        let (status, body) = post_dispatch(port, unconfirmed, true, None).await;
        assert_eq!(
            status, 428,
            "turning on needs a confirmation: {unconfirmed}"
        );
        assert!(body.contains("confirm"), "{body}");
    }
    assert_eq!(
        std::fs::read_to_string(home.join("policy.json")).unwrap(),
        original,
        "refused requests change nothing"
    );
    assert!(
        !home.join("ledger.jsonl").exists(),
        "refused requests log nothing"
    );

    let (status, body) = post_dispatch(
        port,
        TURN_ON,
        true,
        Some(&format!("http://127.0.0.1:{port}")),
    )
    .await;
    assert_eq!(status, 200, "{body}");
    let written = std::fs::read_to_string(home.join("policy.json")).unwrap();
    let mut expected = policy.clone();
    expected["dispatch"]["enabled"] = json!(true);
    assert_eq!(
        serde_json::from_str::<Value>(&written).unwrap(),
        expected,
        "only dispatch.enabled changed"
    );
    assert!(
        written.find("allowed_peers").unwrap() < written.find("dispatch").unwrap(),
        "key order is kept"
    );

    let view: Value = serde_json::from_str(&get(port, "/api/dashboard", None).await.1).unwrap();
    assert_eq!(view["dispatch"]["enabled"], true);
    assert_eq!(view["wake"]["mode"], "on");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_expired_outbox_row_shows_as_expired() {
    let dir = tempfile::tempdir().unwrap();
    let home = home(dir.path());
    Store::open(&home)
        .unwrap()
        .expire("00000000-0000-4000-8000-000000000002", "task_expired: test")
        .unwrap();
    let (port, _server) = start(home, SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .await
        .unwrap();
    let (status, body, _) = get(port, "/api/dashboard", None).await;
    assert_eq!(status, 200);
    let view: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(view["outbox"][0]["status"], "expired");
    assert_eq!(view["outbox"][0]["last_error"], "task_expired: test");
    assert_eq!(view["local"]["pending"], 0);
    assert!(
        view["log"].as_str().unwrap().contains("peer expired"),
        "{}",
        view["log"]
    );
}
