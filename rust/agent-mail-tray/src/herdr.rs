//! Herdr on this PC (ADR 0008): opens a Claude session in a visible tab when the owner clicks.
//!
//! Text typed into a terminal carries the user's authority, so nothing a peer wrote is passed here:
//! callers give fixed words and checked ids. Herdr's answers are read strictly, and anything
//! unexpected is a failure.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use mail_core::dispatch::HerdrPolicy;
use serde_json::{json, Value};

use crate::runner::{run_with_timeout, Spawned};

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

/// `herdr-app`: the owner's path, else Herdr's own install folder, else PATH.
fn app_command(policy: &HerdrPolicy) -> PathBuf {
    if let Some(path) = &policy.app_command {
        return path.clone();
    }
    let installed = std::env::var_os("LOCALAPPDATA").map(|local| {
        Path::new(&local)
            .join("Programs")
            .join("herdr-app")
            .join("herdr-app.exe")
    });
    installed
        .filter(|path| path.is_file())
        .unwrap_or_else(|| "herdr-app".into())
}

/// Runs one Herdr command and returns its JSON object, or one plain line saying what went wrong.
fn run(program: &Path, args: &[&str]) -> Result<Value, String> {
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
    let (code, stdout) = match run_with_timeout(command, "", TIMEOUT) {
        Spawned::NotFound => return Err("Herdr isn't installed here".into()),
        Spawned::Failed => return Err("Herdr could not be started".into()),
        Spawned::TimedOut => {
            return Err(
                "Herdr did not answer in time; look at its window before trying again".into(),
            )
        }
        Spawned::Exited { code, stdout, .. } => (code, stdout),
    };
    let answer = serde_json::from_str::<Value>(stdout.trim())
        .ok()
        .filter(Value::is_object)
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
    let app = app_command(policy);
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
