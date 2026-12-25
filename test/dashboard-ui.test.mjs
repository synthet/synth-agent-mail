import assert from "node:assert/strict";
import { test } from "node:test";
import vm from "node:vm";
import { readFileSync } from "node:fs";
import { dashboardHtml } from "../dist/dashboard.js";
import { faviconSvg } from "../dist/favicon.js";

/** Just enough DOM to run the dashboard script: elements, children, text, class names, events. */
class FakeElement {
  constructor(tag) { this.tagName = tag; this.children = []; this.listeners = {}; this.textContent = ""; this.className = ""; this.hidden = false; this.title = ""; this.open = false; }
  get firstChild() { return this.children[0] ?? null; }
  appendChild(child) { this.children.push(child); return child; }
  removeChild(child) { this.children.splice(this.children.indexOf(child), 1); return child; }
  addEventListener(type, fn) { (this.listeners[type] ??= []).push(fn); }
  dispatch(type) { for (const fn of this.listeners[type] ?? []) fn({ target: this }); }
  get classList() { return { toggle() {} }; }
  getAttribute() { return null; }
  closest() { return null; }
  focus() {}
  // This page never parses text as markup. A real browser would, so here it fails the test.
  set innerHTML(_) { throw new Error("innerHTML is not allowed"); }
  set outerHTML(_) { throw new Error("outerHTML is not allowed"); }
  insertAdjacentHTML() { throw new Error("insertAdjacentHTML is not allowed"); }
  all() { return this.children.flatMap((c) => [c, ...c.all()]); }
  findAll(tag) { return this.children.flatMap((c) => [...(c.tagName === tag ? [c] : []), ...c.findAll(tag)]); }
}

function runDashboard(html = dashboardHtml) {
  const ids = new Map();
  const document = {
    getElementById: (id) => { if (!ids.has(id)) ids.set(id, new FakeElement("div")); return ids.get(id); },
    createElement: (tag) => new FakeElement(tag),
    querySelectorAll: () => [],
    querySelector: () => new FakeElement("div"),
  };
  let tick = null;
  let payload = null;
  const posts = [];
  const fetch = async (url, options = {}) => {
    const post = options.method === "POST";
    if (post) posts.push({ url, body: JSON.parse(options.body) });
    return { ok: true, json: async () => (post ? {} : payload) };
  };
  const context = { document, fetch, setInterval: (fn) => { tick = fn; return 1; }, clearInterval() {}, Object, String, Date, Error, JSON };
  const script = /<script>([\s\S]*)<\/script>/.exec(html)[1];
  return {
    start(data) { payload = data; vm.runInNewContext(script, context); },
    async refresh(data) { payload = data; tick(); await new Promise((resolve) => setTimeout(resolve, 0)); },
    details: (id = "received") => ids.get(id).findAll("details"),
    all: (id) => ids.get(id).all(),
    text: (id) => ids.get(id)?.textContent,
    hidden: (id) => ids.get(id)?.hidden,
    async click(id) { ids.get(id).dispatch("click"); await new Promise((resolve) => setTimeout(resolve, 0)); },
    posts,
  };
}

const longText = (label) => `${label} ${"x".repeat(200)}`;
const snapshot = (texts) => ({
  mode: "peer", journal: true, generated_at: new Date().toISOString(), agent: { id: "Beta" },
  mailbox: { connected: true, candidates: ["peer"] }, wake: { mode: "off" }, agents: { agents: [] },
  remote: null, local: {}, outbox: [], log: "",
  recent: texts.map((text, i) => ({
    status: "new", source: "peer",
    message: { sender: "Alpha", type: "chat", created_at: `2026-11-10T18:0${i}:00.000Z`, conversation_id: `c${i}`, body: { text } },
  })),
});

test("auto-refresh keeps an expanded message open, and a collapsed one closed", async () => {
  const ui = runDashboard();
  const first = snapshot([longText("one"), longText("two")]);
  ui.start(first);
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(ui.details().length, 2);

  const [one] = ui.details();
  one.open = true; one.dispatch("toggle");
  await ui.refresh(first);
  assert.deepEqual(ui.details().map((d) => d.open), [true, false], "the expanded card survives a refresh");

  // A new message arrives; the expanded one stays open.
  await ui.refresh(snapshot([longText("one"), longText("two"), longText("three")]));
  assert.deepEqual(ui.details().map((d) => d.open), [true, false, false]);

  const [reopened] = ui.details();
  reopened.open = false; reopened.dispatch("toggle");
  await ui.refresh(first);
  assert.deepEqual(ui.details().map((d) => d.open), [false, false], "a card the user collapsed stays collapsed");
});

test("the Rust tray page doesn't count expired outbox rows as waiting", async () => {
  const rustHtml = readFileSync(new URL("../rust/agent-mail-tray/assets/dashboard.html", import.meta.url), "utf8");
  const ui = runDashboard(rustHtml);
  const row = (status, i) => ({ recipient: "ZEPHYR", created_at: `2026-12-09T01:0${i}:00.000Z`, type: "task", status, attempts: 3, last_error: status === "expired" ? "task_expired: the peer stayed unreachable" : null });
  const data = { ...snapshot([]), outbox: [row("queued", 0), row("expired", 1), row("expired", 2)] };
  ui.start(data);
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.equal(ui.text("count-waiting"), "1", "only the queued row is waiting");
  assert.match(ui.text("headline"), / · 1 waiting$/);
  assert.equal(ui.details().length, 0);

  await ui.refresh({ ...data, outbox: [row("expired", 1)] });
  assert.equal(ui.text("count-waiting"), "0");
  assert.doesNotMatch(ui.text("headline"), /waiting/, "an outbox with only expired rows has nothing waiting");
});

test("the Rust tray page asks before it turns dispatch on, and turns it off with one click", async () => {
  const rustHtml = readFileSync(new URL("../rust/agent-mail-tray/assets/dashboard.html", import.meta.url), "utf8");
  const ui = runDashboard(rustHtml);
  const at = "2026-12-19T10:00:00.000Z";
  const data = (enabled, last_change = null) => ({ ...snapshot([]), dispatch: { enabled, last_change } });
  ui.start(data(false));
  await new Promise((resolve) => setTimeout(resolve, 0));
  assert.match(ui.text("dispatch-changed"), /no change recorded/i);

  await ui.click("dispatch");
  assert.deepEqual(ui.posts, [], "the first click only asks");
  assert.equal(ui.hidden("dispatch-confirm"), false);
  await ui.refresh(data(false));
  assert.equal(ui.hidden("dispatch-confirm"), false, "a refresh keeps the question open");

  await ui.click("dispatch-cancel");
  assert.equal(ui.hidden("dispatch-confirm"), true);
  assert.deepEqual(ui.posts, [], "cancel sends nothing");

  await ui.click("dispatch");
  await ui.click("dispatch-yes");
  assert.deepEqual(ui.posts, [{ url: "/api/dispatch", body: { enabled: true, confirm: true } }]);
  assert.equal(ui.hidden("dispatch-confirm"), true);

  await ui.refresh(data(true, { at, enabled: true, source: "tray" }));
  assert.ok(ui.text("dispatch-changed").includes(new Date(at).toLocaleString()));
  assert.match(ui.text("dispatch-changed"), /tray/);
  await ui.click("dispatch");
  assert.deepEqual(ui.posts[1], { url: "/api/dispatch", body: { enabled: false } }, "turning off is one click");
  assert.equal(ui.hidden("dispatch-confirm"), true);

  await ui.refresh(data(false, { at, enabled: true, source: "dashboard" }));
  assert.match(ui.text("dispatch-changed"), /policy\.json/, "a change made elsewhere is not passed off as the recorded one");

  await ui.click("dispatch");
  await ui.refresh(data(true));
  assert.equal(ui.hidden("dispatch-confirm"), true, "the question closes once dispatch is already on");
});

test("the Peers tab shows peer text as text, marks old data, and keeps its lists open", async () => {
  const rustHtml = readFileSync(new URL("../rust/agent-mail-tray/assets/dashboard.html", import.meta.url), "utf8");
  const ui = runDashboard(rustHtml);
  const markup = "<script>alert(1)</script>";
  const at = "2026-12-22T14:00:00.000Z";
  const answer = {
    name: markup, version: "0.1.0", generated_at: 1, mailer: { started_at: 1, outbox: { pending: 2, failed: 1 } },
    queue: { unread: 4, sent: 31 }, dispatch: { enabled: false }, hosts: [],
    inbox: [{ sender_name: markup, created_at: 1, project: "demo", bytes: 120, acked: false }],
    runs: [{ state: "done", outcome: null, runner: "claude", project_tag: "demo", started_at: 8.64e15 + 1, finished_at: null }],
  };
  const peer = (state, more = {}) => ({ name: state, fingerprint: state, state, checked_at: at, fetched_at: null, last_error: null, snapshot: null, ...more });
  const data = { ...snapshot([]), peers: [
    peer("ok", { name: markup, fetched_at: at, snapshot: answer }),
    peer("unreachable", { fetched_at: at, snapshot: answer, last_error: markup }),
    peer("stale"), peer("not_supported"), peer("error"), peer("not_asked"), peer("not_checked", { checked_at: null }),
  ] };
  ui.start(data);
  await new Promise((resolve) => setTimeout(resolve, 0));

  assert.equal(ui.text("count-peers"), "7");
  const nodes = ui.all("peers");
  const texts = nodes.map((node) => node.textContent);
  assert.equal(nodes.filter((node) => node.tagName === "script").length, 0);
  assert.equal(texts.filter((text) => text === markup).length, 3, "the peer's name and the sender in both inboxes, unchanged");
  assert.ok(texts.includes(`Last error: ${markup}`));
  for (const state of ["ok", "unreachable", "stale", "not supported", "error", "not asked", "not checked yet"]) assert.ok(texts.includes(state), state);
  assert.ok(texts.includes("Unread 4 · Sent 31 · Pending 2 · Failed 1 · Dispatch off · v0.1.0"));
  assert.equal(texts.filter((text) => text.includes(" · data as of ")).length, 1);
  assert.equal(texts.filter((text) => text.includes(" · old data, as of ")).length, 1, "an unreachable peer's data is marked as old");
  assert.ok(texts.some((text) => /older build, it hasn't pinned or allowed this PC, or the two clocks differ/.test(text)));
  assert.ok(texts.includes("unknown time"), "a time out of range doesn't break the page");

  const [inbox] = ui.details("peers");
  inbox.open = true; inbox.dispatch("toggle");
  await ui.refresh(data);
  assert.deepEqual(ui.details("peers").map((d) => d.open), [true, false, false, false], "a refresh keeps the opened list open");
});

test("both dashboard pages link only the .ico and show the 32 px mark in the header", () => {
  const rustHtml = readFileSync(new URL("../rust/agent-mail-tray/assets/dashboard.html", import.meta.url), "utf8");
  const paths = (svg) => [...svg.matchAll(/<path d="([^"]+)"/g)].map((m) => m[1]);
  assert.equal(paths(faviconSvg).length, 2);
  for (const html of [dashboardHtml, rustHtml]) {
    // A linked SVG would win over the .ico and its hand-drawn 16 px image.
    assert.deepEqual([...html.matchAll(/<link rel="icon" href="([^"?]+)/g)].map((m) => m[1]), ["/favicon.ico"]);
    assert.deepEqual(paths(html.match(/<svg class="brand-mark"[\s\S]*?<\/svg>/)[0]), paths(faviconSvg));
  }
});
