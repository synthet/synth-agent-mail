//! `agent-mail/1 status` packets (docs/specs/peer-status/spec.md, PS-1 and PS-3).

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine;
use hkdf::Hkdf;
use mail_core::envelope::Envelope;
use mail_core::status::{
    build_request, open_response, seal_response, verify_request, Dispatch, HostEntry, InboxEntry,
    Mailer, Outbox, Queue, Requester, RunEntry, StatusSnapshot, MAX_HOSTS, MAX_INBOX,
    MAX_REQUEST_BYTES, MAX_RUNS,
};
use mail_core::store::Store;
use mail_core::{
    receipt, seal, unseal, verify_receipt, Error, Identity, Message, Packet, PublicIdentity,
};
use serde_json::{json, Value};
use sha2::Sha256;
use x25519_dalek::{PublicKey, StaticSecret};

const NOW: u64 = 1_797_600_000_000;
const SKEW: u64 = 300_000;
const ALICE_ENCRYPTION_SEED: [u8; 32] = [2; 32];
const MARKER: &str = "MARKER-do-not-leak";

/// Alice asks, Bob answers.
fn alice() -> Identity {
    Identity::from_seeds("alice", [1; 32], ALICE_ENCRYPTION_SEED)
}

fn bob() -> Identity {
    Identity::from_seeds("bob", [3; 32], [4; 32])
}

fn mallory() -> Identity {
    Identity::from_seeds("mallory", [5; 32], [6; 32])
}

fn pins(who: &Identity) -> impl Fn(&str) -> Option<PublicIdentity> {
    let (fp, public) = (who.fingerprint().unwrap(), who.public());
    move |asked: &str| (asked == fp).then(|| public.clone())
}

fn body(packet: &Packet) -> Vec<u8> {
    serde_json::to_vec(packet).unwrap()
}

fn value(packet: &Packet) -> Value {
    serde_json::to_value(packet).unwrap()
}

/// Changes a packet's payload and signs it again as `signer`.
fn resigned(packet: &Packet, signer: &Identity, change: impl FnOnce(&mut Value)) -> Packet {
    let mut payload: Value = serde_json::from_str(&packet.payload).unwrap();
    change(&mut payload);
    let payload = payload.to_string();
    let signature = signer.sign(payload.as_bytes()).unwrap();
    Packet { payload, signature }
}

fn snapshot() -> StatusSnapshot {
    StatusSnapshot {
        name: "bob".into(),
        version: "0.4.0".into(),
        generated_at: NOW,
        mailer: Mailer {
            started_at: NOW - 1000,
            outbox: Outbox {
                pending: 1,
                failed: 2,
            },
        },
        queue: Queue { unread: 3, sent: 4 },
        dispatch: Dispatch { enabled: false },
        hosts: vec![HostEntry {
            name: "alice".into(),
            fingerprint: alice().fingerprint().unwrap(),
            last_seen: NOW,
        }],
        inbox: vec![InboxEntry {
            sender_name: "alice".into(),
            created_at: NOW,
            project: Some("agent-mail".into()),
            bytes: 12,
            acked: true,
        }],
        runs: vec![RunEntry {
            state: "failed".into(),
            outcome: Some("no_workspace_folder".into()),
            runner: "claude".into(),
            project_tag: None,
            started_at: NOW,
            finished_at: None,
        }],
    }
}

fn requester() -> Requester {
    let request = build_request(&alice(), &bob().public(), NOW).unwrap();
    verify_request(&bob(), &body(&request.packet), pins(&alice()), NOW).unwrap()
}

/// Bob's sealed answer to Alice, and the nonce from the request.
fn response() -> (Packet, String) {
    let requester = requester();
    let packet = seal_response(&bob(), &requester, &snapshot(), NOW).unwrap();
    (packet, requester.nonce)
}

fn message(text: &str) -> Message {
    Message::parse_unsigned(
        json!({
            "id": "11111111-1111-4111-8111-111111111111",
            "conversation_id": "22222222-2222-4222-8222-222222222222",
            "sender": bob().fingerprint().unwrap(),
            "recipient": alice().fingerprint().unwrap(),
            "text": text,
            "created_at": NOW,
            "origin": {"hostname": "bob", "platform": "win32", "arch": "x64", "addresses": []},
        }),
        Envelope::V1_1,
    )
    .unwrap()
    .sign(&bob(), Envelope::V1_1)
    .unwrap()
}

#[test]
fn request_round_trip_returns_the_pinned_requester() {
    let request = build_request(&alice(), &bob().public(), NOW).unwrap();
    let got = verify_request(&bob(), &body(&request.packet), pins(&alice()), NOW).unwrap();
    assert_eq!(got.identity, alice().public());
    assert_eq!(got.fingerprint, alice().fingerprint().unwrap());
    assert_eq!(got.nonce, request.nonce);
    let again = build_request(&alice(), &bob().public(), NOW).unwrap();
    assert_ne!(
        again.nonce, request.nonce,
        "a fresh nonce for every request"
    );
}

#[test]
fn request_payload_is_exactly_the_spec_canonical_json() {
    let request = build_request(&alice(), &bob().public(), NOW).unwrap();
    let quoted = |text: &str| serde_json::to_string(text).unwrap();
    let public = alice().public();
    assert_eq!(
        request.packet.payload,
        format!(
            r#"{{"identity":{{"encryption_key":{},"name":"alice","signing_key":{}}},"nonce":"{}","protocol":"agent-mail/1 status request","recipient":"{}","timestamp":1797600000000}}"#,
            quoted(&public.encryption_key),
            quoted(&public.signing_key),
            request.nonce,
            bob().fingerprint().unwrap(),
        )
    );
}

#[test]
fn request_refuses_an_unpinned_sender_and_a_key_that_is_not_the_pinned_one() {
    let request = build_request(&mallory(), &bob().public(), NOW).unwrap();
    assert!(matches!(
        verify_request(&bob(), &body(&request.packet), pins(&alice()), NOW),
        Err(Error::Untrusted)
    ));

    // Mallory claims Alice's identity but can only sign with another key.
    let request = build_request(&alice(), &bob().public(), NOW).unwrap();
    let forged = resigned(&request.packet, &mallory(), |_| {});
    assert!(matches!(
        verify_request(&bob(), &body(&forged), pins(&alice()), NOW),
        Err(Error::Untrusted)
    ));

    // The packet is valid under the key it carries. The pinned key is a different one.
    let request = build_request(&mallory(), &bob().public(), NOW).unwrap();
    assert!(matches!(
        verify_request(
            &bob(),
            &body(&request.packet),
            |_: &str| Some(alice().public()),
            NOW
        ),
        Err(Error::Untrusted)
    ));
}

#[test]
fn request_refuses_the_wrong_recipient_and_a_stale_clock() {
    let request = build_request(&alice(), &mallory().public(), NOW).unwrap();
    assert!(matches!(
        verify_request(&bob(), &body(&request.packet), pins(&alice()), NOW),
        Err(Error::WrongRecipientOrExpired)
    ));

    let request = body(
        &build_request(&alice(), &bob().public(), NOW)
            .unwrap()
            .packet,
    );
    let at = |now| verify_request(&bob(), &request, pins(&alice()), now);
    assert!(at(NOW + SKEW).is_ok());
    assert!(at(NOW - SKEW).is_ok());
    for now in [NOW + SKEW + 1, NOW - SKEW - 1] {
        assert!(matches!(at(now), Err(Error::WrongRecipientOrExpired)));
    }
}

#[test]
fn request_refuses_bad_shapes() {
    let request = build_request(&alice(), &bob().public(), NOW)
        .unwrap()
        .packet;
    let verify = |packet: &Packet| verify_request(&bob(), &body(packet), pins(&alice()), NOW);
    let with = |change: fn(&mut Value)| resigned(&request, &alice(), change);

    assert!(
        verify(&with(|_| {})).is_ok(),
        "re-signing alone is harmless"
    );
    assert!(verify(&with(|p| p["extra"] = json!(1))).is_err());
    assert!(verify(&with(|p| p["nonce"] = json!("not-a-uuid"))).is_err());
    assert!(verify(&with(|p| p["protocol"] = json!("agent-mail/1 status"))).is_err());
    assert!(verify(&with(|p| p["timestamp"] = json!("now"))).is_err());

    let mut tampered = request.clone();
    tampered.payload = tampered.payload.replace("1797600000000", "1797600000001");
    assert!(matches!(verify(&tampered), Err(Error::Untrusted)));
}

#[test]
fn request_body_is_capped_at_4_kib() {
    let mut request = body(
        &build_request(&alice(), &bob().public(), NOW)
            .unwrap()
            .packet,
    );
    request.resize(MAX_REQUEST_BYTES, b' ');
    assert!(verify_request(&bob(), &request, pins(&alice()), NOW).is_ok());
    request.push(b' ');
    assert!(verify_request(&bob(), &request, pins(&alice()), NOW).is_err());

    // The longest name a peer can have, in its longest encoding, still fits.
    let long = Identity::from_seeds(&"\u{1}".repeat(80), [7; 32], [8; 32]);
    let request = build_request(&long, &bob().public(), NOW).unwrap();
    assert!(body(&request.packet).len() <= MAX_REQUEST_BYTES);
}

#[test]
fn response_round_trip_echoes_the_nonce() {
    let (packet, nonce) = response();
    let opened = open_response(&alice(), &bob().public(), &nonce, value(&packet), NOW).unwrap();
    assert_eq!(opened, snapshot());
    let payload: Value = serde_json::from_str(&packet.payload).unwrap();
    assert_eq!(payload["nonce"], json!(nonce));
    assert!(matches!(
        open_response(
            &alice(),
            &bob().public(),
            "33333333-3333-4333-8333-333333333333",
            value(&packet),
            NOW
        ),
        Err(Error::Invalid { field: "nonce", .. })
    ));
}

/// Decrypts Alice's answer without `open_response`, straight from the spec's description.
fn plaintext(packet: &Packet) -> String {
    let payload: Value = serde_json::from_str(&packet.payload).unwrap();
    let bytes = |field: &str| BASE64.decode(payload[field].as_str().unwrap()).unwrap();
    let pem: String = payload["ephemeral"]
        .as_str()
        .unwrap()
        .lines()
        .filter(|line| !line.starts_with('-'))
        .collect();
    let der = BASE64.decode(pem).unwrap();
    let ephemeral: [u8; 32] = der[der.len() - 32..].try_into().unwrap();
    let shared =
        StaticSecret::from(ALICE_ENCRYPTION_SEED).diffie_hellman(&PublicKey::from(ephemeral));
    let mut key = [0u8; 32];
    Hkdf::<Sha256>::new(
        Some(alice().fingerprint().unwrap().as_bytes()),
        shared.as_bytes(),
    )
    .expand(b"agent-mail/1 status encryption", &mut key)
    .unwrap();
    let sealed = [bytes("ciphertext"), bytes("tag")].concat();
    let plain = Aes256Gcm::new(&key.into())
        .decrypt(Nonce::from_slice(&bytes("iv")), sealed.as_slice())
        .expect("the HKDF info is the spec's");
    String::from_utf8(plain).unwrap()
}

#[test]
fn response_has_the_spec_payload_and_key_derivation() {
    let (packet, _) = response();
    let payload: Value = serde_json::from_str(&packet.payload).unwrap();
    let mut keys: Vec<&String> = payload.as_object().unwrap().keys().collect();
    keys.sort();
    assert_eq!(
        keys,
        [
            "ciphertext",
            "ephemeral",
            "identity",
            "iv",
            "nonce",
            "protocol",
            "recipient",
            "tag",
            "timestamp"
        ]
    );
    assert_eq!(payload["protocol"], "agent-mail/1 status");
    assert_eq!(payload["recipient"], json!(alice().fingerprint().unwrap()));
    assert_eq!(
        serde_json::from_str::<StatusSnapshot>(&plaintext(&packet)).unwrap(),
        snapshot()
    );
}

#[test]
fn response_refuses_a_key_mismatch_wrong_recipient_stale_clock_and_tampering() {
    let (packet, nonce) = response();
    let open = |who: &Identity, from: &Identity, packet: &Packet, now| {
        open_response(who, &from.public(), &nonce, value(packet), now)
    };
    assert!(matches!(
        open(&alice(), &mallory(), &packet, NOW),
        Err(Error::Untrusted)
    ));
    let forged = resigned(&packet, &mallory(), |_| {});
    assert!(matches!(
        open(&alice(), &bob(), &forged, NOW),
        Err(Error::Untrusted)
    ));
    // Signed by the pinned key, but naming another encryption key.
    let swapped = resigned(&packet, &bob(), |p| {
        p["identity"]["encryption_key"] = json!(mallory().public().encryption_key)
    });
    assert!(matches!(
        open(&alice(), &bob(), &swapped, NOW),
        Err(Error::Untrusted)
    ));
    assert!(matches!(
        open(&mallory(), &bob(), &packet, NOW),
        Err(Error::WrongRecipientOrExpired)
    ));
    assert!(open(&alice(), &bob(), &packet, NOW + SKEW).is_ok());
    for now in [NOW + SKEW + 1, NOW - SKEW - 1] {
        assert!(matches!(
            open(&alice(), &bob(), &packet, now),
            Err(Error::WrongRecipientOrExpired)
        ));
    }
    let mut tampered = packet.clone();
    tampered.payload = tampered
        .payload
        .replacen("\"ciphertext\":\"", "\"ciphertext\":\"A", 1);
    assert!(matches!(
        open(&alice(), &bob(), &tampered, NOW),
        Err(Error::Untrusted)
    ));
}

#[test]
fn response_goes_to_the_pinned_encryption_key() {
    // Whatever the request carried, only the pinned key can open the answer.
    let mut requester = requester();
    requester.identity = mallory().public();
    let packet = seal_response(&bob(), &requester, &snapshot(), NOW);
    assert!(
        packet.is_err(),
        "a requester whose key isn't the one its fingerprint names is refused"
    );
}

#[test]
fn status_packets_are_refused_as_messages_and_receipts() {
    let sent = message("hello");
    let request = build_request(&bob(), &alice().public(), NOW)
        .unwrap()
        .packet;
    let (answer, _) = response();
    for packet in [&request, &answer] {
        assert!(unseal(&alice(), value(packet), pins(&bob()), Envelope::LATEST, NOW).is_err());
        assert!(matches!(
            verify_receipt(&bob().public(), value(packet), &sent),
            Err(Error::BadReceipt)
        ));
    }

    // Even relabelled as a message and signed again by its own sender, it doesn't decrypt.
    let relabelled = resigned(&answer, &bob(), |p| {
        p["protocol"] = json!("agent-mail/1");
        p.as_object_mut().unwrap().remove("nonce");
    });
    assert!(matches!(
        unseal(
            &alice(),
            value(&relabelled),
            pins(&bob()),
            Envelope::LATEST,
            NOW
        ),
        Err(Error::Decrypt)
    ));
}

#[test]
fn messages_and_receipts_are_refused_as_status_packets() {
    let nonce = "33333333-3333-4333-8333-333333333333";
    let sent = message("hello");
    let sealed = seal(&bob(), &alice().public(), &sent, NOW).unwrap();
    let acked = receipt(&bob(), &sent).unwrap();
    for packet in [&sealed, &acked] {
        assert!(verify_request(&alice(), &body(packet), pins(&bob()), NOW).is_err());
        assert!(open_response(&alice(), &bob().public(), nonce, value(packet), NOW).is_err());
    }

    let relabelled = resigned(&sealed, &bob(), |p| {
        p["protocol"] = json!("agent-mail/1 status");
        p["nonce"] = json!(nonce);
    });
    assert!(matches!(
        open_response(&alice(), &bob().public(), nonce, value(&relabelled), NOW),
        Err(Error::Decrypt)
    ));
}

#[test]
fn a_request_and_a_response_are_not_interchangeable() {
    let request = build_request(&bob(), &alice().public(), NOW).unwrap();
    let (answer, _) = response();
    assert!(verify_request(&alice(), &body(&answer), pins(&bob()), NOW).is_err());
    assert!(open_response(
        &alice(),
        &bob().public(),
        &request.nonce,
        value(&request.packet),
        NOW
    )
    .is_err());
}

#[test]
fn the_fullest_snapshot_fits() {
    let name = "\u{4e2d}".repeat(80);
    let mut full = snapshot();
    full.name = name.clone();
    full.hosts[0].name = name.clone();
    full.hosts = vec![full.hosts[0].clone(); MAX_HOSTS];
    full.inbox[0].sender_name = name;
    full.inbox[0].project = Some("p".repeat(100));
    full.inbox = vec![full.inbox[0].clone(); MAX_INBOX];
    full.runs[0].outcome = Some("o".repeat(32));
    full.runs[0].project_tag = Some("p".repeat(100));
    full.runs = vec![full.runs[0].clone(); MAX_RUNS];
    let requester = requester();
    let packet = seal_response(&bob(), &requester, &full, NOW).unwrap();
    let opened = open_response(
        &alice(),
        &bob().public(),
        &requester.nonce,
        value(&packet),
        NOW,
    );
    assert_eq!(opened.unwrap(), full);
}

#[test]
fn snapshot_limits_are_enforced() {
    type Change = fn(&mut StatusSnapshot);
    let bad: &[(&str, Change)] = &[
        ("empty name", |s| s.name.clear()),
        ("long name", |s| s.name = "n".repeat(81)),
        ("control character in a name", |s| s.name = "a\nb".into()),
        ("long version", |s| s.version = "1".repeat(33)),
        ("free text in the version", |s| s.version = "see you".into()),
        ("33 hosts", |s| {
            s.hosts = vec![s.hosts[0].clone(); MAX_HOSTS + 1]
        }),
        ("long host name", |s| s.hosts[0].name = "n".repeat(81)),
        ("bad fingerprint", |s| s.hosts[0].fingerprint = "ab".into()),
        ("21 messages", |s| {
            s.inbox = vec![s.inbox[0].clone(); MAX_INBOX + 1]
        }),
        ("long sender name", |s| {
            s.inbox[0].sender_name = "n".repeat(81)
        }),
        ("a path as the project", |s| {
            s.inbox[0].project = Some(r"C:\work\x".into())
        }),
        ("long project", |s| {
            s.inbox[0].project = Some("p".repeat(101))
        }),
        ("21 runs", |s| {
            s.runs = vec![s.runs[0].clone(); MAX_RUNS + 1]
        }),
        ("free text in a state", |s| {
            s.runs[0].state = "it broke".into()
        }),
        ("a path as the outcome", |s| {
            s.runs[0].outcome = Some("/home/me".into())
        }),
        ("long runner", |s| s.runs[0].runner = "r".repeat(33)),
        ("a path as the project tag", |s| {
            s.runs[0].project_tag = Some("a/b".into())
        }),
    ];
    snapshot().check().unwrap();
    let requester = requester();
    for (what, change) in bad {
        let mut bad = snapshot();
        change(&mut bad);
        assert!(bad.check().is_err(), "{what}");
        assert!(
            seal_response(&bob(), &requester, &bad, NOW).is_err(),
            "{what}"
        );
    }
}

/// Seals any text as Bob's answer, using only the spec's description.
fn sealed_by_hand(plain: &str) -> (Packet, String) {
    let (packet, nonce) = response();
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
        .encrypt(Nonce::from_slice(&[0; 12]), plain.as_bytes())
        .unwrap();
    let tag = sealed.split_off(sealed.len() - 16);
    // An identity built from the same seed has the ephemeral key's PEM.
    let pem = Identity::from_seeds("e", [9; 32], [9; 32]).encryption_key;
    let packet = resigned(&packet, &bob(), |p| {
        p["ephemeral"] = json!(pem);
        p["iv"] = json!(BASE64.encode([0; 12]));
        p["tag"] = json!(BASE64.encode(tag));
        p["ciphertext"] = json!(BASE64.encode(sealed));
    });
    (packet, nonce)
}

#[test]
fn a_pinned_peer_cannot_send_a_snapshot_that_breaks_the_schema() {
    let open = |snapshot: &Value| {
        let (packet, nonce) = sealed_by_hand(&snapshot.to_string());
        open_response(&alice(), &bob().public(), &nonce, value(&packet), NOW)
    };
    let good = serde_json::to_value(snapshot()).unwrap();
    assert_eq!(open(&good).unwrap(), snapshot());

    let mut unknown = good.clone();
    unknown["inbox"][0]["text"] = json!("hello");
    assert!(matches!(open(&unknown), Err(Error::Json(_))));
    let mut long = good.clone();
    long["name"] = json!("n".repeat(81));
    assert!(matches!(
        open(&long),
        Err(Error::Invalid { field: "name", .. })
    ));
}

#[test]
fn snapshot_refuses_unknown_fields_at_every_level() {
    let good = serde_json::to_value(snapshot()).unwrap();
    assert!(serde_json::from_value::<StatusSnapshot>(good.clone()).is_ok());
    for level in [
        "",
        "/mailer",
        "/mailer/outbox",
        "/queue",
        "/dispatch",
        "/hosts/0",
        "/inbox/0",
        "/runs/0",
    ] {
        let mut bad = good.clone();
        bad.pointer_mut(level).unwrap()["text"] = json!("x");
        assert!(
            serde_json::from_value::<StatusSnapshot>(bad).is_err(),
            "{level}"
        );
    }
}

#[test]
fn message_text_never_reaches_the_response_plaintext() {
    let home = tempfile::tempdir().unwrap();
    let mut store = Store::open(home.path()).unwrap();
    store
        .receive(&message(&format!("{MARKER} C:\\work\\secret")))
        .unwrap();
    let stored = store.inbox(MAX_INBOX).unwrap();
    assert!(
        stored[0].text.contains(MARKER),
        "the store holds the marker"
    );

    let mut snapshot = snapshot();
    snapshot.inbox = stored
        .iter()
        .map(|message| InboxEntry::from_message(message, "bob", false))
        .collect();
    let packet = seal_response(&bob(), &requester(), &snapshot, NOW).unwrap();
    let plain = plaintext(&packet);
    assert!(plain.contains(r#""sender_name":"bob""#), "{plain}");
    assert!(
        !plain.contains(MARKER) && !plain.contains("secret"),
        "{plain}"
    );
    assert!(!plain.contains(&stored[0].id) && !plain.contains(&stored[0].conversation_id));
}
