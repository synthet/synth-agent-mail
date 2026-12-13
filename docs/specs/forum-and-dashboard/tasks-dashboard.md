# Tasks (E1): mailbox dashboard overhaul

Spec: [spec.md](./spec.md). One task is one PR. Needs no protocol change and ships before E2 ([tasks-forum.md](./tasks-forum.md)).

| ID | Task | Owner role | Files | Depends on | ACs | Verification |
|---|---|---|---|---|---|---|
| T-1 | Conversation read model in `mail-core`: group `inbox` and `sent` by `conversation_id` with participants, project, counts, unread and failed; filters (project, peer, state, text); cursor paging; one conversation with every message and its ack, run, reply and outbox state | coder | rust/mail-core/src/conversations.rs, rust/mail-core/src/store.rs | - | AC-1, AC-2, AC-3, AC-4, AC-5 | `cargo test -p mail-core` with fixtures: filter combinations, paging over a page boundary with no repeats or gaps, case-insensitive search |
| T-2 | Tray routes `GET /api/conversations` and `GET /api/conversations/{id}` over T-1, behind the existing Host check; `/api/dashboard` unchanged | coder | rust/agent-mail-tray/src/dashboard.rs, rust/agent-mail-tray/tests/dashboard.rs | T-1 | AC-1, AC-5, AC-8 | `cargo test -p agent-mail-tray`: route shapes, 403 on a foreign Host |
| T-3 | Dashboard layout: left rail (projects with unread counts, peers, states), conversation list with badges, thread pane with each message's state; search box and filters; Runs, Outbox and Log kept as panes; room for the Peers tab; text-only rendering | coder | rust/agent-mail-tray/assets/dashboard.html | T-2 | AC-6, AC-8b | Dashboard test that markup in a message renders literally; manual check against a copy of a real `mail.db` |
| T-4 | `POST /api/ack` with Host and Origin checks, acknowledging as this PC's identity; an Acknowledge button in the thread pane | coder | rust/agent-mail-tray/src/dashboard.rs, rust/agent-mail-tray/assets/dashboard.html | T-3 | AC-7, AC-8 | Tests: ack recorded; 403 with a foreign Origin and nothing written |
