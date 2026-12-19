//! Headless runs (ADR 0005 decision 7). T-6 has the Claude CLI at read tier; the swarm and API
//! runners, the other tiers and the fallback chain arrive with T-8.
//!
//! The prompt goes on stdin, never on the command line. The folder is the working directory, the
//! tools are read-only, no MCP server is loaded, and the run can't outlive its time limit: the whole
//! process tree is killed.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::Value;

/// Everything a runner needs; all of it comes from `policy.json` or the consumer, none from mail.
#[derive(Clone)]
pub struct RunRequest {
    pub run_id: String,
    pub home: PathBuf,
    pub workspace: PathBuf,
    pub prompt: String,
    pub reply_file: PathBuf,
    /// For the run-bound reply tools (`agent-mail mcp --run`); passed only in the environment.
    pub run_token: String,
    pub timeout: Duration,
    pub budget_usd: f64,
    pub model: Option<String>,
}

/// The prompt and run token never appear in debug output.
impl std::fmt::Debug for RunRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunRequest")
            .field("run_id", &self.run_id)
            .field("home", &self.home)
            .field("workspace", &self.workspace)
            .field("prompt", &format_args!("<{} bytes>", self.prompt.len()))
            .field("reply_file", &self.reply_file)
            .field("run_token", &format_args!("<redacted>"))
            .field("timeout", &self.timeout)
            .field("budget_usd", &self.budget_usd)
            .field("model", &self.model)
            .finish()
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct RunResult {
    /// `ok`, `not_installed`, `auth_required`, `rate_limited`, `timeout`, `empty_output` or `error`.
    pub outcome: String,
    /// `structured_output.reply` from the run's JSON result, when the run ended normally.
    pub stdout_reply: Option<String>,
    pub cost_usd: Option<f64>,
}

pub trait Runner: Send + Sync {
    fn name(&self) -> &str;
    fn run(&self, request: &RunRequest) -> RunResult;
}

/// `claude -p` at read tier.
pub struct ClaudeRunner {
    /// `claude` on PATH unless `dispatch.claude_command` names an absolute path.
    pub command: PathBuf,
    /// `dispatch.claude_env_file`: where the run's `ANTHROPIC_API_KEY` comes from, if anywhere.
    pub env_file: Option<PathBuf>,
}

/// Gives a headless `claude` the `ANTHROPIC_API_KEY` from `dispatch.claude_env_file`, read now so a
/// rotated key needs no restart. With no file or no key the environment is left alone, so the run
/// uses whatever the tray inherited (normally the logged-in account). The key goes only into the
/// child's environment, never into args or logs.
pub fn set_claude_key(command: &mut Command, env_file: Option<&Path>) {
    const KEY: &str = "ANTHROPIC_API_KEY";
    if let Some(key) = env_file.and_then(|path| mail_core::dispatch::env_file_value(path, KEY)) {
        command.env(KEY, key);
    }
}

const READ_TOOLS: [&str; 3] = ["Read", "Grep", "Glob"];
const MAX_OUTPUT: usize = 100 * 1024;
/// `--json-schema` for the run's answer (#61). The reply comes back in `structured_output.reply`, so
/// it never carries a preamble about files the run couldn't write.
pub const REPLY_SCHEMA: &str = r#"{"type":"object","properties":{"reply":{"type":"string","description":"The reply text exactly as it should be sent, with nothing before or after it."}},"required":["reply"],"additionalProperties":false}"#;

impl ClaudeRunner {
    pub fn args(request: &RunRequest) -> Vec<String> {
        let mut args: Vec<String> = vec![
            "-p".into(),
            "--output-format".into(),
            "json".into(),
            "--permission-mode".into(),
            "dontAsk".into(),
        ];
        args.push("--tools".into());
        args.extend(READ_TOOLS.iter().map(|tool| tool.to_string()));
        args.push("--allowedTools".into());
        args.extend(READ_TOOLS.iter().map(|tool| tool.to_string()));
        args.extend(
            [
                "--strict-mcp-config",
                "--no-session-persistence",
                "--disable-slash-commands",
                "--max-budget-usd",
            ]
            .iter()
            .map(|arg| arg.to_string()),
        );
        args.push(format!("{}", request.budget_usd));
        args.push("--json-schema".into());
        args.push(REPLY_SCHEMA.into());
        if let Some(model) = &request.model {
            args.push("--model".into());
            args.push(model.clone());
        }
        args
    }
}

impl Runner for ClaudeRunner {
    fn name(&self) -> &str {
        "claude"
    }

    fn run(&self, request: &RunRequest) -> RunResult {
        let mut command = Command::new(&self.command);
        command
            .args(Self::args(request))
            .current_dir(&request.workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // A run must not inherit the calling Claude session's settings or identity.
        for (key, _) in std::env::vars_os() {
            if key
                .to_string_lossy()
                .to_ascii_uppercase()
                .starts_with("CLAUDE")
            {
                command.env_remove(&key);
            }
        }
        set_claude_key(&mut command, self.env_file.as_deref());
        command
            .env("AGENT_MAIL_RUN_ID", &request.run_id)
            .env("AGENT_MAIL_REPLY_FILE", &request.reply_file)
            .env("AGENT_MAIL_RUN_TOKEN", &request.run_token)
            .env("AGENT_MAIL_HOME", &request.home)
            // The user's hooks still run in `claude -p`; this keeps other threads' mail out.
            .env(mail_core::runs::NO_INJECT_ENV, "1");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let (code, stdout, stderr) =
            match run_with_timeout(command, &request.prompt, request.timeout) {
                Spawned::NotFound => return failed("not_installed"),
                Spawned::Failed => return failed("error"),
                Spawned::TimedOut => return failed("timeout"),
                Spawned::Exited {
                    code,
                    stdout,
                    stderr,
                } => (code, stdout, stderr),
            };
        classify(code, &stdout, &stderr)
    }
}

fn failed(outcome: &str) -> RunResult {
    RunResult {
        outcome: outcome.into(),
        stdout_reply: None,
        cost_usd: None,
    }
}

/// Reads Claude's `--output-format json` result and names the outcome. The reply is
/// `structured_output.reply`. A clean run that ends without it (for example Claude declined) is
/// `empty_output`; its free text is never sent. A run the CLI reports as an error stays an error.
pub fn classify(code: Option<i32>, stdout: &str, stderr: &str) -> RunResult {
    let result: Option<Value> = stdout
        .lines()
        .rev()
        .find_map(|line| {
            serde_json::from_str::<Value>(line.trim())
                .ok()
                .filter(|value| value.get("result").is_some() || value.get("is_error").is_some())
        })
        .or_else(|| serde_json::from_str::<Value>(stdout.trim()).ok());
    let cost = result
        .as_ref()
        .and_then(|value| value.get("total_cost_usd")?.as_f64());
    let is_error = result
        .as_ref()
        .and_then(|value| value.get("is_error")?.as_bool())
        .unwrap_or(code != Some(0));
    let text = result
        .as_ref()
        .and_then(|value| value.get("result")?.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    let reply = result
        .as_ref()
        .and_then(|value| value.get("structured_output")?.get("reply")?.as_str())
        .unwrap_or("")
        .trim()
        .to_owned();
    if is_error || code != Some(0) {
        let haystack = format!("{text}\n{stderr}").to_ascii_lowercase();
        // A CLI too old for --json-schema refuses the flag up front: the capability is missing,
        // so it falls back like a missing command (AC-16, af-7e30j).
        let outcome = if haystack.contains("unknown option") && haystack.contains("--json-schema") {
            "not_installed"
        } else if haystack.contains("rate limit") || haystack.contains("rate_limit") {
            "rate_limited"
        } else if haystack.contains("log in")
            || haystack.contains("login")
            || haystack.contains("auth")
            || haystack.contains("api key")
        {
            "auth_required"
        } else {
            "error"
        };
        return RunResult {
            outcome: outcome.into(),
            stdout_reply: None,
            cost_usd: cost,
        };
    }
    if reply.is_empty() {
        return RunResult {
            outcome: "empty_output".into(),
            stdout_reply: None,
            cost_usd: cost,
        };
    }
    RunResult {
        outcome: "ok".into(),
        stdout_reply: Some(reply),
        cost_usd: cost,
    }
}

pub(crate) enum Spawned {
    NotFound,
    Failed,
    TimedOut,
    Exited {
        code: Option<i32>,
        stdout: String,
        stderr: String,
    },
}

/// Spawns, writes the prompt to stdin, and waits; on timeout kills the whole process tree.
pub(crate) fn run_with_timeout(command: Command, input: &str, timeout: Duration) -> Spawned {
    match spawn(command) {
        Ok(child) => wait_for(child, input, timeout),
        Err(failed) => failed,
    }
}

/// Like `run_with_timeout`, but the program also ends when this process does, even by a crash.
/// Programs that it starts itself are left alone.
pub(crate) fn run_tied(command: Command, input: &str, timeout: Duration) -> Spawned {
    let child = match spawn(command) {
        Ok(child) => child,
        Err(failed) => return failed,
    };
    #[cfg(windows)]
    let (child, _tie) = {
        let mut child = child;
        match Tie::new(&child) {
            Some(tie) => (child, tie),
            // A quick program may have ended before it could be tied.
            None if matches!(child.try_wait(), Ok(Some(_))) => {
                return wait_for(child, input, timeout)
            }
            None => {
                let _ = child.kill();
                let _ = child.wait();
                return Spawned::Failed;
            }
        }
    };
    wait_for(child, input, timeout)
}

/// A Windows job that ends its program when the last handle closes, which Windows does for a process
/// that ended in any way.
#[cfg(windows)]
struct Tie(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
impl Tie {
    fn new(child: &Child) -> Option<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK,
        };
        // SAFETY: the job handle is checked and owned by `Tie`, the structure and its size match the
        // information class, and the child's handle stays open during the call.
        unsafe {
            let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
            if job.is_null() {
                return None;
            }
            let tie = Tie(job);
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            limits.BasicLimitInformation.LimitFlags =
                JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
            let set = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                std::mem::size_of_val(&limits) as u32,
            );
            (set != 0 && AssignProcessToJobObject(job, child.as_raw_handle()) != 0).then_some(tie)
        }
    }
}

#[cfg(windows)]
impl Drop for Tie {
    fn drop(&mut self) {
        // SAFETY: the handle is this job's own and is closed once.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.0) };
    }
}

fn spawn(mut command: Command) -> Result<Child, Spawned> {
    command.spawn().map_err(|error| match error.kind() {
        std::io::ErrorKind::NotFound => Spawned::NotFound,
        _ => Spawned::Failed,
    })
}

fn wait_for(mut child: Child, input: &str, timeout: Duration) -> Spawned {
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(input.as_bytes());
    }
    let read = |pipe: Option<Box<dyn Read + Send>>| {
        let (sender, text) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buffer = Vec::new();
            if let Some(mut pipe) = pipe {
                let _ = pipe
                    .by_ref()
                    .take(MAX_OUTPUT as u64)
                    .read_to_end(&mut buffer);
                // Drain the rest so the child never blocks on a full pipe.
                let _ = std::io::copy(&mut pipe, &mut std::io::sink());
            }
            let _ = sender.send(String::from_utf8_lossy(&buffer).into_owned());
        });
        text
    };
    let stdout = read(
        child
            .stdout
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
    );
    let stderr = read(
        child
            .stderr
            .take()
            .map(|pipe| Box::new(pipe) as Box<dyn Read + Send>),
    );
    let deadline = Instant::now() + timeout;
    let code = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.code(),
            Ok(None) if Instant::now() >= deadline => {
                kill_tree(child.id());
                let _ = child.kill();
                let _ = child.wait();
                return Spawned::TimedOut;
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(_) => return Spawned::Failed,
        }
    };
    // A process can exit and leave a child holding its pipes, so reading them is limited too.
    let rest = |text: std::sync::mpsc::Receiver<String>| {
        let left = deadline.saturating_duration_since(Instant::now());
        text.recv_timeout(left.max(PIPE_GRACE))
    };
    let Ok(stdout) = rest(stdout) else {
        return Spawned::TimedOut;
    };
    Spawned::Exited {
        code,
        stdout,
        stderr: rest(stderr).unwrap_or_default(),
    }
}

/// The least time the output gets after the process has exited.
const PIPE_GRACE: Duration = Duration::from_secs(2);

fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let _ = Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000)
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill").args(["-9", &pid.to_string()]).status();
    }
}

/// The reply file's text, when the run wrote one.
pub fn reply_file_text(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// AC-14 (b) then (c): the run's structured `reply` wins over a non-empty `reply.md`. The structured
/// reply counts only for `ok`; `reply.md` counts whenever the run ended cleanly, including with an
/// empty stdout result.
pub fn collected_reply(
    outcome: &str,
    reply_file: Option<String>,
    stdout_reply: Option<String>,
) -> Option<String> {
    match outcome {
        "ok" => stdout_reply.or(reply_file),
        "empty_output" => reply_file,
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn a_child_that_keeps_the_output_open_cannot_hold_the_caller() {
        let mut command = Command::new("cmd");
        command
            .args(["/d", "/c", "start", "/b", "ping", "-n", "15", "127.0.0.1"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let started = Instant::now();
        let ended = run_with_timeout(command, "", Duration::from_secs(1));
        assert!(matches!(ended, Spawned::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(8));
    }

    #[cfg(windows)]
    #[test]
    fn a_tied_program_ends_when_its_tie_is_gone() {
        let mut child = Command::new("ping")
            .args(["-n", "60", "127.0.0.1"])
            .stdout(Stdio::null())
            .spawn()
            .unwrap();
        let tie = Tie::new(&child).unwrap();
        std::thread::sleep(Duration::from_millis(300));
        assert!(child.try_wait().unwrap().is_none());
        let started = Instant::now();
        drop(tie);
        child.wait().unwrap();
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    fn request() -> RunRequest {
        RunRequest {
            run_id: "r1".into(),
            home: PathBuf::from("h"),
            workspace: PathBuf::from("w"),
            prompt: "secret prompt text".into(),
            reply_file: PathBuf::from("reply.md"),
            run_token: "token".into(),
            timeout: Duration::from_secs(1),
            budget_usd: 0.25,
            model: None,
        }
    }

    #[test]
    fn claude_gets_read_tools_no_mcp_and_no_prompt_on_argv() {
        let args = ClaudeRunner::args(&request());
        let tools = &args[args.iter().position(|a| a == "--tools").unwrap() + 1
            ..args.iter().position(|a| a == "--allowedTools").unwrap()];
        assert_eq!(tools, ["Read", "Grep", "Glob"]);
        for flag in [
            "--strict-mcp-config",
            "--no-session-persistence",
            "--disable-slash-commands",
            "-p",
        ] {
            assert!(args.iter().any(|a| a == flag), "{flag}");
        }
        assert_eq!(
            args[args.iter().position(|a| a == "--permission-mode").unwrap() + 1],
            "dontAsk"
        );
        assert_eq!(
            args[args.iter().position(|a| a == "--max-budget-usd").unwrap() + 1],
            "0.25"
        );
        assert!(
            !args.iter().any(|a| a.contains("secret prompt")),
            "the prompt goes on stdin"
        );
        let schema: Value = serde_json::from_str(
            &args[args.iter().position(|a| a == "--json-schema").unwrap() + 1],
        )
        .unwrap();
        assert_eq!(schema["required"], serde_json::json!(["reply"]));
    }

    #[test]
    fn structured_reply_wins_and_reply_md_still_counts_when_stdout_is_empty() {
        let file = || Some("from reply.md".to_owned());
        let stdout = || Some("from stdout".to_owned());
        assert_eq!(
            collected_reply("ok", file(), stdout()).as_deref(),
            Some("from stdout")
        );
        assert_eq!(
            collected_reply("ok", file(), None).as_deref(),
            Some("from reply.md")
        );
        assert_eq!(
            collected_reply("ok", None, stdout()).as_deref(),
            Some("from stdout")
        );
        assert_eq!(
            collected_reply("empty_output", file(), None).as_deref(),
            Some("from reply.md")
        );
        assert_eq!(collected_reply("empty_output", None, None), None);
        for failed in [
            "timeout",
            "error",
            "auth_required",
            "not_installed",
            "rate_limited",
        ] {
            assert_eq!(collected_reply(failed, file(), stdout()), None, "{failed}");
        }
    }

    #[test]
    fn classify_names_outcomes() {
        let ok = classify(
            Some(0),
            r#"{"type":"result","is_error":false,"result":"{\"reply\":\" all green \"}","structured_output":{"reply":" all green "},"total_cost_usd":0.01}"#,
            "",
        );
        assert_eq!(
            ok,
            RunResult {
                outcome: "ok".into(),
                stdout_reply: Some("all green".into()),
                cost_usd: Some(0.01)
            }
        );
        assert_eq!(
            classify(Some(0), r#"{"is_error":false,"result":""}"#, "").outcome,
            "empty_output"
        );
        // Fail closed: free text without structured_output is never sent as the reply (#61).
        assert_eq!(
            classify(
                Some(0),
                r#"{"is_error":false,"result":"I can't write files, so here is the reply: hi"}"#,
                ""
            ),
            RunResult {
                outcome: "empty_output".into(),
                stdout_reply: None,
                cost_usd: None
            }
        );
        assert_eq!(
            classify(
                Some(0),
                r#"{"is_error":false,"result":"x","structured_output":{"reply":"  "}}"#,
                ""
            )
            .outcome,
            "empty_output"
        );
        assert_eq!(
            classify(
                Some(1),
                r#"{"is_error":true,"result":"Please run /login"}"#,
                ""
            )
            .outcome,
            "auth_required"
        );
        assert_eq!(
            classify(Some(1), "", "API Error: rate limit reached").outcome,
            "rate_limited"
        );
        assert_eq!(classify(Some(2), "garbage", "boom").outcome, "error");
    }

    #[test]
    fn a_cli_without_json_schema_is_not_installed() {
        // An older Claude CLI rejects the flag before it runs anything (af-7e30j). That is a
        // missing capability, so it falls back like a missing command, not a failed run.
        assert_eq!(
            classify(Some(1), "", "error: unknown option '--json-schema'\n"),
            RunResult {
                outcome: "not_installed".into(),
                stdout_reply: None,
                cost_usd: None
            }
        );
        // Another unknown option is still a plain error.
        assert_eq!(
            classify(Some(1), "", "error: unknown option '--bogus'").outcome,
            "error"
        );
    }

    #[test]
    fn a_missing_command_is_not_installed() {
        let runner = ClaudeRunner {
            command: PathBuf::from("definitely-not-a-real-command-xyz"),
            env_file: None,
        };
        let mut request = request();
        request.workspace = std::env::temp_dir();
        assert_eq!(runner.run(&request).outcome, "not_installed");
    }

    fn key_in(command: &Command) -> Option<Option<String>> {
        command
            .get_envs()
            .find(|(name, _)| *name == "ANTHROPIC_API_KEY")
            .map(|(_, value)| value.map(|v| v.to_string_lossy().into_owned()))
    }

    #[test]
    fn the_env_file_key_wins_and_no_key_leaves_the_environment_alone() {
        let dir = tempfile::tempdir().unwrap();
        let with_key = dir.path().join("with.env");
        std::fs::write(&with_key, "OTHER=1\r\nANTHROPIC_API_KEY=\"file-key\"\r\n").unwrap();
        let without_key = dir.path().join("without.env");
        std::fs::write(&without_key, "OTHER=1\n").unwrap();

        let mut command = Command::new("claude");
        command.env("ANTHROPIC_API_KEY", "inherited");
        set_claude_key(&mut command, Some(&with_key));
        assert_eq!(
            key_in(&command),
            Some(Some("file-key".into())),
            "the file wins"
        );

        for env_file in [
            None,
            Some(without_key.as_path()),
            Some(&dir.path().join("gone.env")),
        ] {
            let mut command = Command::new("claude");
            set_claude_key(&mut command, env_file);
            assert_eq!(key_in(&command), None, "untouched for {env_file:?}");
        }
        let args = ClaudeRunner::args(&request());
        assert!(!args.iter().any(|a| a.contains("file-key")));
    }

    #[cfg(windows)]
    #[test]
    fn a_run_hands_the_file_key_to_claude_in_its_environment_only() {
        let dir = tempfile::tempdir().unwrap();
        let env_file = dir.path().join("keys.env");
        std::fs::write(&env_file, "ANTHROPIC_API_KEY=file-key\n").unwrap();
        let marker = dir.path().join("seen.txt");
        let stub = dir.path().join("claude-stub.cmd");
        std::fs::write(
            &stub,
            format!(
                "@echo off\r\necho args=%* > \"{0}\"\r\necho key=%ANTHROPIC_API_KEY% >> \"{0}\"\r\necho {{\"type\":\"result\"}}\r\n",
                marker.display()
            ),
        )
        .unwrap();
        let runner = ClaudeRunner {
            command: stub,
            env_file: Some(env_file),
        };
        let mut request = request();
        request.workspace = dir.path().to_path_buf();
        runner.run(&request);
        let seen = std::fs::read_to_string(&marker).unwrap();
        assert!(seen.contains("key=file-key"), "{seen}");
        let args_line = seen.lines().next().unwrap();
        assert!(!args_line.contains("file-key"), "{args_line}");
    }
}
