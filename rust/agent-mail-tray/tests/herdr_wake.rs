//! The Herdr wake through the consumer (ADR 0008 decisions 4 to 7): a fixed notice is typed into an idle
//! terminal on this PC, and only when the pipe and the relay are off or certainly delivered nothing.
//! A fake `hc.cmd` records its arguments; a child process of this test stands in for the session.
#![cfg(windows)]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use agent_mail_tray::consumer::{default_runners, tick_in, RateWindow};
use agent_mail_tray::live::process_start;
use mail_core::envelope::{Envelope, Intent, Message, Origin};
use mail_core::store::{now_ms, Store};
use mail_core::Identity;
use serde_json::{json, Value};

const BODY: &str = "PEER-TEXT \"quoted\" & run: del /q *";

struct Pc {
    dir: tempfile::TempDir,
    home: PathBuf,
    me: Identity,
    peer: Identity,
    window: RateWindow,
    sessions: Vec<Child>,
    sent: u32,
}

impl Drop for Pc {
    fn drop(&mut self) {
        for session in &mut self.sessions {
            let _ = session.kill();
            let _ = session.wait();
        }
    }
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap()
        .success();
    assert!(ok, "git {args:?}");
}

fn terminal(address: &str, pid: u32, app: &str, state: &str) -> Value {
    json!({ "address": address, "name": null, "state": "live", "pid": pid, "status": { "app": app, "state": state } })
}

/// One session in the checkout, inside terminal t2 of the fake Herdr, idle.
fn pc() -> Pc {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    for folder in ["home", "src", "roots", "sessions"] {
        std::fs::create_dir_all(dir.path().join(folder)).unwrap();
    }
    let me = Identity::generate("this-pc").unwrap();
    std::fs::write(
        home.join("identity.json"),
        serde_json::to_string(&me).unwrap(),
    )
    .unwrap();
    let peer = Identity::generate("pc2").unwrap();
    Store::open(&home)
        .unwrap()
        .trust(&peer.public(), None, None)
        .unwrap();
    let src = dir.path().join("src");
    git(&src, &["init", "-q"]);
    git(&src, &["commit", "-q", "--allow-empty", "-m", "root"]);
    let app = dir.path().join("roots").join("app");
    git(
        dir.path(),
        &["clone", "-q", src.to_str().unwrap(), app.to_str().unwrap()],
    );
    std::fs::write(
        dir.path().join("hc.cmd"),
        "@echo off\r\ncd /d \"%~dp0\"\r\necho %*>>calls.txt\r\n\
         if exist hang.txt ping -n 30 127.0.0.1 >nul\r\n\
         if exist garbage.txt echo not json\r\nif exist garbage.txt exit /b 0\r\n\
         if \"%~1\"==\"ls\" type ls.json\r\nif \"%~1\"==\"ls\" exit /b 0\r\n\
         if \"%~1\"==\"get\" type \"get-%~2.json\"\r\nif \"%~1\"==\"get\" exit /b 0\r\n\
         if \"%~1\"==\"read\" type screen.json\r\nif \"%~1\"==\"read\" exit /b 0\r\n\
         if exist hold.txt ping -n 100 127.0.0.1 >nul\r\n\
         if exist refuse.txt type refuse.txt 1>&2\r\nif exist refuse.txt exit /b 10\r\n\
         echo {\"turn\":3,\"status\":\"idle\"}\r\n",
    )
    .unwrap();
    let mut pc = Pc {
        dir,
        home,
        me,
        peer,
        window: RateWindow::default(),
        sessions: Vec::new(),
        sent: 0,
    };
    pc.session("work");
    pc.terminals(&[
        terminal("t1", 4, "claude-code", "idle"),
        terminal("t2", std::process::id(), "claude-code", "idle"),
    ]);
    pc.input("");
    // The first enabled pass only records the backlog.
    pc.policy(json!({ "herdr": { "wake": true } }));
    assert!(pc.tick().is_empty());
    pc
}

impl Pc {
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// A live session record for a new child of this process, with a pipe nobody listens on.
    fn session(&mut self, name: &str) {
        let child = Command::new("ping")
            .args(["-n", "120", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let pid = child.id();
        self.sessions.push(child);
        std::fs::write(
            self.path("sessions").join(format!("{pid}.json")),
            json!({ "pid": pid, "sessionId": format!("{name}-session"), "cwd": self.path("roots").join("app"),
                "kind": "interactive", "procStart": process_start(pid).unwrap().to_string(),
                "messagingSocketPath": format!(r"\\.\pipe\LOCAL\nobody-{pid}"), "name": name })
            .to_string(),
        )
        .unwrap();
    }

    /// What `hc ls` and `hc get` say. Another machine's terminal is always listed too.
    fn terminals(&self, terminals: &[Value]) {
        let mut list = vec![json!({ "address": "other-pc/t9" })];
        for terminal in terminals {
            let address = terminal["address"].as_str().unwrap();
            list.push(json!({ "address": address }));
            std::fs::write(
                self.path(&format!("get-{address}.json")),
                terminal.to_string(),
            )
            .unwrap();
        }
        std::fs::write(
            self.path("ls.json"),
            json!({ "terminals": list }).to_string(),
        )
        .unwrap();
    }

    /// What `hc read` shows: Claude Code's input box holding `text`.
    fn input(&self, text: &str) {
        let rule = "─".repeat(20);
        std::fs::write(
            self.path("screen.json"),
            json!({ "text": format!("● Done.\n\n{rule}\n❯ {text}\n{rule}\n  status"), "complete": true }).to_string(),
        )
        .unwrap();
    }

    fn policy(&self, dispatch: Value) {
        self.policy_for(dispatch, json!({}));
    }

    fn policy_for(&self, mut dispatch: Value, peer: Value) {
        dispatch["enabled"] = json!(true);
        dispatch["limits"] = json!({ "per_peer_per_minute": 30 });
        dispatch["peers"] = json!({ self.peer.fingerprint().unwrap(): peer });
        if dispatch.get("herdr").is_some() {
            dispatch["herdr"]["hc_command"] = json!(self.path("hc.cmd"));
        }
        std::fs::write(
            self.home.join("policy.json"),
            json!({ "allowed_peers": ["pc2"], "max_bytes": 16384,
                "checkout_roots": [self.path("roots")], "dispatch": dispatch })
            .to_string(),
        )
        .unwrap();
    }

    fn tick(&mut self) -> Vec<String> {
        let sessions = self.path("sessions");
        tick_in(
            &self.home,
            &mut self.window,
            &default_runners(),
            Some(&sessions),
        )
        .unwrap()
        .into_iter()
        .map(|record| format!("{}: {}", record.step, record.detail))
        .collect()
    }

    /// Receives one message, runs the consumer once, and returns its single ledger line.
    fn receive(&mut self, with_checkout: bool) -> String {
        self.sent += 1;
        let message = Message {
            id: format!("00000000-0000-4000-8000-{:012}", self.sent),
            conversation_id: "0badc0de-0000-4000-8000-00000000c0de".into(),
            sender: self.peer.fingerprint().unwrap(),
            recipient: self.me.fingerprint().unwrap(),
            text: BODY.into(),
            created_at: now_ms(),
            origin: Origin {
                hostname: "PEER-HOST".into(),
                platform: "win32".into(),
                arch: "x64".into(),
                addresses: vec![],
            },
            agent: None,
            to_session: None,
            hop: None,
            auto_reply: None,
            in_reply_to: None,
            project: Some("PEER-PROJECT".into()),
            checkout: with_checkout
                .then(|| mail_core::checkout::local_checkout(&self.path("src")).unwrap()),
            intent: Some(Intent::Notify),
            signature: String::new(),
        }
        .sign(&self.peer, Envelope::V1_3)
        .unwrap();
        Store::open(&self.home).unwrap().receive(&message).unwrap();
        let mut lines = self.tick();
        assert_eq!(lines.len(), 1, "{lines:?}");
        lines.remove(0)
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.path("calls.txt")).unwrap_or_default()
    }

    fn sends(&self) -> Vec<String> {
        self.calls()
            .lines()
            .filter(|line| line.contains("send"))
            .map(str::to_owned)
            .collect()
    }
}

#[test]
fn an_idle_session_gets_fixed_text_and_the_ledger_says_typed() {
    let mut pc = pc();
    assert_eq!(
        pc.receive(true),
        "wake: claude-code via checkout: herdr: typed"
    );
    let sends = pc.sends();
    assert_eq!(sends.len(), 1, "{sends:?}");
    let sent = &sends[0];
    assert!(
        sent.contains("--if") && sent.contains("idle") && sent.contains("t2"),
        "{sent}"
    );
    assert!(sent.contains("00000000-0000-4000-8000-000000000001"));
    for leak in ["PEER", "pc2", "del /q", "--force"] {
        assert!(!sent.contains(leak), "{leak}: {sent}");
    }
    assert!(!pc.calls().contains("other-pc"), "{}", pc.calls());
    let ledger = std::fs::read_to_string(pc.home.join("ledger.jsonl")).unwrap();
    assert!(ledger.contains("herdr: typed") && !ledger.contains("delivered"));
}

#[test]
fn with_the_switch_off_herdr_is_never_run() {
    let mut pc = pc();
    let before = pc.calls();
    pc.policy(json!({}));
    assert!(pc.receive(true).starts_with("skip: no_live_owner"));
    pc.policy(json!({ "herdr": { "wake": false, "open": true } }));
    assert!(pc.receive(true).starts_with("skip: no_live_owner"));
    pc.policy(json!({ "live": { "enabled": true }, "herdr": { "wake": false } }));
    let line = pc.receive(true);
    assert!(
        line.starts_with("wake: claude-code via checkout: ") && !line.contains("herdr"),
        "{line}"
    );
    pc.policy_for(
        json!({ "herdr": { "wake": false } }),
        json!({ "wake": { "harness": "herdr", "destination": "codex-main" } }),
    );
    assert_eq!(
        pc.receive(false),
        "wake: herdr via destination: dispatch.herdr.wake is off"
    );
    assert_eq!(pc.calls(), before);
}

#[test]
fn busy_blocked_shared_unknown_or_finished_terminals_get_nothing() {
    let mut pc = pc();
    let me = std::process::id();
    for state in ["working", "blocked", "done", "error"] {
        pc.terminals(&[terminal("t2", me, "claude-code", state)]);
        assert!(pc.receive(true).ends_with("herdr: the session isn't idle"));
    }
    pc.terminals(&[terminal("t2", me, "codex", "idle")]);
    assert!(pc.receive(true).contains("doesn't report Claude Code"));
    pc.terminals(&[terminal("t1", 4, "claude-code", "idle")]);
    assert!(pc.receive(true).contains("isn't in a Herdr terminal"));
    let mut finished = terminal("t2", me, "claude-code", "idle");
    finished["state"] = json!("finished");
    pc.terminals(&[finished]);
    assert!(pc.receive(true).contains("finished"));
    let session = pc.sessions[0].id();
    pc.terminals(&[
        terminal("t2", me, "claude-code", "idle"),
        terminal("t3", session, "claude-code", "idle"),
    ]);
    assert!(pc.receive(true).contains("several terminals"));
    assert!(pc.sends().is_empty(), "{:?}", pc.sends());
}

#[test]
fn an_unsent_draft_is_never_typed_into() {
    let mut pc = pc();
    pc.input("please delete the old");
    assert!(pc
        .receive(true)
        .ends_with("herdr: the input line isn't empty"));
    std::fs::write(
        pc.path("screen.json"),
        json!({ "text": "a new look" }).to_string(),
    )
    .unwrap();
    assert!(pc
        .receive(true)
        .ends_with("herdr: the input line isn't empty"));
    // Part of the screen is missing, or it can't be read at all.
    pc.input("");
    let partial = std::fs::read_to_string(pc.path("screen.json")).unwrap();
    let partial = partial.replace("\"complete\":true", "\"complete\":false");
    std::fs::write(pc.path("screen.json"), partial).unwrap();
    assert!(pc
        .receive(true)
        .ends_with("herdr: the input line isn't empty"));
    std::fs::write(pc.path("screen.json"), "not json").unwrap();
    assert!(pc.receive(true).contains("no usable answer"));
    assert!(pc.sends().is_empty(), "{:?}", pc.sends());
    pc.input("");
    assert!(pc.receive(true).ends_with("herdr: typed"));
}

#[test]
fn two_sessions_in_one_terminal_get_nothing() {
    let mut pc = pc();
    pc.session("other");
    // Two sessions in the checkout are ambiguous already, so the peer's destination names one.
    pc.policy_for(
        json!({ "herdr": { "wake": true } }),
        json!({ "wake": { "harness": "claude", "destination": "work" } }),
    );
    assert_eq!(
        pc.receive(false),
        "wake: claude via destination: herdr: several sessions run in that terminal"
    );
    assert!(pc.sends().is_empty());
}

#[test]
fn herdr_follows_only_routes_that_certainly_delivered_nothing() {
    let mut pc = pc();
    let pid = pc.sessions[0].id();
    let key = pc.path("sessions").join(format!("{pid}.abc.key"));
    std::fs::write(&key, json!({ "peerToken": "tok" }).to_string()).unwrap();
    pc.policy(json!({ "live": { "enabled": true }, "herdr": { "wake": true } }));
    let line = pc.receive(true);
    assert!(
        line.contains("pipe write failed") && line.ends_with("; herdr: typed"),
        "a pipe that can't be opened got nothing: {line}"
    );

    // A relay that ran, whatever it reports, may have delivered.
    let claude = pc.path("claude.cmd");
    for (script, outcome) in [
        ("@exit /b 0\r\n", "relayed"),
        ("@exit /b 3\r\n", "relay exited 3"),
    ] {
        std::fs::write(&claude, script).unwrap();
        pc.policy(json!({ "live": { "relay": true }, "claude_command": claude, "herdr": { "wake": true } }));
        assert_eq!(
            pc.receive(true),
            format!("wake: claude-code via checkout: {outcome}")
        );
    }
    let missing = pc.path("no-claude.exe");
    pc.policy(
        json!({ "live": { "relay": true }, "claude_command": missing, "herdr": { "wake": true } }),
    );
    assert_eq!(
        pc.receive(true),
        "wake: claude-code via checkout: not_installed; herdr: typed"
    );
    assert_eq!(pc.sends().len(), 2);
}

#[test]
fn a_terminal_the_owner_named_is_woken_by_name_only() {
    let mut pc = pc();
    pc.policy_for(
        json!({ "herdr": { "wake": true } }),
        json!({ "wake": { "harness": "herdr", "destination": "codex-main" } }),
    );
    let write = |pc: &Pc, name: Value, address: &str, app: Value, state: &str| {
        let mut terminal = terminal(address, std::process::id(), "", state);
        terminal["name"] = name;
        terminal["status"]["app"] = app;
        std::fs::write(pc.path("get-codex-main.json"), terminal.to_string()).unwrap();
    };
    let (name, claude) = (json!("codex-main"), json!("claude-code"));
    write(&pc, name.clone(), "other-pc/t5", claude.clone(), "idle");
    assert!(pc.receive(false).contains("isn't on this PC"));
    write(&pc, Value::Null, "t5", claude.clone(), "idle");
    assert!(pc.receive(false).contains("no terminal has that name"));
    // Only Claude Code's input line can be checked for a draft. A plain shell would run the notice.
    for app in [json!("codex"), json!(""), Value::Null] {
        write(&pc, name.clone(), "t5", app, "idle");
        assert!(pc.receive(false).contains("doesn't report Claude Code"));
    }
    write(&pc, name.clone(), "t5", claude.clone(), "blocked");
    assert!(pc.receive(false).contains("isn't idle"));
    // Claude has ended and a shell is in front, but Herdr still reports the old status.
    let mut ended = terminal("t5", 4, "claude-code", "idle");
    ended["name"] = name.clone();
    std::fs::write(pc.path("get-codex-main.json"), ended.to_string()).unwrap();
    assert!(pc.receive(false).contains("no live Claude session"));
    write(&pc, name, "t5", claude, "idle");
    pc.input("half a thou");
    assert!(pc.receive(false).contains("input line isn't empty"));
    assert!(pc.sends().is_empty(), "{:?}", pc.sends());
    pc.input("");
    assert_eq!(
        pc.receive(false),
        "wake: herdr via destination: herdr: typed"
    );
    assert!(pc.sends()[0].contains("t5"));
}

/// Text typed after the draft check is safe only if the send is over before Herdr's 60 s run out.
#[test]
fn a_send_that_herdr_holds_back_is_stopped_long_before_it_would_submit_a_draft() {
    let mut pc = pc();
    std::fs::write(pc.path("hold.txt"), "").unwrap();
    let started = std::time::Instant::now();
    let line = pc.receive(true);
    let took = started.elapsed();
    assert!(!line.contains("typed"), "{line}");
    assert_eq!(pc.sends().len(), 1, "{:?}", pc.sends());
    assert!(took < std::time::Duration::from_secs(40), "{took:?}");
}

#[test]
fn a_refusing_odd_hanging_or_missing_hc_leaves_a_line_and_the_consumer_carries_on() {
    let mut pc = pc();
    std::fs::write(
        pc.path("refuse.txt"),
        json!({ "error": { "kind": "status_mismatch", "message": "it is working now" } })
            .to_string(),
    )
    .unwrap();
    assert!(pc
        .receive(true)
        .ends_with("herdr: Herdr refused: it is working now"));
    std::fs::remove_file(pc.path("refuse.txt")).unwrap();
    std::fs::write(pc.path("garbage.txt"), "").unwrap();
    assert!(pc.receive(true).contains("no usable answer"));
    std::fs::remove_file(pc.path("garbage.txt")).unwrap();
    std::fs::write(pc.path("hang.txt"), "").unwrap();
    let started = std::time::Instant::now();
    let line = pc.receive(true);
    assert!(
        line.contains("herdr: ") && !line.contains("typed"),
        "{line}"
    );
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    std::fs::remove_file(pc.path("hang.txt")).unwrap();
    let hc = std::fs::read(pc.path("hc.cmd")).unwrap();
    std::fs::remove_file(pc.path("hc.cmd")).unwrap();
    assert!(pc.receive(true).contains("isn't installed"));
    std::fs::write(pc.path("hc.cmd"), hc).unwrap();
    assert!(pc.receive(true).ends_with("herdr: typed"));
}

#[test]
fn a_session_that_changes_during_the_lookup_gets_nothing() {
    let mut pc = pc();
    let pid = pc.sessions[0].id();
    let record = std::fs::read_to_string(pc.path("sessions").join(format!("{pid}.json"))).unwrap();
    std::fs::write(
        pc.path("swap.json"),
        record.replace("work-session", "cleared-session"),
    )
    .unwrap();
    let script = std::fs::read_to_string(pc.path("hc.cmd")).unwrap();
    let swap = format!("if \"%~2\"==\"t2\" copy /y swap.json sessions\\{pid}.json >nul\r\n");
    let get = "if \"%~1\"==\"get\" type";
    assert!(script.contains(get));
    std::fs::write(
        pc.path("hc.cmd"),
        script.replace(get, &format!("{swap}{get}")),
    )
    .unwrap();
    assert!(pc.receive(true).ends_with("herdr: the session is gone"));
    assert!(pc.sends().is_empty(), "{:?}", pc.sends());
}

#[test]
fn a_pipe_write_that_stalls_is_not_followed_by_herdr() {
    let mut pc = pc();
    let pid = pc.sessions[0].id();
    let key = pc.path("sessions").join(format!("{pid}.abc.key"));
    std::fs::write(key, json!({ "peerToken": "tok" }).to_string()).unwrap();
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let _context = runtime.enter();
    let _server = tokio::net::windows::named_pipe::ServerOptions::new()
        .in_buffer_size(1)
        .out_buffer_size(1)
        .create(format!(r"\\.\pipe\LOCAL\nobody-{pid}"))
        .unwrap();
    pc.policy(json!({ "live": { "enabled": true }, "herdr": { "wake": true } }));
    assert!(pc.receive(true).ends_with("pipe write failed: timed out"));
    assert!(pc.calls().is_empty(), "{}", pc.calls());
}
