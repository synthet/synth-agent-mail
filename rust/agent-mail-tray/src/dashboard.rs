//! The tray's loopback dashboard (`src/peer/dashboard-server.ts`, served from `mail.db`).
//!
//! - `GET /dashboard`: the page (`assets/dashboard.html`), with the TS page's CSP.
//! - `GET /api/dashboard`: the TS JSON shape, plus `hosts`, `mailer`, `dispatch` and `peers`.
//! - `POST /api/dispatch` `{"enabled": false}` or `{"enabled": true, "confirm": true}`: the kill
//!   switch. It changes `dispatch.enabled` in `policy.json` and nothing else, and records the change
//!   in `ledger.jsonl`. Without `confirm`, turning on answers 428 and changes nothing.
//! - `POST /api/open` `{"sender": fingerprint, "id": message id}`: the owner's click opens a Claude
//!   session in Herdr for that message (ADR 0008).
//! - `GET /health`, `/favicon.ico`, `/` (redirect).
//!
//! Every route checks the Host header against the loopback address and port, so a DNS-rebinding page
//! can't read mail. The writes also need a custom header (which forces a CORS preflight this server
//! never answers) and, when the browser sends one, a loopback Origin.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Incoming;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::{TokioIo, TokioTimer};
use mail_core::dispatch::{
    append_ledger, ledger_line, open_prompt, open_tab_name, resolve_workspace,
};
use mail_core::envelope::Message;
use mail_core::identity::Identity;
use mail_core::policy::{peer_allowed, Policy};
use mail_core::store::{now_ms, Contact, PeerState, PeerStatus, Store};
use serde_json::{json, Value};
use tokio::net::TcpListener;

use crate::herdr::{self, Opened};

pub const DEFAULT_PORT: u16 = 8788;
const PAGE: &str = include_str!("../assets/dashboard.html");
const FAVICON: &[u8] = include_bytes!("../../../assets/favicon.ico");
const CSP: &str = "default-src 'none'; img-src 'self'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'";
const RECENT: usize = 40;
const HOSTS_WITHIN_MS: u64 = 10 * 60_000;
/// A peer that was last asked longer ago than this is stale. The mailer asks on every host scan, by
/// default each minute; the tray can't see that setting.
const PEER_STALE_MS: u64 = 5 * 60_000;
/// How long a click waits for an earlier one to finish.
const OPEN_WAIT: Duration = Duration::from_secs(20);

pub struct Dashboard {
    pub home: PathBuf,
    pub port: u16,
    /// One open at a time, so a double click finds the first click's tab.
    opening: Mutex<()>,
}

/// Binds loopback only and serves until the task is aborted. Returns the bound port.
pub async fn start(
    home: PathBuf,
    listen: SocketAddr,
) -> std::io::Result<(u16, tokio::task::JoinHandle<()>)> {
    if !listen.ip().is_loopback() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the dashboard listens on loopback only",
        ));
    }
    let listener = TcpListener::bind(listen).await?;
    let port = listener.local_addr()?.port();
    let dashboard = Arc::new(Dashboard {
        home,
        port,
        opening: Mutex::new(()),
    });
    Ok((port, tokio::spawn(serve(listener, dashboard))))
}

async fn serve(listener: TcpListener, dashboard: Arc<Dashboard>) {
    loop {
        let Ok((stream, _)) = listener.accept().await else {
            continue;
        };
        let dashboard = dashboard.clone();
        tokio::spawn(async move {
            let service = service_fn(move |request| handle(request, dashboard.clone()));
            let connection = http1::Builder::new()
                .timer(TokioTimer::new())
                .header_read_timeout(Duration::from_secs(10))
                .serve_connection(TokioIo::new(stream), service);
            let _ = tokio::time::timeout(Duration::from_secs(60), connection).await;
        });
    }
}

type Reply = Response<Full<Bytes>>;

fn reply(status: StatusCode, content_type: &str, body: impl Into<Bytes>) -> Reply {
    Response::builder()
        .status(status)
        .header("content-type", content_type)
        .header("cache-control", "no-store")
        .header("x-content-type-options", "nosniff")
        .body(Full::new(body.into()))
        .expect("static response parts")
}

fn json_reply(status: StatusCode, value: &Value) -> Reply {
    reply(status, "application/json", value.to_string())
}

fn header<'a>(request: &'a Request<Incoming>, name: &str) -> Option<&'a str> {
    request
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
}

/// `loopbackHost()`: the Host must name this listener on a loopback address.
fn loopback_host(host: Option<&str>, port: u16) -> bool {
    let host = host.unwrap_or("").to_ascii_lowercase();
    [
        format!("127.0.0.1:{port}"),
        format!("localhost:{port}"),
        format!("[::1]:{port}"),
    ]
    .contains(&host)
}

fn loopback_origin(origin: Option<&str>, port: u16) -> bool {
    match origin {
        None => true,
        Some(origin) => {
            let origin = origin.to_ascii_lowercase();
            [
                format!("http://127.0.0.1:{port}"),
                format!("http://localhost:{port}"),
                format!("http://[::1]:{port}"),
            ]
            .contains(&origin)
        }
    }
}

async fn handle(
    request: Request<Incoming>,
    dashboard: Arc<Dashboard>,
) -> Result<Reply, Infallible> {
    let path = request.uri().path().to_owned();
    if path == "/health" {
        return Ok(json_reply(
            StatusCode::OK,
            &json!({ "ok": true, "service": "agent-mail-tray" }),
        ));
    }
    if !loopback_host(header(&request, "host"), dashboard.port) {
        return Ok(reply(StatusCode::FORBIDDEN, "text/plain", "Forbidden host"));
    }
    Ok(match (request.method().clone(), path.as_str()) {
        (Method::GET, "/") => Response::builder()
            .status(StatusCode::FOUND)
            .header("location", "/dashboard")
            .body(Full::new(Bytes::new()))
            .expect("static response parts"),
        (Method::GET, "/favicon.ico") => {
            reply(StatusCode::OK, "image/x-icon", Bytes::from_static(FAVICON))
        }
        (Method::GET, "/dashboard") => {
            let mut page = reply(StatusCode::OK, "text/html; charset=utf-8", PAGE);
            page.headers_mut().insert(
                "content-security-policy",
                CSP.parse().expect("static header"),
            );
            page
        }
        (Method::GET, "/api/dashboard") => {
            let home = dashboard.home.clone();
            let view = tokio::task::spawn_blocking(move || snapshot(&home)).await;
            json_reply(
                StatusCode::OK,
                &view.unwrap_or_else(|error| failed_snapshot(&error.to_string())),
            )
        }
        (Method::POST, "/api/dispatch") => dispatch(request, dashboard).await,
        (Method::POST, "/api/open") => open(request, dashboard).await,
        _ => reply(StatusCode::NOT_FOUND, "text/plain", "Not found"),
    })
}

/// The guards every write shares: the action header, a loopback Origin, JSON, and a small body.
async fn write_body(request: Request<Incoming>, port: u16) -> Result<Bytes, Box<Reply>> {
    if header(&request, "x-agent-mail-action") != Some("1")
        || !loopback_origin(header(&request, "origin"), port)
    {
        return Err(Box::new(reply(
            StatusCode::FORBIDDEN,
            "text/plain",
            "Forbidden",
        )));
    }
    if !header(&request, "content-type").is_some_and(|value| value.starts_with("application/json"))
    {
        return Err(Box::new(reply(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "text/plain",
            "Expected application/json",
        )));
    }
    match Limited::new(request.into_body(), 256).collect().await {
        Ok(body) => Ok(body.to_bytes()),
        Err(_) => Err(Box::new(reply(
            StatusCode::PAYLOAD_TOO_LARGE,
            "text/plain",
            "Too large",
        ))),
    }
}

async fn dispatch(request: Request<Incoming>, dashboard: Arc<Dashboard>) -> Reply {
    let body = match write_body(request, dashboard.port).await {
        Ok(body) => body,
        Err(refused) => return *refused,
    };
    let body = serde_json::from_slice::<Value>(&body).unwrap_or_default();
    let confirmed = body.get("confirm") == Some(&Value::Bool(true));
    let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
        return reply(
            StatusCode::BAD_REQUEST,
            "text/plain",
            "Expected {\"enabled\": true|false}",
        );
    };
    let home = dashboard.home.clone();
    let switched = tokio::task::spawn_blocking(move || {
        switch_dispatch(&home, enabled, confirmed, SwitchSource::Dashboard)
    });
    match switched.await {
        Ok(Ok(warning)) => json_reply(
            StatusCode::OK,
            &json!({ "enabled": enabled, "warning": warning }),
        ),
        Ok(Err(SwitchError::Unconfirmed)) => reply(
            StatusCode::PRECONDITION_REQUIRED,
            "text/plain",
            "Turning dispatch on can start paid runs: send {\"enabled\": true, \"confirm\": true}",
        ),
        Ok(Err(SwitchError::Failed(error))) => reply(StatusCode::CONFLICT, "text/plain", error),
        Err(error) => reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain",
            error.to_string(),
        ),
    }
}

async fn open(request: Request<Incoming>, dashboard: Arc<Dashboard>) -> Reply {
    let body = match write_body(request, dashboard.port).await {
        Ok(body) => body,
        Err(refused) => return *refused,
    };
    let wanted = serde_json::from_slice::<Value>(&body)
        .ok()
        .and_then(|value| {
            let text = |key: &str| value.get(key)?.as_str().map(str::to_owned);
            Some((text("sender")?, text("id")?))
        });
    let Some((sender, id)) = wanted else {
        return reply(
            StatusCode::BAD_REQUEST,
            "text/plain",
            "Expected {\"sender\": \"<fingerprint>\", \"id\": \"<message id>\"}",
        );
    };
    let opened = tokio::task::spawn_blocking(move || {
        // Waiting is limited so that the page gets its answer inside the connection limit, and no
        // tab opens after the page has given up.
        let give_up = Instant::now() + OPEN_WAIT;
        let _one = loop {
            match dashboard.opening.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(poisoned)) => break poisoned.into_inner(),
                Err(TryLockError::WouldBlock) if Instant::now() < give_up => {
                    std::thread::sleep(Duration::from_millis(100))
                }
                Err(TryLockError::WouldBlock) => {
                    return Err((
                        StatusCode::CONFLICT,
                        "another message is still being opened; try again".to_owned(),
                    ))
                }
            }
        };
        open_message(&dashboard.home, &sender, &id)
    });
    match opened.await {
        Ok(Ok(view)) => json_reply(StatusCode::OK, &view),
        Ok(Err((status, why))) => reply(status, "text/plain", why),
        Err(error) => reply(
            StatusCode::INTERNAL_SERVER_ERROR,
            "text/plain",
            error.to_string(),
        ),
    }
}

/// ADR 0008 decision 3. `CONFLICT` means a check refused and nothing was started; `BAD_GATEWAY` means
/// Herdr failed. It works while `dispatch.enabled` is off, because the click is the owner's own action.
fn open_message(home: &Path, sender: &str, id: &str) -> Result<Value, (StatusCode, String)> {
    let refuse = |why: String| (StatusCode::CONFLICT, why);
    let policy = Policy::load(home).map_err(refuse)?;
    let herdr_policy = policy.dispatch_policy().map_err(refuse)?.herdr;
    if !herdr_policy.open {
        return Err(refuse("dispatch.herdr.open is off in policy.json".into()));
    }
    let store = Store::open(home).map_err(|error| refuse(error.to_string()))?;
    let message = store
        .inbox_message(sender, id)
        .map_err(|error| refuse(error.to_string()))?
        .ok_or_else(|| refuse("this message isn't in the inbox".into()))?;
    if !peer_allowed(&message.sender, &policy, &store) {
        return Err(refuse(
            "the sender is no longer in policy allowed_peers".into(),
        ));
    }
    if store
        .is_acked(&message.sender, &message.id)
        .map_err(|error| refuse(error.to_string()))?
    {
        return Err(refuse("this message is already acknowledged".into()));
    }
    let folder = message_folder(home, &policy, &message).map_err(refuse)?;

    let tab = open_tab_name(&message);
    let opened = herdr::open_session(&herdr_policy, &folder, &tab, &open_prompt(&message));
    let decision = match &opened {
        Ok(Opened::New) => "open: opened".to_owned(),
        Ok(Opened::Shown) => "open: shown".to_owned(),
        Err(why) => format!("open: failed: {why}"),
    };
    let line = ledger_line(
        &message.sender,
        &message,
        "herdr",
        &decision,
        Some(&message.text),
        None,
        None,
    );
    let _ = append_ledger(home, &line);
    let result = match opened {
        Ok(Opened::New) => "opened",
        Ok(Opened::Shown) => "shown",
        Err(why) => return Err((StatusCode::BAD_GATEWAY, why)),
    };
    Ok(json!({ "result": result, "tab": tab }))
}

/// The folder a message is about: its checkout, else the owner's `workspaces` entry for its project.
/// `default_workspace` isn't a match, so it never decides where a session opens.
fn message_folder(home: &Path, policy: &Policy, message: &Message) -> Result<PathBuf, String> {
    let why = match crate::consumer::checkout_folder(home, policy, message) {
        Some(Ok(folder)) => return Ok(folder),
        Some(Err(why)) => why,
        None => "the message names no checkout".to_owned(),
    };
    resolve_workspace(message.project.as_deref(), &policy.workspaces, None)
        .map(|workspace| workspace.path.clone())
        .filter(|folder| folder.is_dir())
        .ok_or_else(|| format!("no folder on this PC matches this message: {why}, and workspaces has no folder for its project"))
}

/// The ledger `tool` of a kill-switch change. The consumer's own lines use `dispatch`.
const SWITCH_TOOL: &str = "dispatch:switch";

/// Where the owner changed the kill switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SwitchSource {
    Dashboard,
    Tray,
}

#[derive(Debug, PartialEq, Eq)]
pub enum SwitchError {
    /// Turning dispatch on can start paid runs, so the caller must have asked first.
    Unconfirmed,
    Failed(String),
}

/// Turns dispatch on or off and records the change in `ledger.jsonl`. Both the dashboard and the tray
/// menu come through here, so neither can skip the confirmation or the record. Setting the value it
/// already has changes and records nothing.
///
/// A change that can't be recorded isn't made when turning on. Turning off always goes ahead, and the
/// returned text says what wasn't recorded.
pub fn switch_dispatch(
    home: &Path,
    enabled: bool,
    confirmed: bool,
    source: SwitchSource,
) -> Result<Option<String>, SwitchError> {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    if enabled && !confirmed {
        return Err(SwitchError::Unconfirmed);
    }
    let _one = ONE_AT_A_TIME
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    match dispatch_state(home) {
        (Some(current), _) if current == enabled => return Ok(None),
        (Some(_), _) => {}
        (None, why) => return Err(SwitchError::Failed(why.unwrap_or_default())),
    }
    let unrecorded = |error: std::io::Error| format!("can't write to ledger.jsonl: {error}");
    // Opened first, so that dispatch is never on, even briefly, without a place for the record.
    let ledger = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(home.join("ledger.jsonl"));
    let mut ledger = match ledger {
        Err(error) if enabled => {
            return Err(SwitchError::Failed(format!(
                "dispatch stays off: {}",
                unrecorded(error)
            )))
        }
        other => other,
    };
    set_dispatch_enabled(home, enabled).map_err(SwitchError::Failed)?;
    let line = json!({
        "ts": iso(now_ms()), "session": null, "harness": null, "tool": SWITCH_TOOL, "peer": null,
        "conversation_id": null, "message_id": null, "sha256": null,
        "decision": if enabled { "enabled" } else { "disabled" },
        "source": match source {
            SwitchSource::Dashboard => "dashboard",
            SwitchSource::Tray => "tray",
        },
    });
    let written = match &mut ledger {
        // One write, so a line another process appends can't land inside this one.
        Ok(file) => std::io::Write::write_all(file, format!("{line}\n").as_bytes()),
        Err(error) => Err(std::io::Error::new(error.kind(), error.to_string())),
    };
    match written {
        Ok(()) => Ok(None),
        Err(error) if enabled => {
            let back = set_dispatch_enabled(home, false);
            Err(SwitchError::Failed(match back {
                Ok(()) => format!("dispatch is off again: {}", unrecorded(error)),
                Err(why) => format!(
                    "dispatch is ON and couldn't be turned off again ({why}): {}",
                    unrecorded(error)
                ),
            }))
        }
        Err(error) => Ok(Some(format!(
            "dispatch is off, but the change wasn't recorded: {}",
            unrecorded(error)
        ))),
    }
}

/// The last kill-switch change in `ledger.jsonl`, or null. A direct edit of `policy.json` leaves no
/// line, so `enabled` here can differ from the current state.
fn last_switch(home: &Path) -> Value {
    let Ok(bytes) = std::fs::read(home.join("ledger.jsonl")) else {
        return Value::Null;
    };
    String::from_utf8_lossy(&bytes)
        .lines()
        .rev()
        .filter(|line| line.contains(SWITCH_TOOL))
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .find(|line| line["tool"] == SWITCH_TOOL)
        .map_or(Value::Null, |line| {
            json!({ "at": line["ts"], "enabled": line["decision"] == "enabled", "source": line["source"] })
        })
}

/// Sets `dispatch.enabled` in `policy.json` and changes nothing else. The
/// existing policy must be valid, and the result is checked again before it replaces the file.
fn set_dispatch_enabled(home: &Path, enabled: bool) -> Result<(), String> {
    Policy::load(home)?;
    let path = Policy::path(home);
    let text = std::fs::read_to_string(&path).map_err(|error| error.to_string())?;
    let mut value: Value = serde_json::from_str(&text).map_err(|error| error.to_string())?;
    let object = value
        .as_object_mut()
        .ok_or("policy.json is not an object")?;
    let dispatch = object.entry("dispatch").or_insert_with(|| json!({}));
    dispatch
        .as_object_mut()
        .ok_or("dispatch is not an object")?
        .insert("enabled".into(), Value::Bool(enabled));
    let updated = serde_json::to_string_pretty(&value).map_err(|error| error.to_string())? + "\n";
    let temp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    std::fs::write(&temp, &updated).map_err(|error| error.to_string())?;
    if let Err(error) = Policy::parse(&updated) {
        let _ = std::fs::remove_file(&temp);
        return Err(format!("refusing to write an invalid policy.json: {error}"));
    }
    std::fs::rename(&temp, &path).map_err(|error| {
        let _ = std::fs::remove_file(&temp);
        error.to_string()
    })?;
    Policy::load(home).map(|_| ())
}

/// `dispatch.enabled` from `policy.json`, or `None` without a valid policy.
fn dispatch_state(home: &Path) -> (Option<bool>, Option<String>) {
    match Policy::load(home) {
        Ok(policy) => (
            Some(
                policy
                    .dispatch
                    .get("enabled")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            ),
            None,
        ),
        Err(error) => (None, Some(error)),
    }
}

/// Whether the page may offer **Open in Herdr**.
fn herdr_open(home: &Path) -> bool {
    Policy::load(home)
        .and_then(|policy| policy.dispatch_policy())
        .is_ok_and(|dispatch| dispatch.herdr.open)
}

pub use mail_core::js::iso;

fn version() -> Value {
    json!({ "app": env!("CARGO_PKG_VERSION"), "commit": mail_core::build_info::BUILD, "built": null })
}

fn failed_snapshot(message: &str) -> Value {
    json!({
        "mode": "peer", "version": version(), "generated_at": iso(now_ms()),
        "agent": { "id": "peer" },
        "mailbox": { "url": "agent-maild", "candidates": ["agent-maild"], "connected": false, "fatal": message },
        "wake": { "mode": "off", "client": "tray" },
        "agents": { "agents": [] }, "agents_error": message,
        "remote": null, "remote_error": message, "local": null, "recent": [], "outbox": [], "log": message,
        "hosts": [], "runs": [], "peers": [], "mailer": { "running": false }, "dispatch": { "enabled": null },
    })
}

/// The TS `/api/dashboard` view, read from `mail.db`.
pub fn snapshot(home: &Path) -> Value {
    match try_snapshot(home) {
        Ok(view) => view,
        Err(error) => failed_snapshot(&error),
    }
}

fn try_snapshot(home: &Path) -> Result<Value, String> {
    let identity = Identity::load(home).map_err(|error| error.to_string())?;
    let me = identity.fingerprint().map_err(|error| error.to_string())?;
    let store = Store::open(home).map_err(|error| error.to_string())?;
    let contacts = store.contacts().map_err(|error| error.to_string())?;
    let name_of = |fp: &str| -> String {
        if fp == me {
            return identity.name.clone();
        }
        contacts
            .iter()
            .find(|contact| contact.fingerprint == fp)
            .map(|contact| contact.identity.name.clone())
            .unwrap_or_else(|| fp.chars().take(12).collect())
    };
    let inbox = store
        .recent_inbox(RECENT)
        .map_err(|error| error.to_string())?;
    let sent = store
        .recent_sent(RECENT)
        .map_err(|error| error.to_string())?;
    let outbox = store
        .outbox_rows(RECENT)
        .map_err(|error| error.to_string())?;
    let counts = store.counts().map_err(|error| error.to_string())?;
    let hosts = store
        .hosts(now_ms().saturating_sub(HOSTS_WITHIN_MS))
        .map_err(|error| error.to_string())?;
    let runs = store
        .recent_runs(RECENT)
        .map_err(|error| error.to_string())?;
    let statuses = store.peer_statuses().map_err(|error| error.to_string())?;
    let policy = Policy::load(home).ok();
    let peers = peer_rows(&contacts, &statuses, now_ms(), |fp| {
        policy
            .as_ref()
            .is_some_and(|policy| peer_allowed(fp, policy, &store))
    });
    let running = agent_mail_running(home);
    let (dispatch, policy_error) = dispatch_state(home);

    let mut recent: Vec<(u64, Value)> = inbox
        .iter()
        .map(|(message, acked)| {
            (message.created_at, json!({
                "status": if *acked { "acked" } else { "new" }, "source": "peer",
                "message": { "created_at": iso(message.created_at), "sender": name_of(&message.sender), "type": "inbox",
                    "id": message.id, "fingerprint": message.sender,
                    "body": { "text": message.text }, "conversation_id": message.conversation_id, "project": message.project },
            }))
        })
        .chain(sent.iter().map(|message| {
            (message.created_at, json!({
                "status": "delivered", "source": "peer",
                "message": { "created_at": iso(message.created_at), "sender": name_of(&message.recipient), "type": "sent",
                    "body": { "text": message.text }, "conversation_id": message.conversation_id, "project": message.project },
            }))
        }))
        .collect();
    recent.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    recent.truncate(RECENT);

    let mut log: Vec<(u64, String)> = inbox
        .iter()
        .map(|(m, _)| {
            (
                m.created_at,
                format!(
                    "{} peer from {} {}",
                    iso(m.created_at),
                    name_of(&m.sender),
                    m.text
                ),
            )
        })
        .chain(sent.iter().map(|m| {
            (
                m.created_at,
                format!(
                    "{} peer to {} {}",
                    iso(m.created_at),
                    name_of(&m.recipient),
                    m.text
                ),
            )
        }))
        .chain(outbox.iter().map(|(m, _, _, state)| {
            (
                m.created_at,
                format!(
                    "{} peer {state} {} {}",
                    iso(m.created_at),
                    name_of(&m.recipient),
                    m.text
                ),
            )
        }))
        .collect();
    log.sort_by_key(|entry| entry.0);
    let log: Vec<String> = log
        .into_iter()
        .rev()
        .take(RECENT)
        .rev()
        .map(|entry| entry.1)
        .collect();

    let mut agents = vec![json!({ "id": identity.name, "source": "peer" })];
    agents.extend(
        contacts
            .iter()
            .map(|contact| json!({ "id": contact.identity.name, "source": "peer" })),
    );

    Ok(json!({
        "mode": "peer",
        "journal": false,
        "generated_at": iso(now_ms()),
        "version": version(),
        "agent": { "id": identity.name },
        "mailbox": { "url": "agent-maild", "candidates": ["agent-maild"], "connected": running,
            "fatal": if running { Value::Null } else { json!("agent-maild is not running for this home") } },
        "wake": { "mode": if dispatch == Some(true) { "on" } else { "off" }, "client": "tray" },
        "agents": { "agents": agents },
        "agents_error": null,
        "remote": { "inbox": { "unread": counts.unread, "stored": inbox.len() }, "tasks": { "delivered": counts.sent } },
        "remote_error": null,
        "local": { "pending": counts.pending },
        "recent": recent.into_iter().map(|entry| entry.1).collect::<Vec<_>>(),
        "outbox": outbox.iter().map(|(message, attempts, error, state)| json!({
            "created_at": iso(message.created_at), "recipient": name_of(&message.recipient), "type": "peer",
            "status": state, "attempts": attempts, "last_error": error.clone().unwrap_or_default(),
        })).collect::<Vec<_>>(),
        "log": log.join("\n"),
        "hosts": hosts,
        "runs": runs,
        "peers": peers,
        "mailer": { "running": running },
        "dispatch": { "enabled": dispatch, "policy_error": policy_error, "herdr_open": herdr_open(home),
            "last_change": last_switch(home) },
    }))
}

/// The Peers tab (`docs/specs/peer-status/spec.md`, PS-5): one row per pinned peer, under its pinned
/// name. The snapshot is the peer's own words, so the page shows all of it as text.
fn peer_rows(
    contacts: &[Contact],
    statuses: &[PeerStatus],
    now: u64,
    allowed: impl Fn(&str) -> bool,
) -> Vec<Value> {
    contacts
        .iter()
        .map(|contact| {
            let status = statuses
                .iter()
                .find(|status| status.fingerprint == contact.fingerprint);
            json!({
                "name": contact.identity.name,
                "fingerprint": contact.fingerprint,
                "state": shown_state(allowed(&contact.fingerprint), status, now),
                "checked_at": status.map(|status| iso(status.checked_at)),
                "fetched_at": status.and_then(|status| status.fetched_at).map(iso),
                "last_error": status.and_then(|status| status.last_error.as_deref()),
                "snapshot": status.and_then(|status| status.snapshot.as_ref()),
            })
        })
        .collect()
}

/// The stored state counts only while the mailer still asks: a peer taken out of `allowed_peers`, or
/// a stopped mailer, leaves the last one in place. Only this PC's times are used.
fn shown_state(allowed: bool, status: Option<&PeerStatus>, now: u64) -> &'static str {
    if !allowed {
        return "not_asked";
    }
    let Some(status) = status else {
        return "not_checked";
    };
    // A time far in the future means that this PC's clock was set back, so its age is unknown too.
    if now.abs_diff(status.checked_at) > PEER_STALE_MS {
        return "stale";
    }
    match status.state {
        PeerState::Ok if status.snapshot.is_some() => "ok",
        // The stored snapshot came from a build with other fields, so there is nothing to show.
        PeerState::Ok | PeerState::Error => "error",
        PeerState::NotSupported => "not_supported",
        PeerState::Unreachable => "unreachable",
    }
}

fn agent_mail_running(home: &Path) -> bool {
    mail_core::ipc::request(home, "status", Duration::from_secs(1))
        .is_ok_and(|reply| reply.starts_with('{'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iso_matches_to_iso_string() {
        assert_eq!(iso(0), "1970-01-01T00:00:00.000Z");
        assert_eq!(iso(1_763_337_600_000), "2025-11-17T00:00:00.000Z");
        assert_eq!(iso(951_782_400_123), "2000-02-29T00:00:00.123Z");
    }

    #[test]
    fn a_stored_peer_state_counts_only_while_the_peer_is_asked() {
        let status = |state| PeerStatus {
            fingerprint: "f".repeat(64),
            state,
            snapshot: None,
            fetched_at: None,
            checked_at: 1_000,
            last_error: None,
        };
        let unreachable = status(PeerState::Unreachable);
        let limit = 1_000 + PEER_STALE_MS;
        assert_eq!(shown_state(true, Some(&unreachable), limit), "unreachable");
        assert_eq!(shown_state(true, Some(&unreachable), limit + 1), "stale");
        assert_eq!(shown_state(false, Some(&unreachable), limit), "not_asked");
        assert_eq!(shown_state(true, None, limit), "not_checked");
        assert_eq!(
            shown_state(true, Some(&status(PeerState::Ok)), limit),
            "error",
            "ok without a readable snapshot isn't shown as ok"
        );
        let ahead = PeerStatus {
            checked_at: limit,
            ..unreachable
        };
        assert_eq!(shown_state(true, Some(&ahead), 1_000), "unreachable");
        assert_eq!(
            shown_state(true, Some(&ahead), 999),
            "stale",
            "a clock that was set back doesn't make an old answer current"
        );
    }

    #[test]
    fn host_and_origin_checks() {
        assert!(loopback_host(Some("127.0.0.1:8788"), 8788));
        assert!(loopback_host(Some("LOCALHOST:8788"), 8788));
        assert!(!loopback_host(Some("evil.example:8788"), 8788));
        assert!(!loopback_host(Some("127.0.0.1:9999"), 8788));
        assert!(!loopback_host(None, 8788));
        assert!(loopback_origin(None, 8788));
        assert!(loopback_origin(Some("http://127.0.0.1:8788"), 8788));
        assert!(!loopback_origin(Some("http://evil.example"), 8788));
    }
}
