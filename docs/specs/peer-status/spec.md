# Spec: peer status on each dashboard

Status: owner chose the design on 2026-11-18. It extends [ADR 0005](../../architecture/0005-rust-mailer-tray-headless.md) and the [Rust agent-mail spec](../rust-agent-mail/spec.md).

## Problem

Each tray dashboard binds to `127.0.0.1` and checks the Host header (rust-agent-mail AC-9), so another PC can't open `http://<other-pc>:8796/dashboard`. The owner wants to see other PCs' mail state without exposing a dashboard on the LAN.

## Owner decisions (2026-11-18)

- **No LAN dashboard.** Each PC's own loopback dashboard gets a **Peers** tab. It shows the state of each paired peer, fetched through that peer's mailer with a signed request checked against the pinned key.
- **Metadata only.** A peer's status never carries message text.

## Design decisions (made here; the owner can veto them in review)

- **No new configuration.** A mailer answers a status request only from a peer that is pinned in `contacts` *and* passes the existing `peer_allowed` check on `policy.json` `allowed_peers`. Status is outbound data to that peer, and `allowed_peers` already decides who receives outbound data. With the deny-all template, no peer gets status.
- **Only the mailer uses the network.** The local mailer polls its peers on the existing scan cadence and caches the answers in `mail.db`. The tray reads that cache, as it reads everything else. It never contacts a peer.
- **No new port, no firewall change.** The route lives on the mailer's existing peer port (47832 by default, 47842 side by side).
- **`/capabilities` is unchanged.** TypeScript peers and older Rust builds answer `404` on the new route, and the tab shows them as "status not supported".

## Protocol: `agent-mail/1 status`

**Request.** `POST /status` carries a `Packet` (`{payload, signature}`, the same type `/message` uses), with a body of at most 4 KiB.
- `payload` is canonical JSON: `{protocol: "agent-mail/1 status request", identity: <requester public>, recipient: <responder fp>, timestamp: <ms>, nonce: <uuid>}`.
- The requester signs it with Ed25519.

**Responder checks, in this order, before any database read beyond the contact lookup:**
1. The body size and the parse.
2. `protocol`.
3. The requester fingerprint is a pinned contact.
4. The signature verifies against the **pinned** key, never the key the packet carries.
5. `recipient` is the responder's own fingerprint.
6. The timestamp is within ±300 s.
7. The nonce hasn't been seen in the last 10 minutes.
8. `peer_allowed`.

Every failure returns the same empty `404`, so the route doesn't reveal which fingerprints are pinned.

**Response.** `200` carries a `Packet`. Its payload has the same shape as a sealed message, `{protocol: "agent-mail/1 status", identity, recipient, timestamp, nonce, ephemeral, iv, tag, ciphertext}`, and the responder signs it.
- The plaintext is the status snapshot.
- It is encrypted to the requester's **pinned** X25519 key with HKDF info `agent-mail/1 status encryption`. That string differs from the message string, so a status packet can never be read as a message or a receipt, and the reverse.

**Requester checks:**
- the signature against the responder's pinned key;
- `recipient` is its own fingerprint;
- the nonce matches the request;
- the timestamp is within ±300 s;
- the plaintext passes the strict snapshot schema.

## Status snapshot (metadata only)

A typed struct with `deny_unknown_fields`, a length cap on every string and a count cap on every list:
- `name`, `version` (the build's package version), `generated_at`;
- `mailer`: `started_at`, and `outbox` counts `{pending, failed}`;
- `queue`: `{unread, sent}`;
- `dispatch`: `{enabled}`;
- `hosts`: at most 32 entries, each `{name, fingerprint, last_seen}`. No endpoints;
- `inbox`: at most 20 recent entries, each `{sender_name, created_at, project, bytes, acked}`. No text, no ids;
- `runs`: at most 20 recent entries, each `{state, outcome, runner, project_tag, started_at, finished_at}`. No paths and no reply text.

**Adding a field later.** `deny_unknown_fields` means a build that doesn't know a new field refuses the whole snapshot. A change to the snapshot's fields therefore needs a new protocol string, never a silent addition.

## Acceptance criteria

- **PS-1.** `mail-core` builds and verifies the request and response packets above. A status packet is refused by `unseal` and `verify_receipt`, and a message packet is refused by the status verifier. The existing golden vectors still pass unchanged.
- **PS-2.** `agent-maild` serves `POST /status`. It answers a pinned, allowed peer and returns the same `404` for each of these: unknown fingerprint, a signature made with a key other than the pinned one, the wrong recipient, an expired timestamp, a replayed nonce, a peer not in `allowed_peers`, an oversize body. Signature checks run before the snapshot is built, and the build runs off the async workers.
- **PS-3.** The snapshot type has no field that can hold message text or a local path. A test sends a message with a marker string and asserts the marker is absent from the response plaintext.
- **PS-4.** The mailer polls each pinned peer that passes `peer_allowed`, on the scan interval. It stores the last good snapshot, the time it was fetched and the last error in a new `mail.db` table, `peer_status` (schema v5, migrated like v2 to v4). A `404` is stored as `not_supported`, not as a failure. A peer whose snapshot fails the schema is stored as an error.
- **PS-5.** The tray's `/api/dashboard` adds `peers`, read from `peer_status`. The page's **Peers** tab shows each peer's name, state (ok, stale, unreachable, not supported), fetched time, queue counts, dispatch state and recent inbox and run metadata. Every peer string goes into the page as text, never as HTML. A test puts a `<script>` tag in a peer name and checks it isn't parsed as markup. The kill switch and every other write stay loopback-only, and AC-9 is unchanged. Three more states keep an old answer from looking current: error, not asked (the peer isn't in `allowed_peers`, or there is no valid policy) and not checked yet. A peer is stale when it was last asked more than 5 minutes ago.
- **PS-6.** `docs/operations.md` and the Rust spec say how the Peers tab works, that it needs both PCs on the new build with each other pinned and allowed, and that it adds no port or firewall rule.

## Out of scope

- A dashboard on the LAN, or any remote write.
- Relaying status through a third PC.
- TypeScript peers answering `/status`.
