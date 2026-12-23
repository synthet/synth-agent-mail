import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { copyFileSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const script = fileURLToPath(new URL("../scripts/upgrade-rust.ps1", import.meta.url));
const programs = ["agent-mail.exe", "agent-maild.exe", "agent-mail-tray.exe"];
const windowsOnly = { skip: process.platform !== "win32" };

function setup(t) {
  const root = mkdtempSync(join(tmpdir(), "agent-mail-upgrade-"));
  const dir = (name) => join(root, name);
  // Processes first: Windows can't delete a file that is still in use.
  dir.children = [];
  t.after(async () => {
    for (const child of dir.children) {
      if (child.exitCode === null && child.signalCode === null) {
        child.kill();
        await once(child, "exit");
      }
    }
    rmSync(root, { recursive: true, force: true, maxRetries: 10, retryDelay: 200 });
  });
  for (const name of ["source", "install", "home", "backups"]) mkdirSync(dir(name));
  for (const name of programs) {
    writeFileSync(join(dir("source"), name), `new ${name}`);
    writeFileSync(join(dir("install"), name), `old ${name}`);
  }
  // No mail.db-wal or mail.db-shm: they are absent after a clean stop.
  writeFileSync(join(dir("home"), "mail.db"), "database");
  writeFileSync(join(dir("home"), "policy.json"), "policy");
  writeFileSync(join(dir("home"), "identity.json"), "private key");
  return dir;
}

function upgrade(dir, ...extra) {
  const args = ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", script, "-Source", dir("source"),
    "-InstallDir", dir("install"), "-MailHome", dir("home"), "-BackupRoot", dir("backups"), "-SkipTasks", ...extra];
  return spawnSync("powershell", args, { encoding: "utf8" });
}

const installed = (dir) => programs.map((name) => readFileSync(join(dir("install"), name), "utf8"));
const oldPrograms = programs.map((name) => `old ${name}`);
const newPrograms = programs.map((name) => `new ${name}`);

// Runs a copy of node under the given program name, so the script sees a real process with that path.
async function run(dir, folder, name) {
  const path = join(dir(folder), name);
  copyFileSync(process.execPath, path);
  const child = spawn(path, ["-e", "console.log('up'); setInterval(() => {}, 1000)"]);
  dir.children.push(child);
  await once(child.stdout, "data");
  return child;
}

test("upgrade replaces the programs and backs up the old ones, the database and the policy", windowsOnly, (t) => {
  const dir = setup(t);
  const result = upgrade(dir);
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(installed(dir), newPrograms);
  const [backup] = readdirSync(dir("backups"));
  assert.deepEqual(readdirSync(join(dir("backups"), backup)).sort(), [...programs, "mail.db", "policy.json"].sort());
  assert.equal(readFileSync(join(dir("backups"), backup, "agent-mail.exe"), "utf8"), "old agent-mail.exe");
});

test("a dry run changes nothing", windowsOnly, (t) => {
  const dir = setup(t);
  const result = upgrade(dir, "-WhatIf");
  assert.equal(result.status, 0, result.stderr);
  assert.deepEqual(installed(dir), oldPrograms);
  assert.deepEqual(readdirSync(dir("backups")), []);
});

test("upgrade refuses while a session runs agent-mail.exe", windowsOnly, async (t) => {
  const dir = setup(t);
  const session = await run(dir, "install", "agent-mail.exe");
  const result = upgrade(dir);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /Close every Claude Code/);
  assert.equal(session.exitCode, null);
  assert.deepEqual(installed(dir).slice(1), oldPrograms.slice(1));
  assert.deepEqual(readdirSync(dir("backups")), []);
});

test("upgrade ends a leftover mailer in the install folder only", windowsOnly, async (t) => {
  const dir = setup(t);
  mkdirSync(dir("elsewhere"));
  const leftover = await run(dir, "install", "agent-maild.exe");
  const other = await run(dir, "elsewhere", "agent-maild.exe");
  const ended = once(leftover, "exit");
  const result = upgrade(dir);
  assert.equal(result.status, 0, result.stderr);
  await ended;
  assert.equal(other.exitCode, null);
  assert.deepEqual(installed(dir), newPrograms);
});

test("a failed copy puts the old programs back", windowsOnly, async (t) => {
  const dir = setup(t);
  // Readable, so the backup works, but not writable: the third copy fails after two succeeded.
  const hold = "$f = [IO.File]::Open($env:HOLD, 'Open', 'Read', 'Read'); 'held'; [Console]::In.ReadLine() | Out-Null; $f.Close()";
  const holder = spawn("powershell", ["-NoProfile", "-Command", hold], {
    env: { ...process.env, HOLD: join(dir("install"), "agent-mail-tray.exe") },
  });
  dir.children.push(holder);
  await once(holder.stdout, "data");
  const result = upgrade(dir);
  assert.notEqual(result.status, 0);
  assert.match(result.stderr, /old programs are back in place/);
  assert.deepEqual(installed(dir), oldPrograms);
});
