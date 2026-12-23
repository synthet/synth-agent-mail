# Spec — Rust agent-mail: always-on mailer, tray consumer, headless agents

Status: approved by the owner (2026-11-16). Architecture: ADR 0005 (to be written, T-0).

## Problem

Every PC runs the TypeScript peer today:
- The C# tray starts `node dist/tray-host.js`, which serves the dashboard and the receiver.
- Each MCP process does its own discovery and posts straight to remote peers.

Gaps:
- Received mail is handled automatically only if `agent-mail dispatch` was started separately, and its responder is read-only.
- The envelope carries no project tag, so a receiver can't pick a workspace.
- There is no static host list for when multicast discovery fails.

## Goal

Message flow:

```
MCP/CLI → mail.db outbox → agent-maild (send) → LAN → agent-maild (receive) → mail.db inbox
        → tray consumer → headless agent in an allowed folder → reply → outbox → agent-maild → LAN → sender
```

The pieces:
- **`agent-maild`.** An always-on, lightweight mailer, started at user logon. It is the only process that touches the network: it receives, discovers peers and drains the outbox.
- **`AgentMailTray.exe`.** It owns the dashboard and consumes the inbox. It runs a headless agent (Claude first, then swarm harnesses, then an API key) in the folder that the message's `project` tag selects, or in the owner-configured default folder.
- **`agent-mail.exe`.** The CLI. Its `mcp` subcommand is what `mcp.json` launches over stdio.
- All three are written in Rust and stay wire-compatible with the TypeScript peers (`agent-mail/1`, `agent-mail/1.1`).

## Non-goals (this epic)

- Journal events and sync (`agent-mail/2`), task authority, A2A, blobs. These stay deferred.
- Resuming a live interactive session from a headless run.
- Edit tier for harnesses other than Claude.
- Model-based routing, and sending message text to Jev or TypeSafe.

## Acceptance criteria

- **AC-1.** WHEN `mail-core` signs, seals or receipts a message THEN the TypeScript `verifyMessage`, `unseal` and `verifyReceipt` accept it. WHEN the TypeScript side does the same THEN `mail-core` accepts it. Fingerprints and receipt digests are byte-identical on golden vectors.
- **AC-2.** WHEN a TypeScript peer posts to `agent-maild` `/message` THEN the message is stored in the `mail.db` inbox and the sender verifies the returned receipt. `/identity` and `/capabilities` answer in the TypeScript format.
- **AC-3.** WHEN `agent-maild` runs THEN it answers and sends multicast discovery packets in the `src/peer/discovery.ts` format, and it probes every `hosts.json` entry with `GET /identity`. A discovered or listed host stays untrusted until it is pinned.
- **AC-4.** WHEN the CLI or MCP sends THEN the message is written to the outbox and `agent-maild` delivers it, retrying with backoff. WHEN the mailer is not running THEN `send` reports `queued` (exit code 2), and the message is delivered after the mailer starts.
- **AC-5.** WHEN `check_outbound` rejects a text (secret patterns, `max_bytes`, `allowed_peers`, action-request patterns) THEN no outbox row is written. This holds for every send path, replies included.
- **AC-6.** WHEN the recipient advertises `agent-mail/1.2` THEN the signed `project` field is sent. Otherwise it is dropped and the result reports `envelope_downgraded`. The Rust `/capabilities` lists both 1.1 and 1.2.
- **AC-7.** `agent-mail mcp` serves stdio MCP tools with the same names and parameters as `src/peer/mcp.ts`, plus an optional `project` on `send_message`. It never binds a network port. Tools arrive in three groups:
  - **T-4:** the peer tools (`whoami`, `discover_peers`, `list_agents`, `send_message`, `reply_to_message`, `fetch_inbox`, `acknowledge_message`, `get_thread`, `queue_status`, `retry_outbox`).
  - **T-7:** the session and same-PC message tools (`mailbox_register_session`, `mailbox_list_sessions`, `mailbox_session_heartbeat`, `mailbox_session_end`, `mailbox_lease_conversation`, `mailbox_release_conversation`, `mailbox_publish`, `mailbox_list`, `mailbox_ack`, `mailbox_search`, `mailbox_poll`), backed by `mail.db` tables for same-PC use only, with no sync.
  - **Not ported:** `mailbox_subscribe`, `mailbox_offer_task`, `mailbox_claim_task` and `mailbox_sync_status` return a `not_ported` error.
- **AC-8.** `agent-mail migrate` imports the JSON `contacts`, `inbox`, `acked`, `outbox` and `sent` areas into `mail.db` without deleting or changing the originals. Running it twice imports nothing new. Importing the journal's sessions and leases lands with T-7, which adds those tables.
- **AC-9.** The tray serves the dashboard on loopback only and checks the Host header. It shows the mailer status, hosts, the inbox, sent mail and the outbox. Its only write is the kill switch, which changes `dispatch.enabled`, records the change in `ledger.jsonl`, and changes nothing else. Turning dispatch on needs a confirmation; turning it off doesn't.
- **AC-9b.** The tray dashboard also shows the `runs` table (run id, message, workspace, tier, runner, state, outcome, cost), read-only and behind the same Host check. It lands with T-6, which adds the table.
- **AC-9c.** The tray dashboard also has a **Peers** tab, read-only and behind the same Host check. It shows what the mailer last stored in `peer_status` for each pinned peer, and marks answers that are old or no longer refreshed. The tray never contacts a peer. It needs both PCs on a build with `mail.db` schema v5 or later, each with the other pinned and in `allowed_peers`, and it adds no port or firewall rule. See the [peer-status spec](../peer-status/spec.md) and the [operations guide](../../operations.md#peer-status-rust-tray).
- **AC-10.** `agent-mail service install` and `agent-mail tray install` create logon tasks for the current user, not SYSTEM. `uninstall` removes them.
- **AC-11.** The consumer applies the gates from `src/fabric/dispatch.ts`, in order: peer listed, rate limit, hop < 6, no automatic reply to `auto_reply`, one automatic reply per message, then typed answer, then wake the live owner, then headless run. Every decision writes one ledger line that stores message bodies only as hashes.
- **AC-12.** WHEN `project` exactly matches a `policy.workspaces` key THEN that folder is the working directory. ELSE IF `default_workspace` is set THEN that folder is used. ELSE the message is skipped with `no_workspace`. Tag text is never used as a path.
- **AC-13.** The effective tier is min(folder tier, peer `max_tier`):
  - `read` gets Read, Grep and Glob.
  - `reply` adds the run-bound agent-mail tools.
  - `edit` adds Edit and Write, and only for Claude. Claude's Bash tool is not confined to the working directory, so no tier in this epic includes Bash.
  - Every tier gets generated deny rules for reading or editing the agent-mail home (`identity.json`, `policy.json`, `mail.db`).

  Remote text never sets the folder, tier, runner, model or recipient.
- **AC-14.** A run's reply is taken from the first of these that exists: (a) a run-bound reply call, (b) the run's `structured_output.reply` (`--json-schema`; free text without it is never sent, #61), (c) a non-empty `reply.md`, which still counts when the structured reply is empty. It is sent with `auto_reply=true`, `hop+1`, and `in_reply_to` derived from the stored message.
- **AC-15.** WHEN `agent-mail reply` or MCP `reply_to_message` runs in run mode THEN it checks `AGENT_MAIL_RUN_TOKEN` against the run row and derives the recipient and thread from the stored message. A wrong token or a second reply is refused.
- **AC-16.** Runners are tried in `dispatch.runners` order, falling back on `not_installed`, `auth_required` and `rate_limited`. The Claude runner needs a CLI that accepts `--json-schema` (AC-14); treat 2.1.22 as the minimum, the first Claude Code changelog entry for structured output in `-p` mode. A CLI that rejects the flag as an unknown option counts as `not_installed`. A timeout kills the whole process tree. Swarm results count only when `outcome == "ok"`.
- **AC-17.** At reply tier, the headless agent can list same-PC sessions and publish to them through `mail.db`. Wakes carry only a metadata notice. A live interactive session is never resumed.
- **AC-18.** ADR 0005 records what it supersedes in ADR 0004 (decisions 1 and 5, "swarm is the only spawner") and what it keeps.
- **AC-20.** `agent-mail` ports `hook inject|gate|ledger`, `digest`, `watch`, `register`, `session`, `lease` and `harness install` against `mail.db`, so hooks already installed in sessions keep showing mail once the Rust mailer receives it.
  - Until this lands, the Rust binaries run on a separate `--home` and never take over a PC's live home.
  - The per-PC cutover is T-10 together with `migrate`.
- **AC-19.** The README, `docs/operations.md`, the `agent-mailbox` and `mail-dispatch` skills and the `config/*mcp.example.json` files describe the Rust binaries.
