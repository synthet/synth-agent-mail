# Mailbox operations

**The TypeScript stack is frozen and deprecated; Rust is primary.** The TypeScript peer, tray and MCP
server take no new pairings and no new features, and each PC retires them at its
[Rust cutover](#rust-cutover-per-pc), after T-7 and T-10. The sections before that one describe the
TypeScript stack for PCs that haven't cut over yet. The owner decision is recorded in
[ADR 0005](architecture/0005-rust-mailer-tray-headless.md#owner-decision-2026-11-18).

## One daemon per computer

```powershell
node dist/cli.js init --name Desktop
node dist/cli.js daemon
```

The daemon binds the peer receiver and a loopback control port. It writes `daemon.json` (mode 0600) with the control token. While that file answers `/health`, `agent-mail send` posts through the daemon and the daemon still uses `agent-mail/1` for delivery.

Register a session before publishing journal mail:

```powershell
node dist/cli.js register --session chat-1 --agent-name Builder --harness cursor
node dist/cli.js publish --session chat-1 --audience group --scope team --text "blocker: waiting on the schema"
node dist/cli.js digest --session chat-1
```

Pin a peer the same way as before (`trust --fingerprint`), then grant a scope and sync:

```powershell
node dist/cli.js sync <fingerprint> --endpoint http://192.0.2.20:47832
```

Only granted scopes are offered. An unpinned caller gets HTTP 403 and nothing is stored.

## Harness templates

From a project directory, not from the user profile:

```powershell
node dist/cli.js harness install --target D:\Projects\example --harness cursor
node dist/cli.js harness inspect --target D:\Projects\example
node dist/cli.js harness uninstall --target D:\Projects\example
```

`claude`, `codex`, `cursor`, and `agy` are accepted. Install refuses the user profile root and user-global MCP files (`~\.cursor\mcp.json`, `~\.claude.json`, `~\.codex\config.toml`, `~\.gemini`). Existing hook files that this installer did not create are left in place. Hook commands run `digest`, which prints a short untrusted summary and exits 0 when the journal is unavailable.

These templates were not executed inside Claude, Codex, Cursor, or Antigravity during this change. Cursor cloud agents were not checked.

## Dispatch

`agent-mail dispatch` answers typed queries, wakes the session that owns new peer mail, or runs a read-only responder ([ADR 0004](architecture/0004-dispatch-mailbox-decides-swarm-executes.md)). It does nothing until `policy.json` has `"dispatch": { "enabled": true, ... }` and lists the peer by fingerprint. The `mail-dispatch` skill documents the policy fields and the ledger lines.

Check the policy, then try one poll:

```powershell
node dist/cli.js policy check
node dist/cli.js dispatch --once
```

Run it as a scheduled task at logon, as yourself. Wakes and responder runs use your logged-in Claude, Codex or Cursor account, so the task must not run as another user or as SYSTEM:

```powershell
schtasks /Create /TN "agent-mail dispatch" /SC ONLOGON /TR "node <repo>\dist\cli.js dispatch"
```

Use a path without spaces, or wrap it in escaped quotes. The listener that owns the peer port is a separate process; dispatch only reads the stored inbox.

Prerequisites:

- A Claude wake needs the target session started with `claude --name <destination>`; `claude agents --json` must show exactly one session with that name.
- A Codex wake uses `codex queue --resume`, which needs Codex CLI 0.166 or later. On older builds the wake fails and a toast is shown instead.
- The responder needs `swarm_command` set to a built `synthet-agent-swarm` (its `run --request -` command). Enabling it sends that peer's message text to the responder harness's provider.
- Optional, Rust tray only: `dispatch.claude_env_file` names an absolute dotenv-style file. If it has an `ANTHROPIC_API_KEY` line, the tray's headless `claude` runs (the dispatch runner and the relay) get that key in their environment, so they bill the API key while interactive sessions stay on the logged-in account. The tray reads the file on every run, so a rotated key needs no restart, and reads only that one line. Without the file or the key, runs use whatever the tray inherited, normally the logged-in account. The key never goes on the command line, in logs or in the ledger.

To stop it, set `"enabled": false` in the `dispatch` section. That takes effect on the next poll, without restarting the task. To remove it, run `schtasks /Delete /TN "agent-mail dispatch"`. Only one instance runs, through `dispatch.lock`; a lock left by a dead process is replaced.

## The dispatch switch (Rust tray)

The dashboard's **Dispatch** button and the tray menu item change `dispatch.enabled` in `policy.json`. Turning it on can start
paid runs, so both ask first. Turning it off takes one click.

- A script that calls `POST /api/dispatch` must send `{"enabled": true, "confirm": true}` to turn it on. Without `confirm` the
  answer is 428 and nothing changes. This stops stray clicks and old scripts; it doesn't prove that a person agreed.
- Each change is a line in `ledger.jsonl` with the tool `dispatch:switch`, the decision `enabled` or `disabled`, the `source`
  (`dashboard` or `tray`) and the time. The dashboard shows the last one.
- A direct edit of `policy.json` isn't recorded. If the last recorded change doesn't match the current state, the dashboard
  says so.
- If `ledger.jsonl` can't be written, dispatch doesn't turn on. It still turns off, with a warning.

## Peer status (Rust tray)

The dashboard's **Peers** tab shows the mail state of each pinned peer: unread, sent, pending and failed counts, whether
its dispatch is on, and its recent messages and runs. It is metadata only, never message text or folder paths.

- **What it needs:** both PCs run a build with `mail.db` schema v5 or later, and each has pinned the other and lists it in
  `allowed_peers`. Upgrade the three programs together ([steps](#rust-cutover-per-pc)).
- **No new port or firewall rule.** The local mailer asks over the port that mail already uses, on every host scan (each
  minute by default), and stores the answer in `mail.db`. The tray only reads it and never contacts a peer. The dashboard
  still answers on loopback only.

| State | Meaning |
|---|---|
| ok | The last answer is recent. |
| stale | The peer was last asked more than 5 minutes ago, so its state is unknown. The mailer may be stopped, or its `--scan-interval` is longer than that or 0. |
| unreachable | No address answered. |
| not supported | The peer runs an older build, it hasn't pinned or allowed this PC, or the clocks of the two PCs differ by more than 5 minutes. Its answer doesn't say which. |
| error | Something answered, but this build can't use the answer. The card shows the reason if there is one. |
| not asked | `policy.json` is missing or invalid, or `allowed_peers` doesn't list the peer. |
| not checked yet | The peer is allowed, but no answer is stored yet. It stays this way while the mailer is stopped or its `--scan-interval` is 0. |

A card keeps the last good answer when the state is no longer ok. It is marked as old data, with the time it was fetched.

## Open a session for a message (Rust tray)

The tray's dashboard can open a Claude session in [Herdr](architecture/0008-herdr-local-sessions.md) for a received
message. It is off until you add this to the `dispatch` section of `policy.json`. Upgrade all three programs first,
because older builds refuse the file:

```json
"herdr": { "open": true }
```

Unacknowledged messages then have an **Open in Herdr** button. A click opens a tab in the space `agent-mail` on this PC
and starts `claude` in the message's project folder. The session is asked to read the message, propose a plan, and ask you
before it acts. A second click for the same conversation brings that tab forward.

- The Herdr window must be open.
- The session starts in your default permission mode. In auto mode it can act without a prompt, so the request to ask you
  first is then an instruction to the session, not a lock.
- The folder comes from the message's checkout (`checkout_roots`), else from the `workspaces` entry for its project.
  `default_workspace` isn't used. Without a match, nothing opens.
- It works while dispatch is off. The sender must still be in `allowed_peers`.
- If another session is already live in that folder, later mail for the checkout can't tell the two apart and wakes neither.
  Close the one you don't need.
- If Herdr isn't in its usual install folder, set `app_command` to the absolute path of `herdr-app`.
- Each open is a line in `ledger.jsonl` with the tool `herdr`.

## Wake a session through Herdr (Rust tray)

When dispatch is on, the tray can type a short fixed notice into an idle session in Herdr. It is the last route, after the
pipe (`live.enabled`) and the relay (`live.relay`), and it is off until you add it to the `dispatch` section:

```json
"herdr": { "wake": true }
```

- It runs only if the other two are off or certainly delivered nothing. A relay that timed out may have delivered.
- The terminal must be on this PC, hold exactly that one Claude session, and report `idle`. Otherwise nothing is typed, and
  the next prompt in the session shows the mail as usual.
- The notice names the message by its ids and says to read it with `fetch_inbox`. It arrives as if you had typed it, so it
  starts a turn in that session.
- If the session's input line isn't empty, nothing is typed. If you start typing just after that check, Herdr holds the
  notice back, and the tray cancels it after 20 seconds, so your text isn't submitted.
- Don't set Herdr's `draft_wait` below 30 seconds (the default is 60). Herdr would then submit your text before the tray
  cancels the notice. If the PC goes to sleep in those seconds, the same could happen when it wakes up.
- Finding the terminal can take up to 20 seconds, the check 10 and sending 20. The tray handles other mail after that.
- To always wake one terminal for a peer, start Claude Code in Herdr under a name, such as `hc run --bg --name claude-main claude`.
  Then set the peer's `"wake": { "harness": "herdr", "destination": "claude-main" }`. Addresses such as `t7` are refused.
- Codex and other agents can't be woken this way, because the tray can't check their input line for an unsent draft.
- `ledger.jsonl` says `herdr: typed`, or why not. Herdr can't prove that the session read it.
- If Herdr's background service is stopped, looking for the terminal starts it.
- If `hc` isn't in its usual install folder, set `hc_command` to the absolute path of `hc.exe` itself, not of a script that
  starts it. With a script, a notice held back by your typing could outlive the tray and be sent with your text.

## Direct sends with Herdr

If your PCs are linked in [Herdr](architecture/0008-herdr-local-sessions.md), you can type into a session on another PC:

```powershell
hc ls                                          # terminals here and on linked machines, such as desk/t3
hc send --if idle desk/t3 "From the desk PC, for Sam: is the build green?"
```

The text arrives as if the user of that session had typed it. It skips `policy.json`, isn't stored in an inbox, and gets no
acknowledgement. So:

- An agent does this only when its user asks for it, and says in the text who is writing.
- Never use `--force`, and never answer another session's question or permission prompt.
- Send no secrets and no text copied from a peer's message.
- Use agent-mail for handoffs, decisions and anything that must be kept or confirmed.

## Rust cutover (per PC)

This is the T-10 step of [ADR 0005](architecture/0005-rust-mailer-tray-headless.md). It retires the TypeScript stack on one PC after the Rust tools have taken over its hooks and MCP. Each PC does its own cutover. Nobody changes another PC, and `dispatch.enabled` stays as the owner set it.

What is deployed now differs from the ADR's first plan. The Rust stack runs beside the TS one with its own home (`%USERPROFILE%\.agent-mail-rs`) and its own identity. The mailer is on TCP 47842 and the tray on 8796. Peers have pinned the Rust fingerprints at `:47842`. So the cutover moves no ports and changes no keys: it only stops and disables the TS entries. The ADR's "only one process can own 47832" applied to the plan where Rust took over 47832.

| | TypeScript (retired here) | Rust (stays) |
|---|---|---|
| Mailer | `node dist\cli.js listen` on 47832, started by a scheduled task whose name differs per PC (`\AgentMailListener` on ZEPHYR, `\agent-mail-listen` on STRIX), so find it by its action (step 1) | `agent-maild.exe` on 47842, task `\AgentMail\agent-maild-<id>` |
| Dispatch | `node dist\cli.js dispatch`, if a task runs it | the tray's consumer |
| Tray | `dist\AgentMailTray.exe` (`tray-host.js`, 8788), `Agent Mailbox.lnk` in Startup | `agent-mail-tray.exe` on 8796, task `\AgentMail\agent-mail-tray-<id>` |
| Hooks | `node …\dist\cli.js hook inject\|gate\|ledger`, `digest` | `agent-mail.exe --home <h> hook inject\|gate\|ledger`, `digest` |
| MCP `synth-agent-mail` (older entries: `agent-mail`) | `node …\dist\cli.js mcp` | `agent-mail.exe --home <h> mcp` |

Before you start: T-7 and T-10 must be merged. Build the three Rust binaries from that commit; a PC without a toolchain gets them from one that has one, with `SHA256SUMS` checked.

The new `mail.db` schema (v5) is one-way. An older `agent-mail`, `agent-maild` or `agent-mail-tray` refuses a v5 file ("schema version 5 is newer than this build"). That includes the MCP server that every open session runs. So upgrade all three binaries together:

1. Close every Claude Code and Codex session on the PC. Each one holds an `agent-mail.exe mcp` process.
2. From a normal PowerShell window in this repository, run `scripts\upgrade-rust.ps1 -WhatIf` and read the plan, then run it without `-WhatIf`. It takes the binaries from `rust\target\release`; pass `-Source <folder>` for binaries built elsewhere. The script:
   - stops with an error, before it changes anything, while a session still runs `agent-mail.exe`;
   - copies the new programs next to the old ones, then disables and stops the `\AgentMail\` tasks and ends a mailer or tray from the install folder that outlives its task;
   - copies the three old programs, `policy.json` and every `mail.db*` file that exists to `%LOCALAPPDATA%\agent-mail-backup-<time>`;
   - swaps the three programs, and puts the old ones back after an error or Ctrl+C;
   - enables the tasks again, starts the ones whose program was running, and names the others. If an old program can't be put back, the tasks stay disabled and a warning says so;
   - waits until the new mailer answers, if it was running before.
3. If the mailer task was registered before af-4ha87, it has only the logon trigger. Register it again for the keep-alive trigger: `& $cli --home $h service install --port 47842`.

`mail.db` moves to v5 the first time a new binary opens it.

**Go back to the old version.** Mail that arrived after the upgrade is lost.

1. Close every Claude Code and Codex session.
2. Disable, then stop, both `\AgentMail\` tasks (`Disable-ScheduledTask`, then `Stop-ScheduledTask`, each with `-TaskPath \AgentMail\ -TaskName <name>`). End `agent-maild.exe` and `agent-mail-tray.exe` if they still run.
3. Move `mail.db`, `mail.db-wal` and `mail.db-shm` out of the mail home. A `-wal` file left beside the restored `mail.db` can bring v5 back.
4. Copy the backed-up `mail.db*` files to the mail home, and the three backed-up programs to the install folder.
5. Enable and start both tasks.

**If an upgrade was cut off,** for example by a power failure, a closed window or Ctrl+C near the end, the install folder can still have `.exe.old` files and the tasks can be disabled. The script refuses to run until this is cleared. Keep the first backup folder: a later one can hold a mix of old and new programs.

- If the script had printed "Upgraded", the new programs are in place. Delete the `.exe.old` files, then enable and start both tasks.
- Otherwise close every session and end a mailer or tray that still runs. For each `.exe.old` file, delete the `.exe` with the same name if there is one, then remove `.old` from the name. Enable and start both tasks, then run the script again.

```powershell
$bin = Join-Path $env:LOCALAPPDATA 'Programs\agent-mail-rs'; $cli = Join-Path $bin 'agent-mail.exe'
$h = Join-Path $env:USERPROFILE '.agent-mail-rs'; $ts = Join-Path $env:USERPROFILE '.agent-mail'
```

1. **Inventory (read-only).**
   - Record who owns 8788, 8796, 47832 and 47842, and which scheduled tasks and Startup entries start them.
   - Find the TS tasks by their action, not their name. Record the names for steps 7 and 8:
     ```powershell
     Get-ScheduledTask | Where-Object { ($_.Actions | ForEach-Object { "$($_.Execute) $($_.Arguments)" }) -match 'dist\\cli\.js.*(listen|dispatch)' } | Select-Object TaskPath, TaskName, State
     ```
   - Record every hook or MCP entry that runs `dist\cli.js`. Check `~\.claude\settings*.json`, project `.claude\settings*.json`, `~\.codex\hooks.json`, `~\.codex\config.toml`, `~\.cursor\mcp.json`, the Gemini and Antigravity MCP settings under `~\.gemini\`, and `claude mcp list`.
   - Check who still sends to the TS listener: look at the sender and date of the newest files in `$ts\inbox`. Every peer that still delivers to `:47832` must reach this PC's Rust mailer before step 7. Otherwise its mail queues on the peer.
2. **Import once.** `& $cli --home $h migrate --from $ts` copies contacts, inbox, acks, outbox, sent, and now also `journal.db` sessions and leases. It never changes `$ts`, and running it again imports nothing new. Then check `& $cli --home $h peers`. Contacts imported from TS carry the peers' TS fingerprints and `:47832` endpoints. Once every peer has cut over, the owner untrusts them.

   `migrate` doesn't touch `policy.json`. The Rust home needs its own, with `allowed_peers` naming the Rust peers. A copy of the TS file lists the TS fingerprints, so it doesn't work. If `& $cli --home $h policy check` fails, the owner writes it: start from `& $cli --home $h policy init` and add the peers.
3. **Seen state.** The inject hook shows each session the unacked mail it hasn't been shown, five messages per prompt, and imported mail counts as unacked. Both stacks keep seen state in `sessions\<sha256(session)>.seen.json` with the same `peer:<sender>:<id>` keys. So copy the TS files across, keeping any file the Rust home already has, and sessions don't see the backlog again:
   ```powershell
   New-Item -ItemType Directory -Force "$h\sessions" | Out-Null
   Get-ChildItem "$ts\sessions\*.seen.json" | Where-Object { -not (Test-Path "$h\sessions\$($_.Name)") } | Copy-Item -Destination "$h\sessions\"
   ```
   A session that never ran under TS still sees the unacked backlog once. Ack only what has really been handled.
4. **Hooks.** Replace each TS hook command that step 1 found with the Rust one. If the PC had no agent-mail hooks, adding them changes what every session sees, so that's the owner's choice; skip this step unless they ask. Keep the same events, and add to any hooks that already exist:
   - `"<bin>\agent-mail.exe" --home "<h>" hook inject --event SessionStart|UserPromptSubmit|Stop --harness claude|codex`
   - `… hook gate` (PreToolUse) and `… hook ledger` (PostToolUse)
   - `… digest --session <harness>`

   For a project, `& $cli --home $h harness install --target <project> --harness claude` writes `.claude\agent-mailbox.hooks.json`, which you then merge into `.claude\settings.json`; `codex` writes `.codex\hooks.json` directly. The template holds only the `inject` and `digest` commands, so add `hook gate` and `hook ledger` by hand. TS entries already merged into a `settings.json` stay there until you replace them.
5. **MCP.** Register the Rust binary as `synth-agent-mail` and remove the older `agent-mail` and `agent-mail-rs` entries, or a session has the tools twice. For Claude Code: `claude mcp remove -s user agent-mail`, the same for `agent-mail-rs` if it is there, then `claude mcp add -s user synth-agent-mail -- $cli --home $h mcp --harness claude-code --agent-name claude`. For Codex, rename `[mcp_servers.agent-mail]` to `[mcp_servers.synth-agent-mail]` in `~\.codex\config.toml`. Do the same for every other entry step 1 found (Cursor, Gemini, Antigravity).

   **Change the rules in the same step.** Every permission rule and hook matcher that names the server's tools goes from `mcp__agent-mail__…` to `mcp__synth-agent-mail__…`, also the matchers of `hook gate` and `hook ledger` from step 4. One with the older name stops matching without a message: the gate and the ledger no longer run, and a deny rule no longer denies. The plugin's own hooks accept both names. Then restart the sessions so they pick it up.
6. **Check before stopping TS.** In a fresh session, `whoami` must show the Rust fingerprint, and a test message from a peer must arrive in the Rust inbox. If hooks are wired, the message must also show up through the Rust `hook inject`, and a send must add a line to `ledger.jsonl` when `hook ledger` is one of them. No peer may still depend on `:47832` (step 1). Don't stop TS until all of this passes.
7. **Stop and disable TS.**
   - Quit the TS tray: `dist\AgentMailTray.exe --quit`.
   - Move `Agent Mailbox.lnk` out of the Startup folder into a backup folder; don't delete it.
   - For each TS task from step 1 (the listener, and dispatch if there is one), run `Disable-ScheduledTask -TaskPath <path> -TaskName <name>`, then `Stop-ScheduledTask`. Stopping a task can leave its `node` running, so check the process that owns 47832. If its command line is `dist\cli.js listen`, stop that PID. Do the same for a `dist\cli.js dispatch` process.
   - Leave `$ts` in place.
8. **Receipts.** Nothing answers on 47832 or 8788. `http://127.0.0.1:47842/capabilities` and `http://127.0.0.1:8796/dashboard` answer. `claude mcp get synth-agent-mail` shows `agent-mail.exe`, and `claude mcp get agent-mail` finds no server. After a logon, only the Rust tasks start.

**Rollback:** re-enable and start the TS tasks recorded in step 1, put `Agent Mailbox.lnk` back, and point the hooks and the MCP entry `synth-agent-mail` at `dist\cli.js` again. `migrate` changed nothing in `$ts`, so the TS stack resumes where it stopped. Mail received only by Rust meanwhile stays in `mail.db`.

## Backup

Copy, while the daemon is stopped:

- `identity.json` (private keys; keep it private)
- `journal.db`, `journal.db-wal`, `journal.db-shm`
- `blobs/`
- the JSON directories `contacts`, `inbox`, `acked`, `outbox`, `sent`
- `policy.json`, `ledger.jsonl` and `sessions/`. That folder holds the seen files, including the dispatcher's; without it, the next dispatch poll starts from now.

`node dist/cli.js` repair is not a separate command. Opening a `Journal` and calling `repair()` checks blob hashes.

## Rollback

1. Stop the daemon.
2. Delete `daemon.json` so `send` stops proxying.
3. Leave or delete `journal.db*` and `blobs/`. The JSON store is still the `agent-mail/1` mailbox.
4. Do not delete `identity.json` unless you intend to create a new host id.
5. Legacy `mailbox.db` is untouched and is not migrated.

Deleting a journal does not delete messages that a peer already stored. A later sync can deliver them again if the events are still on the peer; idempotent event ids keep them from applying twice on a journal that still has them.
