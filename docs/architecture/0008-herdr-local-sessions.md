# ADR 0008 — Herdr opens and wakes local sessions; agent-mail stays the channel between PCs

Date: 2026-12-18
Status: Accepted. The owner approved the plan on 2026-12-18 (epic af-1yghv).
Amends: ADR 0006 decision 5 (one more route to a session, after the relay).

Number 0007 is reserved for forum threads (af-vnzgk).

## Context

Herdr keeps coding agents in terminals that stay alive. It has two programs: `hc` runs and controls the
terminals, and `herdr-app` is the window with spaces and tabs. Both can be driven from the command line.
`hc` can also reach terminals on other machines over SSH.

Could Herdr carry the messages itself? It solves a different problem:

| | agent-mail | Herdr |
|---|---|---|
| Between PCs | signed and sealed, `allowed_peers`, stored, retried | types into a terminal over SSH |
| Proof of arrival | verified receipt, then an acknowledgement | whether the program started working, sometimes unknown |
| Sessions | finds live Claude sessions, can't open one | knows each terminal and its status, opens visible tabs |
| How text arrives | marked as untrusted data from a peer | typed, as if the user wrote it |

What agent-mail lacks is a way to open a session. When no live session owns a message, the message gets a
read-only automatic reply or waits in the inbox.

## Decision

1. **Herdr is an addition, not a replacement.** Pairing, encryption, policy, the inbox and receipts stay as
   they are. Nothing changes in the envelope or in `mail.db`, and peers need no upgrade.
2. **agent-mail never passes peer text to Herdr.** Text typed into a terminal carries the user's authority, so
   only fixed words and checked ids go in: no message body, peer name, project, host or session value.
3. **Opening a session takes a click.** The tray's dashboard offers **Open in Herdr** on received mail that
   isn't acknowledged. On a click the tray:
   1. checks `dispatch.herdr.open` and that the sender is still in `allowed_peers`;
   2. reads the message from `mail.db` and takes nothing else from the request;
   3. finds the folder from the message's checkout (ADR 0006 decision 3), else from the owner's `workspaces`.
      Without a folder it opens nothing and says why;
   4. brings the conversation's tab forward if it has one, else opens `claude` in a new tab on this PC.

   The first prompt tells the session to read the message with the agent-mail tools, treat it as data,
   propose a plan and ask the user before acting. Claude's permission and folder-trust prompts stay.
   Nothing opens by itself. A click is the owner's own action, so it works while `dispatch.enabled` is off.
4. **Herdr is the last active way to wake a session.** For a Claude session the order is the pipe, the relay,
   then Herdr. Herdr is tried only when the first two are off or certainly didn't deliver. A relay that timed
   out may have delivered, and so may a pipe write that started and failed, so neither is followed by
   Herdr. Hook inject stays the fallback.
5. **A wake needs certainty about the terminal.** The terminal must be on this PC, its program must be a
   parent process of the session, and there must be exactly one. `hc send --if idle` types only while the
   program reports `idle`. `--force` is never used, so a wake can't answer an open question. A terminal
   woken by name (decision 6) has no known session: it must be on this PC, carry exactly that name, report
   Claude Code, be idle and hold exactly one live Claude session.

   `hc send` holds back while a person types, but 60 seconds after their last key it pastes into an unsent
   draft and submits both. So a notice is typed only if Claude Code's input line is visibly empty, and a
   screen that isn't recognised counts as a draft. Text typed after that check is covered by stopping
   `hc send` after 20 seconds, which cancels it. On Windows, `hc`
   also ends if the tray does. This relies on Herdr's `draft_wait` being at least 30
   seconds (60 by default). Other agents' input lines can't be checked, so nothing is typed there.
6. **Other agents by name.** A peer's `wake` may use harness `herdr`, with a terminal name that the owner
   chose as the destination. Addresses such as `t7` and `machine/name` are refused. For now the terminal
   must run Claude Code (decision 5), so a Codex session can't be woken this way.
7. **The ledger says `typed`, never `delivered`.** Herdr can't prove that the session read anything.
8. **Direct sends between PCs stay manual.** `hc send` to another machine is documented in
   [operations](../operations.md#direct-sends-with-herdr) for when the user asks for it. The tray and the
   mailer never do it.

## Settings

In the `dispatch` section of `policy.json`:

```json
"herdr": { "open": false, "wake": false }
```

Both default to off, and only the owner turns them on. The optional `app_command` and `hc_command` are absolute
paths of `herdr-app` and `hc`, for when the programs aren't in Herdr's own install folders. Builds without this feature refuse a policy
with unknown fields, so upgrade all three programs first.

## What was tested

On Windows 11 with `hc` 0.1.23, in temporary tabs:

- `space.new` and `tab.new` start a program from `argv`. Herdr wraps it in PowerShell and quotes each argument.
  Double quotes, a backslash, `%PATH%`, `$HOME`, backticks and a line break all arrived unchanged.
- `claude` started this way. In a new folder it reported `blocked`, waiting for folder trust.
- `codex --no-daemon` reported `idle`.
- With no space given, `tab.new` is documented to use the selected space, which can belong to another machine.
  The tray must therefore name a space on this PC.

On 2026-12-19, in a temporary terminal running a program that only echoes its input:

- A send into an unsent draft submitted the draft and the notice together after 60 seconds.
- A send into an unsent draft, with `hc` stopped after 20 seconds, never arrived.
- With nothing typed beforehand, a send arrived within a second.

These sends ran without `--if idle`. Not tested: typing while a send is already held, other versions, other systems, and typing a notice into a working session.

## Consequences

- Herdr is optional. Without it, the button reports an error and the wake step leaves a ledger line.
- Herdr's commands can change between versions. The tray treats any unexpected answer as a failure.
- A session opened by a click uses the owner's Claude account, like one the owner starts by hand.
- Once that session is live, later mail about the same checkout reaches it through ADR 0006.
- Anyone who can run `hc` as this user can already control every terminal it knows, including those on linked
  machines. agent-mail neither widens nor narrows that.
