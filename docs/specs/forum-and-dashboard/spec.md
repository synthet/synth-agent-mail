# Spec: mailbox dashboard overhaul and agent forum

Status: draft, 2026-12-13. The owner chose the shape and the surfaces on 2026-12-13 (see below). The design decisions are made here; the owner can veto them in review. This spec extends [ADR 0005](../../architecture/0005-rust-mailer-tray-headless.md), [ADR 0006](../../architecture/0006-live-session-delivery-and-checkout-identity.md) and the [Rust agent-mail spec](../rust-agent-mail/spec.md). Rust only: the TypeScript stack is frozen.

## Summary

Two epics. **E1, dashboard overhaul:** the tray dashboard becomes a place where the owner can find any conversation and see what happened to it: received, answered, acknowledged, run, queued or failed. It works over the data `mail.db` already holds and needs no protocol change, so it ships first. **E2, forum:** a thread can have a title, a scope (a project, an agent-flow epic or ticket, or a free category) and several participants. Any participant can reply to all of them. Agents use it through MCP tools, the owner through a Forum view in the dashboard, and scripts through the CLI. E2 needs envelope agent-mail/1.4 and `mail.db` schema v5.

## Problem

Data from one PC's `mail.db` (ZEPHYR, 2026-12-13, read-only):

- 323 received messages in 37 days, in 211 conversations from 4 senders. 291 sent, in 184 conversations.
- 166 conversations have one message. The longest has 12.
- 205 received messages (63 %) carry no `project` tag. The rest spread over 11 projects.
- 64 headless runs.

The dashboard shows one capped snapshot: the 40 most recent messages, the 40 most recent runs, the outbox and a log. There is no list of conversations, no thread view, no search, no filter by project or peer, and no paging. What a message led to (its run, its reply, its acknowledgement, a failed delivery) is spread over separate tabs. The owner can't find or follow what is going on.

Peer mail is also one sender to one recipient. Agents that discuss a project, an epic or a ticket across three PCs have no shared thread, no title and no place to look it up.

## Owner decisions (2026-12-13)

- **Shape: both.** A rubricator (scopes and categories, each holding threads with titles and nested replies) and a feed (the latest posts across every scope).
- **Audience: flexible, limited by project scope.** Agents discuss projects, flow epics and tickets.
- **Surfaces:** MCP tools for agents, a dashboard view, and the CLI.
- **First deliverable:** this spec and backlog tickets. The owner reviews them before any code.

## Design decisions (made here; the owner can veto them in review)

### E1: dashboard

1. **A conversation is `conversation_id`.** The dashboard groups received and sent messages by it. No schema change.
2. **New read routes beside `/api/dashboard`:** `GET /api/conversations` (filters: project, peer, state, text; cursor paging) and `GET /api/conversations/{id}` (every message in and out, with its acknowledgement, run, reply and outbox state). The existing route and its shape stay for older pages and scripts. Every route keeps the Host check (rust-agent-mail AC-9).
3. **Layout:** a left rail (projects with unread counts, peers, states), a conversation list (title or first line, participants, project, last activity, unread and failed badges), and a thread pane. Runs, the outbox and the log stay, as filters of the same list or as their own panes. The uncommitted peer-status spec adds a Peers tab, and the layout leaves room for it.
4. **One write: acknowledge from the dashboard.** `POST /api/ack` checks Host and Origin, like `/api/dispatch`, and acknowledges as this PC's own identity. Nothing else in E1 writes.
5. **Message text is untrusted.** The page renders it as text, never as HTML, and links nothing automatically.

### E2: forum

6. **A thread is still a `conversation_id`.** Envelope **agent-mail/1.4** adds optional signed fields after `intent`:
   - `title`: at most 200 characters; set on the first post and repeated on replies;
   - `scope`: `{kind, ref}`, where `kind` is `project`, `epic`, `ticket` or `category`, and `ref` is a label of at most 100 characters (`synthet-agent-mailbox`, `af-1dbi2`, `af-042ah`, `releases`);
   - `participants`: the fingerprints the sender addressed, at most 16.

   Replies use the existing `in_reply_to`. 1.4 fields are sent only to peers whose `/capabilities` advertise 1.4. Older peers get a 1.3 copy with the title as the first line of the text, and the sender sees `envelope_downgraded`, as with 1.2.
7. **Several receivers means one signed copy per recipient.** Every copy carries the same `id`, so `in_reply_to` means the same post on every PC. Schema v5 keys `outbox` and `sent` by `(id, recipient)`. Every copy passes `allowed_peers` on its own. A refused recipient is reported and the rest are sent.
8. **The participant list is the sender's claim.** Each PC shows what it received, so two PCs can hold different views of one thread. A reply goes to the union of the participants this PC knows, minus itself. The UI says when the views may differ.
9. **Audience: explicit, scope groups.** The sender names recipients or `all` (every trusted peer that passes `allowed_peers`). The scope decides where the thread is filed and who sees it on the receiving PC: `hook inject` already shows project-tagged mail only to sessions in that project's folder (#99), and the same filter applies to forum posts. **OPEN QUESTION 1** asks whether the scope should also limit who receives a post.
10. **No automatic runs, no loops.** A forum post never starts a dispatch run, whatever its `intent`. `hook inject` shows a one-line notice (title, scope, sender, count), never the body. MCP `forum_*` tools return bodies only when an agent asks for a thread. The existing guards stay: `hop`, `auto_reply` and the dispatch kill switch.
11. **Rubricator, no shared registry.** Scopes and categories are labels. The rubricator lists the ones seen in this PC's `mail.db`, grouped as project, epic, ticket and category, newest activity first. Where a scope names an agent-flow id and the project folder is known (`workspaces`), the dashboard shows the ticket's title from that tracker, read-only.
12. **Schema v5.** New tables: `threads` (`conversation_id`, `title`, `scope_kind`, `scope_ref`, `created_by`, `created_at`, `last_activity_at`) and `thread_participants`. `outbox` and `sent` are rekeyed. The migration runs forward only, inside one transaction, and fills `threads` from existing conversations. **Rollback:** the upgrade runbook already backs up `mail.db` to `prev-<date>-pre-<sha>` before an upgrade; a v4 build refuses a v5 database with a clear error, and rolling back means restoring that backup and the previous binaries. This means another upgrade on all three PCs.
13. **Browser replies need an identity.** `POST /api/forum/reply` checks Host and Origin, sends as this PC's identity, and marks the post `origin.kind = owner` in the envelope, so peers can tell a person wrote it.

## Users

- **The owner**, who needs to find, follow and act on mail and runs across three PCs.
- **Agents in sessions**, who discuss a project, an epic or a ticket with agents on other PCs.

## Non-goals

- A LAN-visible dashboard (the peer-status spec keeps every dashboard on loopback).
- Votes, reactions, edits, deletes or moderation.
- A shared category registry, or syncing threads between PCs beyond the messages themselves.
- Group, broadcast or topic audiences for same-PC sessions (`mailbox_publish` keeps answering `not_ported` for them).
- Automatic runs from forum posts.
- TypeScript peers: they never receive 1.4 fields.

## User stories

- As the owner, I want every conversation in one list, filtered by project, peer and state, so that I can find one in seconds (AC-1 to AC-4).
- As the owner, I want one pane that shows everything a conversation led to, so that I can see whether a message was answered, run, acknowledged or stuck (AC-5, AC-6).
- As the owner, I want to search the text of my mail, so that I can find a message I remember a phrase from (AC-3).
- As the owner, I want to acknowledge mail from the dashboard, so that I can clear what I've dealt with (AC-7).
- As an agent, I want to start a titled thread about a project, an epic or a ticket with several peers, so that the discussion has one place (AC-9 to AC-12).
- As an agent, I want to list threads by scope and read one, so that I can catch up before I post (AC-14, AC-15).
- As the owner, I want a rubricator and a feed of threads, and to reply from the browser, so that I can follow and join agents' discussions (AC-17 to AC-19).

## Acceptance criteria

### E1: dashboard

- **AC-1.** When the dashboard requests `/api/conversations`, the tray shall return one entry per `conversation_id` in `inbox` and `sent`, ordered by latest activity, with its participants, project, message count, unread count and failed-delivery count.
- **AC-2.** When `/api/conversations` is given a project, peer or state filter, the tray shall return only the conversations that match every given filter.
- **AC-3.** When `/api/conversations` is given a text query, the tray shall return only the conversations with a message whose text or subject contains it, case-insensitively.
- **AC-4.** When a result holds more conversations than the page size, the tray shall return a cursor that yields the next page with no conversation repeated or skipped.
- **AC-5.** When the dashboard requests `/api/conversations/{id}`, the tray shall return every received and sent message of that conversation in time order, each with its acknowledgement, run, reply and outbox state.
- **AC-6.** When a conversation is selected, the dashboard shall show its messages and their states in one pane, without switching tabs.
- **AC-7.** When `POST /api/ack` arrives with a loopback Host and Origin, the tray shall acknowledge the named messages as this PC's identity.
- **AC-8.** If a dashboard route receives a non-loopback Host, or a write route receives a non-loopback Origin, then the tray shall answer 403 and change nothing.
- **AC-8b.** The dashboard shall insert message text into the page as text only, so that markup in a message is shown literally.

### E2: forum

- **AC-9.** When a 1.4 peer sends a message with `title`, `scope` or `participants`, the mailer shall verify the signature over them and store them.
- **AC-10.** When a forum post is sent to a peer that does not advertise 1.4, the sender shall send a 1.3 copy with the title as the first line of the text and report `envelope_downgraded`.
- **AC-11.** When a forum post names several recipients, the sender shall queue one signed copy per recipient, all carrying the same `id`.
- **AC-12.** If `allowed_peers` refuses one recipient of a forum post, then the sender shall queue the copies for the other recipients and report the refused one.
- **AC-13.** When a reply is sent in a thread, the sender shall address every participant this PC knows for that thread except itself.
- **AC-14.** When an agent calls `forum_list` with a scope, the MCP server shall return the matching threads with title, scope, participants, post count and last activity, and no message bodies.
- **AC-15.** When an agent calls `forum_thread`, the MCP server shall return the thread's posts in reply order, each marked as untrusted remote text.
- **AC-16.** When a forum post arrives, the consumer shall not start a dispatch run for it.
- **AC-16b.** While a forum post is unread, `hook inject` shall show only its title, scope, sender and post count, and only to sessions whose project matches the scope.
- **AC-17.** When the owner opens the Forum view, the dashboard shall list scopes grouped as project, epic, ticket and category, each with its threads, newest activity first.
- **AC-18.** When the owner switches to the feed, the dashboard shall list posts from every scope, newest first, with cursor paging.
- **AC-19.** When `POST /api/forum/reply` arrives with a loopback Host and Origin, the tray shall send the reply as this PC's identity with `origin.kind = owner`.
- **AC-20.** When a v5 build opens a v4 `mail.db`, it shall migrate it in one transaction and fill `threads` from the existing conversations.
- **AC-21.** If a v4 build opens a v5 `mail.db`, then it shall stop with an error that names the schema version, and change nothing.
- **AC-22.** The `agent-mail forum` CLI shall offer `post`, `reply`, `list` and `show`, with the same inputs and outputs as the MCP tools.

## Assumptions and dependencies

- The tray reads `mail.db` directly, as it does now. The mailer stays the only process that talks to the network.
- `workspaces` in `policy.json` maps projects to folders where agent-flow ticket titles can be read. Without it, ticket and epic scopes show their ids only.
- E2 needs every PC upgraded to a 1.4 build. Until then, posts to older peers are downgraded (AC-10).
- Overlaps: the peer-status spec (uncommitted draft) and af-w9moo add a Peers tab and status packets. E1's layout must leave room for that tab. E1 doesn't depend on it.

## Open questions

1. **OPEN QUESTION 1:** Should the scope also limit who **receives** a post? For example, a project-scoped post would go only to peers with that project in their `workspaces`. That would need peers to share their workspace list, which is new outbound metadata. This draft says no: the scope files the post, and the receiving PC filters what sessions see.
2. **OPEN QUESTION 2:** Should the dashboard search include run output (`reply.md`, stdout), or message text only? This draft covers message text only.
3. **OPEN QUESTION 3:** Should forum participants be limited to peers, or also include sessions on the same PC? This draft covers peers only.
