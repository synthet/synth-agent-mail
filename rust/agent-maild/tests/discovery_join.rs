//! A multicast join that fails at start must not stop the mailer (#88). Early at logon no
//! interface may have an address yet, so the join can fail; the receiver must come up anyway and
//! leave the join to the responder's rejoin tick.

use std::net::{Ipv4Addr, SocketAddr};

use agent_maild::discovery::{Discovery, DISCOVERY_GROUP};
use agent_maild::{start, Config};
use mail_core::Identity;

#[tokio::test]
async fn mailer_serves_when_the_multicast_join_fails() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    std::fs::create_dir_all(&home).unwrap();
    let identity = Identity::generate("solo").unwrap();
    std::fs::write(
        home.join("identity.json"),
        serde_json::to_string_pretty(&identity).unwrap(),
    )
    .unwrap();
    // 192.0.2.1 (TEST-NET-1) is on no interface of this host, so every join on it fails.
    let config = Config {
        discovery: Some(Discovery {
            port: 0,
            group: DISCOVERY_GROUP,
            interface: Some(Ipv4Addr::new(192, 0, 2, 1)),
            bind: Ipv4Addr::LOCALHOST,
        }),
        ..Config::receive_only(home.clone(), SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
    };

    let mailer = start(config)
        .await
        .expect("a failed multicast join must not stop the mailer");

    let url = format!("http://127.0.0.1:{}/capabilities", mailer.port);
    let response = reqwest::get(&url).await.expect("mailer answers");
    assert_eq!(response.status(), 200);
}
