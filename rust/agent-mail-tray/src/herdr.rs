//! Herdr on this PC (ADR 0008): opens a Claude session in a visible tab when the owner clicks, and types
//! a fixed notice into an idle session as the last way to wake it.
//!
//! Text typed into a terminal carries the user's authority, so nothing a peer wrote is passed here:
//! callers give fixed words and checked ids. Herdr's answers are read strictly, and anything
//! unexpected is a failure.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mail_core::dispatch::HerdrPolicy;
use serde_json::{json, Value};

use crate::live::{is_alive, process_start, read_record, ClaudeSession};
use crate::runner::{run_tied, Spawned};

/// One click makes at most a list, then a new tab or a few tries at focusing one: under 30 s in all.
const TIMEOUT: Duration = Duration::from_secs(10);
/// Herdr lists a new tab a moment before it can focus it, so a refused focus is tried again this long.
const FOCUS_FOR: Duration = Duration::from_secs(6);
const REFUSED: &str = "Herdr refused: ";
/// The Herdr space that holds the tabs the tray opens.
const SPACE: &str = "agent-mail";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Opened {
    New,
    /// The tab was there already and was brought forward.
    Shown,
}

/// The owner's path, else Herdr's own install folder, else PATH.
fn find(given: &Option<PathBuf>, folder: &str, name: &str) -> PathBuf {
    if let Some(path) = given {
        return path.clone();
    }
    let installed = std::env::var_os("LOCALAPPDATA").map(|local| {
        Path::new(&local)
            .join("Programs")
            .join(folder)
            .join(format!("{name}.exe"))
    });
    installed
        .filter(|path| path.is_file())
        .unwrap_or_else(|| name.into())
}

/// Runs one Herdr command and returns its JSON object, or one plain line saying what went wrong.
fn run(program: &Path, args: &[&str]) -> Result<Value, String> {
    run_for(program, args, TIMEOUT)
}

fn run_for(program: &Path, args: &[&str], timeout: Duration) -> Result<Value, String> {
    // A missing `.cmd` would still start `cmd.exe`, so a given path is checked first.
    if program.is_absolute() && !program.is_file() {
        return Err("Herdr isn't installed here".into());
    }
    let mut command = Command::new(program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // The tray may have been started from a Claude session or a Herdr terminal. Neither may decide
    // which Herdr answers or who the caller is.
    for (key, _) in std::env::vars_os() {
        let name = key.to_string_lossy().to_ascii_uppercase();
        if name.starts_with("CLAUDE") || name.starts_with("HC_") {
            command.env_remove(&key);
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    let (code, stdout, stderr) = match run_tied(command, "", timeout) {
        Spawned::NotFound => return Err("Herdr isn't installed here".into()),
        Spawned::Failed => return Err("Herdr could not be started".into()),
        Spawned::TimedOut => {
            return Err(
                "Herdr did not answer in time; look at its window before trying again".into(),
            )
        }
        Spawned::Exited {
            code,
            stdout,
            stderr,
        } => (code, stdout, stderr),
    };
    // `hc` writes its errors to stderr, `herdr-app` to stdout.
    let answer = [stdout, stderr]
        .iter()
        .find_map(|text| {
            serde_json::from_str::<Value>(text.trim())
                .ok()
                .filter(Value::is_object)
        })
        .ok_or("Herdr gave no usable answer; is its window open?")?;
    if let Some(error) = answer.get("error") {
        let text = error
            .get("message")
            .unwrap_or(error)
            .as_str()
            .unwrap_or("unknown error");
        let text: String = text.chars().filter(|c| !c.is_control()).take(200).collect();
        return Err(format!("{REFUSED}{text}"));
    }
    if code != Some(0) {
        return Err("Herdr reported a failure".into());
    }
    Ok(answer)
}

/// Opens `claude` with `prompt` in `folder`, in a tab called `name` on this PC. A tab with that name
/// is brought forward instead. Callers hold a lock, so two clicks can't both find no tab.
pub fn open_session(
    policy: &HerdrPolicy,
    folder: &Path,
    name: &str,
    prompt: &str,
) -> Result<Opened, String> {
    let app = find(&policy.app_command, "herdr-app", "herdr-app");
    let list = run(&app, &["ls"])?;
    let spaces = list
        .get("spaces")
        .and_then(Value::as_array)
        .ok_or("Herdr listed no spaces")?;
    // `machine` is null for this PC, and must say so. Other machines' tabs can have any name.
    let local: Vec<&Value> = spaces
        .iter()
        .filter(|space| space.get("machine").is_some_and(Value::is_null))
        .collect();
    let tab = local
        .iter()
        .filter_map(|space| space.get("tabs")?.as_array())
        .flatten()
        .find(|tab| tab.get("name").and_then(Value::as_str) == Some(name));
    if let Some(tab) = tab {
        let terminal = tab
            .pointer("/terminals/0/terminal")
            .and_then(Value::as_str)
            .ok_or("the tab for this conversation has no terminal; close it and try again")?;
        let args = json!({ "terminal": terminal }).to_string();
        let deadline = Instant::now() + FOCUS_FOR;
        return loop {
            match run(&app, &["do", "agent.focus", &args]) {
                Ok(_) => break Ok(Opened::Shown),
                Err(why) if !why.starts_with(REFUSED) || Instant::now() >= deadline => {
                    break Err(why)
                }
                Err(_) => std::thread::sleep(Duration::from_millis(500)),
            }
        };
    }

    let folder = folder
        .to_str()
        .ok_or("the folder's path isn't plain text")?;
    let argv = json!(["claude", "-n", name, prompt]);
    let home = local
        .iter()
        .find(|space| space.get("name").and_then(Value::as_str) == Some(SPACE))
        .and_then(|space| space.get("id")?.as_str());
    // Always name the space or the machine: without one, Herdr uses the selected space, which can
    // belong to another PC.
    let (command, args) = match home {
        Some(space) => (
            "tab.new",
            json!({ "space": space, "name": name, "folder": folder, "argv": argv, "focus": true }),
        ),
        None => (
            "space.new",
            json!({ "name": SPACE, "tab": name, "machine": "", "folder": folder, "argv": argv, "focus": true }),
        ),
    };
    let made = run(&app, &["do", command, &args.to_string()])?;
    if made.get("terminal").and_then(Value::as_str).is_none() {
        return Err("Herdr didn't confirm the new tab; look at its window".into());
    }
    Ok(Opened::New)
}

/// `hc send` holds back while a person types, but 60 s after their last key it submits their draft with
/// the notice. Stopping `hc` cancels the send (tested with 0.1.23), and `hc` ends with the tray. So a draft
/// begun after the check is safe while reading the screen and sending take well under 60 s together.
const SEND_TIMEOUT: Duration = Duration::from_secs(20);
const _: () = assert!(TIMEOUT.as_secs() + SEND_TIMEOUT.as_secs() <= 30);

/// The limit for finding a session's terminal, however many terminals there are.
const LOOKUP: Duration = Duration::from_secs(20);

/// Types `notice` into the terminal on this PC that certainly holds `session`, if it is idle.
pub fn wake_session(
    policy: &HerdrPolicy,
    records: &Path,
    session: &ClaudeSession,
    live: &[ClaudeSession],
    notice: &str,
) -> Result<(), String> {
    let hc = find(&policy.hc_command, "herdr-core", "hc");
    let parents = parents();
    let chain = ancestry(session.pid, &parents);
    let deadline = Instant::now() + LOOKUP;
    let ask = |args: &[&str]| {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("finding the terminal took too long".to_owned());
        }
        run_for(&hc, args, left.min(TIMEOUT))
    };
    let list = ask(&["ls", "--json"])?;
    let addresses = list
        .get("terminals")
        .and_then(Value::as_array)
        .ok_or("Herdr listed no terminals")?
        .iter()
        .filter_map(|terminal| terminal.get("address")?.as_str())
        .filter(|address| local_address(address));
    let mut found = Vec::new();
    for address in addresses {
        let terminal = ask(&["get", address, "--json"])?;
        let pid = terminal
            .get("pid")
            .and_then(Value::as_u64)
            .and_then(|pid| u32::try_from(pid).ok());
        if pid.is_some_and(|pid| chain.contains(&pid)) {
            found.push((pid, terminal));
        }
    }
    let [(Some(pid), terminal)] = found.as_slice() else {
        return Err(match found.len() {
            0 => "the session isn't in a Herdr terminal".into(),
            _ => "several terminals could hold the session".into(),
        });
    };
    let address = idle_address(terminal)?;
    let session = only_session(*pid, live, &parents)?;
    type_notice(&hc, address, records, session, notice)
}

/// Types `notice` into the terminal the owner named, if it is on this PC and holds one idle Claude session.
pub fn wake_named(
    policy: &HerdrPolicy,
    records: &Path,
    name: &str,
    live: &[ClaudeSession],
    notice: &str,
) -> Result<(), String> {
    let hc = find(&policy.hc_command, "herdr-core", "hc");
    let terminal = run(&hc, &["get", name, "--json"])?;
    if terminal.get("name").and_then(Value::as_str) != Some(name) {
        return Err("no terminal has that name".into());
    }
    let address = idle_address(&terminal)?;
    // Herdr can go on reporting Claude Code after it has ended and a shell is in front again.
    let pid = terminal
        .get("pid")
        .and_then(Value::as_u64)
        .and_then(|pid| u32::try_from(pid).ok())
        .ok_or("the terminal has no process")?;
    let session = only_session(pid, live, &parents())?;
    type_notice(&hc, address, records, session, notice)
}

/// The one live session that runs inside the terminal whose program is `pid`.
fn only_session<'a>(
    pid: u32,
    live: &'a [ClaudeSession],
    parents: &HashMap<u32, u32>,
) -> Result<&'a ClaudeSession, String> {
    let mut inside = live
        .iter()
        .filter(|session| ancestry(session.pid, parents).contains(&pid));
    match (inside.next(), inside.next()) {
        (Some(session), None) => Ok(session),
        (None, _) => Err("no live Claude session runs in that terminal".into()),
        _ => Err("several sessions run in that terminal".into()),
    }
}

fn local_address(address: &str) -> bool {
    !address.is_empty()
        && !address.starts_with('-')
        && address.chars().all(|c| c.is_ascii_alphanumeric())
}

/// The address of a terminal on this PC in which Claude Code reports `idle`.
fn idle_address(terminal: &Value) -> Result<&str, String> {
    let address = terminal
        .get("address")
        .and_then(Value::as_str)
        .filter(|address| local_address(address))
        .ok_or("the terminal isn't on this PC")?;
    if terminal.get("state").and_then(Value::as_str) != Some("live") {
        return Err("the terminal has finished".into());
    }
    // Only Claude Code's input line can be checked for a draft, and a plain shell would run the notice.
    if terminal.pointer("/status/app").and_then(Value::as_str) != Some("claude-code") {
        return Err("the terminal doesn't report Claude Code".into());
    }
    let state = terminal.pointer("/status/state").and_then(Value::as_str);
    if state != Some("idle") {
        return Err("the session isn't idle".into());
    }
    Ok(address)
}

/// The last checks, then the only place that types. `session` is the one in the terminal.
fn type_notice(
    hc: &Path,
    address: &str,
    records: &Path,
    session: &ClaudeSession,
    notice: &str,
) -> Result<(), String> {
    let screen = run(hc, &["read", address, "--json"])?;
    let text = screen
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if screen.get("complete") != Some(&Value::Bool(true)) || !input_is_empty(text) {
        return Err("the input line isn't empty".into());
    }
    // The same process can have moved on to another session meanwhile (/clear, resume), or ended.
    let same = read_record(records, session.pid)
        .is_some_and(|fresh| fresh.session_id == session.session_id && is_alive(&fresh));
    if !same {
        return Err("the session is gone".into());
    }
    // `--if idle` checks again at the moment of typing. Never `--force`.
    let sent = run_for(
        hc,
        &["send", "--json", "--if", "idle", address, notice],
        SEND_TIMEOUT,
    )?;
    match sent.get("turn") {
        Some(_) => Ok(()),
        None => Err("Herdr didn't confirm the notice".into()),
    }
}

/// Whether Claude Code's input box is one empty line between its two rules, with nothing below it but
/// its indented status lines. Anything else, a screen this doesn't recognise included, counts as a draft.
fn input_is_empty(screen: &str) -> bool {
    let lines: Vec<&str> = screen.lines().collect();
    let Some(at) = lines.iter().rposition(|line| line.starts_with('❯')) else {
        return false;
    };
    let rule = |line: Option<&&str>| line.is_some_and(|line| line.starts_with("───"));
    // An old box can stay on the screen above the real input, a dialog or a shell prompt.
    let status = |line: &&str| {
        line.trim().is_empty()
            || (line.starts_with("  ") && !line.contains("───") && !line.contains('❯'))
    };
    lines[at].trim_start_matches('❯').trim().is_empty()
        && rule(at.checked_sub(1).and_then(|above| lines.get(above)))
        && rule(lines.get(at + 1))
        && lines[at + 2..].iter().all(status)
}

/// `pid` and its parent processes, nearest first.
fn ancestry(pid: u32, parents: &HashMap<u32, u32>) -> Vec<u32> {
    let mut chain = vec![pid];
    let mut child = pid;
    while let Some(&parent) = parents.get(&child) {
        // A parent that ended can have its number reused by a younger process: that isn't a parent.
        let older = match (process_start(parent), process_start(child)) {
            (Some(parent), Some(child)) => parent <= child,
            _ => false,
        };
        if chain.contains(&parent) || !older {
            break;
        }
        chain.push(parent);
        child = parent;
    }
    chain
}

/// The parent of every process on this PC.
#[cfg(windows)]
fn parents() -> HashMap<u32, u32> {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    let mut table = HashMap::new();
    // SAFETY: the handle is checked and closed, and the entry's size is set as the API requires.
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snapshot == INVALID_HANDLE_VALUE {
            return table;
        }
        let mut entry: PROCESSENTRY32W = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snapshot, &mut entry);
        while more != 0 {
            table.insert(entry.th32ProcessID, entry.th32ParentProcessID);
            more = Process32NextW(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
    }
    table
}

/// Elsewhere only a terminal whose own program is the session can be matched.
#[cfg(not(windows))]
fn parents() -> HashMap<u32, u32> {
    HashMap::new()
}

#[cfg(test)]
mod tests {
    use super::input_is_empty;

    #[test]
    fn only_an_input_box_that_is_visibly_empty_counts_as_empty() {
        let rule = "────────────────── name ─";
        let screen = |input: &str| {
            format!("❯ an earlier prompt\n\n● Done.\n\n{rule}\n{input}\n{rule}\n  status line\n")
        };
        for empty in ["❯", "❯ ", "❯\u{a0}"] {
            assert!(input_is_empty(&screen(empty)), "{empty:?}");
        }
        for draft in [
            "❯ half a thou",
            "❯ \n  second line",
            "❯ first\n  second",
            "> ",
            "",
        ] {
            assert!(!input_is_empty(&screen(draft)), "{draft:?}");
        }
        for below in [
            format!("{rule}\n! git push origin\n{rule}\n  status"),
            format!("{rule}\n  the end of a long draft\n{rule}\n  status"),
            "  Do you want to proceed?\n  ❯ 1. Yes\n    2. No".into(),
            "PS D:\\x> del old".into(),
            "$ rm old".into(),
        ] {
            assert!(!input_is_empty(&(screen("❯ ") + &below)), "{below:?}");
        }
        assert!(!input_is_empty(""));
        assert!(!input_is_empty("❯"));
        assert!(!input_is_empty("❯ an earlier prompt\n● Done."));
    }
}
