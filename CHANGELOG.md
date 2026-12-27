# Changelog

All notable changes to this project are recorded here.

## [Unreleased]

### Added

- The tray can wake an idle local session through Herdr, off by default (`dispatch.herdr.wake`). It is the last route, after the pipe and the relay, and types only fixed text and the message's ids. Nothing is typed unless Claude Code's input line is visibly empty, and a notice that Herdr holds back is cancelled, so an unsent draft isn't submitted. A peer's `wake` can also name a Herdr terminal that runs Claude Code ([details](docs/operations.md#wake-a-session-through-herdr-rust-tray)).
- The tray can open a Claude session in Herdr for a received message: an **Open in Herdr** button on unacknowledged mail, off by default (`dispatch.herdr.open`). Only fixed text and the message's ids are passed to the session; it reads the message itself ([how to turn it on](docs/operations.md#open-a-session-for-a-message-rust-tray)).
- [ADR 0008](docs/architecture/0008-herdr-local-sessions.md): Herdr will open and wake sessions on this PC, and agent-mail stays the channel between PCs. The operations guide covers [direct sends with Herdr](docs/operations.md#direct-sends-with-herdr).
- Peer status: on every host scan the mailer asks each pinned peer in `allowed_peers` for its status, and answers the same request from them. Only metadata travels (names, counts, times, project tags), never message text or paths. The last answer of each peer is kept in `mail.db`, and the dashboard's new **Peers** tab shows it ([states](docs/operations.md#peer-status-rust-tray)). `mail.db` moves to schema v5, which older builds refuse, so upgrade all three binaries together ([upgrade steps](docs/operations.md#rust-cutover-per-pc)).
- `policy.json` `dispatch.claude_env_file` (optional, absolute path). If the file has an `ANTHROPIC_API_KEY` line, the tray's headless `claude` runs (the dispatch runner and the relay) get that key in their environment only, so automated runs bill the API key while interactive sessions stay on the logged-in account. The file is read on every run. With no file or no key, runs keep using the inherited environment, as before.
- Turning dispatch on now asks first, on the dashboard and in the tray menu; turning it off is still one click. `POST /api/dispatch` refuses `{"enabled": true}` without `"confirm": true` (428). Each change is a line in `ledger.jsonl` with the source and the time, and the dashboard shows the last one ([details](docs/operations.md#the-dispatch-switch-rust-tray), #60).

### Changed

- The MCP server is now registered as `synth-agent-mail`, the name of its repository, in the plugin and in all examples. The programs `agent-mail` and `agent-maild` and the plugin itself keep their names. The plugin's send gate and ledger accept both server names, so an entry that is still called `agent-mail` stays covered. When you rename your own entry, also change permission rules and hook matchers that name its tools, from `mcp__agent-mail__…` to `mcp__synth-agent-mail__…`; with the plugin they start with `mcp__plugin_agent-mail_synth-agent-mail__`.

### Fixed

- Rust `acknowledge_message` and `agent-mail ack --sender` take a trusted peer name as well as the full fingerprint, like `send_message`. A sender that is neither a trusted name nor a known fingerprint, or a name that several trusted peers share, gives an error that names it. Mail from a peer that is no longer trusted can still be acknowledged by fingerprint.
- Rust `reply_to_message` and `agent-mail reply --sender` take a trusted peer name too, with the same errors for an unknown or shared name. A headless run still names the sender of its own message by fingerprint only.
- Headless runs the tray starts (the dispatch responder and the relay) no longer get other threads' peer mail. `claude -p` still runs the user's hooks, so the inject hook added up to five unseen messages per hook event (SessionStart, UserPromptSubmit, Stop) to each run's context, where an automatic reply could quote them. The tray now sets `AGENT_MAIL_NO_INJECT=1`. While it is non-empty, `hook inject` prints nothing and the plain `digest` prints an empty list; `hook gate`, `hook ledger` and `digest --unseen` are unchanged. Other launchers may set it too. It takes effect only once the hooks run an `agent-mail` build that includes this change.
- The new small icons from [synth-brand](https://github.com/synthet/synth-brand) now show. The Rust tray uses the image drawn for its icon size instead of a shrunk 256 px one, both dashboards link only `favicon.ico`, and their header has the current envelope.

## [0.4.0] — 2026-11-17

### Added

- Rust agent-mail stack, opt-in. Until the cutover (T-10) it runs on its own `--home` and never touches the TypeScript home ([ADR 0005](docs/architecture/0005-rust-mailer-tray-headless.md)):
  - `mail-core`: byte-compatible with the TypeScript wire format, with golden test vectors in both directions.
  - `agent-maild` mailer:
    - receives into `mail.db`;
    - discovers peers by LAN multicast, `hosts.json` and Tailscale;
    - delivers the outbox with backoff;
    - checks `policy.json` on every send.
  - `agent-mail` CLI, with `migrate` from the TypeScript store and an `mcp` stdio server that has the same tool names.
  - `agent-mail-tray`: a loopback dashboard with a dispatch kill switch, and per-user logon tasks that need no admin rights.
  - Envelope `agent-mail/1.2` adds an optional signed `project` tag, sent only to peers that accept it.
- `agent-mail dispatch`, off by default and per peer ([ADR 0004](docs/architecture/0004-dispatch-mailbox-decides-swarm-executes.md)). It answers typed queries, wakes the session that owns the mail, and otherwise runs a read-only swarm responder.
- `reply_to_message`, with loop guards on automatic replies.
- Session registry: heartbeats, the `watch` stream, conversation leases, and a list of live sessions that says how to reach each one.
- `agent-mail/1.1` routing fields (`to_session`, `hop`, `auto_reply`, `in_reply_to`), sent only to peers whose `/capabilities` accept them.
- A send gate, a body-free ledger, and `agent-mail policy init|check`.
- Hooks show unseen mail on SessionStart, UserPromptSubmit and Stop. `digest` gains `--unseen`, `--json` and `--mark-seen`.
- A Windows tray app that runs the dashboard (replacing Docker). The dashboard shows the running build version.
- A per-host journal and peer event sync.
- A verified receipt now saves the endpoint that returned it.

### Fixed

- The dashboard keeps expanded messages open across auto-refresh and merges journal mail into the peer view instead of replacing it.
- `harness install` writes the nested hook settings shape for Claude and Codex.
- LAN discovery works across several interfaces and after sleep.
- Same-PC agent mail works through MCP, and tool results say where a message went.

