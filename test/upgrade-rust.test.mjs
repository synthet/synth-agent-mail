import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { accessSync, chmodSync, constants, copyFileSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { test } from "node:test";
import { fileURLToPath } from "node:url";

const script = fileURLToPath(new URL("../scripts/upgrade-rust.ps1", import.meta.url));
const programs = ["agent-mail.exe", "agent-maild.exe", "agent-mail-tray.exe"];
const shells = process.platform === "win32"
  ? ["powershell", "pwsh"].filter((shell) => spawnSync(shell, ["-NoProfile", "-Command", "exit 0"]).status === 0)
  : [];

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

// Keeps a file open so that others can only read it ("Read") or not open it at all ("None").
async function hold(dir, path, share) {
  const code = "$f = [IO.File]::Open($env:HOLD, 'Open', 'Read', $env:SHARE); 'held'; Start-Sleep 60; $f.Close()";
  const child = spawn("powershell", ["-NoProfile", "-Command", code], { env: { ...process.env, HOLD: path, SHARE: share } });
  dir.children.push(child);
  await once(child.stdout, "data");
}

test("the upgrade tests need Windows PowerShell", { skip: process.platform !== "win32" }, () => {
  assert.ok(shells.includes("powershell"));
});

for (const shell of shells) {
  const upgrade = (dir, ...extra) => spawnSync(shell, ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", script,
    "-Source", dir("source"), "-InstallDir", dir("install"), "-MailHome", dir("home"), "-BackupRoot", dir("backups"),
    "-SkipTasks", ...extra], { encoding: "utf8" });
  // Error text wraps at the console width.
  const errors = (result) => `${result.stdout}${result.stderr}`.replace(/\x1b\[[0-9;]*m/g, "").replace(/[\s|]+/g, " ");

  test(`${shell}: upgrade replaces the programs and backs up programs, database and policy`, (t) => {
    const dir = setup(t);
    const result = upgrade(dir);
    assert.equal(result.status, 0, errors(result));
    assert.deepEqual(installed(dir), newPrograms);
    assert.deepEqual(readdirSync(dir("install")).sort(), [...programs].sort());
    const [backup] = readdirSync(dir("backups"));
    assert.deepEqual(readdirSync(join(dir("backups"), backup)).sort(), [...programs, "mail.db", "policy.json"].sort());
    assert.equal(readFileSync(join(dir("backups"), backup, "agent-mail.exe"), "utf8"), "old agent-mail.exe");
  });

  test(`${shell}: a dry run changes nothing`, (t) => {
    const dir = setup(t);
    const result = upgrade(dir, "-WhatIf");
    assert.equal(result.status, 0, errors(result));
    assert.deepEqual(installed(dir), oldPrograms);
    assert.deepEqual(readdirSync(dir("backups")), []);
  });

  test(`${shell}: upgrade refuses while a session runs agent-mail.exe`, async (t) => {
    const dir = setup(t);
    const session = await run(dir, "install", "agent-mail.exe");
    const result = upgrade(dir);
    assert.notEqual(result.status, 0);
    assert.match(errors(result), /Close every Claude Code/);
    assert.equal(session.exitCode, null);
    assert.deepEqual(readdirSync(dir("install")).sort(), [...programs].sort());
    assert.deepEqual(readdirSync(dir("backups")), []);
  });

  test(`${shell}: upgrade refuses a session that was started through a junction`, async (t) => {
    const dir = setup(t);
    symlinkSync(dir("install"), dir("link"), "junction");
    const session = await run(dir, "link", "agent-mail.exe");
    const result = upgrade(dir);
    assert.notEqual(result.status, 0);
    assert.match(errors(result), /Close every Claude Code/);
    assert.equal(session.exitCode, null);
  });

  test(`${shell}: upgrade ends a leftover mailer in the install folder only`, async (t) => {
    const dir = setup(t);
    mkdirSync(dir("elsewhere"));
    const leftover = await run(dir, "install", "agent-maild.exe");
    const other = await run(dir, "elsewhere", "agent-maild.exe");
    const ended = once(leftover, "exit");
    const result = upgrade(dir);
    assert.equal(result.status, 0, errors(result));
    await ended;
    assert.equal(other.exitCode, null);
    assert.deepEqual(installed(dir), newPrograms);
  });

  test(`${shell}: a source that can't be read changes nothing`, async (t) => {
    const dir = setup(t);
    await hold(dir, join(dir("source"), "agent-maild.exe"), "None");
    assert.notEqual(upgrade(dir).status, 0);
    assert.deepEqual(installed(dir), oldPrograms);
    assert.deepEqual(readdirSync(dir("install")).sort(), [...programs].sort());
  });

  test(`${shell}: a program that is still held stops the upgrade before any swap`, async (t) => {
    const dir = setup(t);
    await hold(dir, join(dir("install"), "agent-mail-tray.exe"), "Read");
    const result = upgrade(dir);
    assert.notEqual(result.status, 0);
    assert.match(errors(result), /Nothing was replaced/);
    assert.deepEqual(installed(dir), oldPrograms);
  });

  test(`${shell}: a swap that fails half way puts the old programs back`, (t) => {
    const dir = setup(t);
    // A folder in the way of the third program's .old name: two programs are already swapped by then.
    mkdirSync(join(dir("install"), "agent-mail-tray.exe.old"));
    assert.notEqual(upgrade(dir).status, 0);
    assert.deepEqual(installed(dir), oldPrograms);
  });

  test(`${shell}: upgrade refuses after a run that was cut off`, (t) => {
    const dir = setup(t);
    writeFileSync(join(dir("install"), "agent-maild.exe.old"), "old agent-maild.exe");
    const result = upgrade(dir);
    assert.notEqual(result.status, 0);
    assert.match(errors(result), /cut off/);
    assert.equal(readFileSync(join(dir("install"), "agent-maild.exe.old"), "utf8"), "old agent-maild.exe");
  });

  // Runs the script with stand-ins for the task cmdlets, which log each call. Real tasks are never touched.
  const upgradeWithTasks = (dir, fail, state = "Running", block = "") => {
    const log = dir("calls.txt");
    const stub = dir("stub.ps1");
    writeFileSync(log, "");
    writeFileSync(stub, `
function Get-ScheduledTask {
  foreach ($n in 'mailer', 'tray') {
    $exe = if ($n -eq 'mailer') { 'agent-maild.exe' } else { 'agent-mail-tray.exe' }
    [pscustomobject]@{ TaskPath = '\\AgentMail\\'; TaskName = $n; State = $env:T_STATE
      Actions = @([pscustomobject]@{ Execute = "$env:T_INSTALL\\$exe"; Arguments = "--home $env:T_HOME" }) }
  }
}
function Write-Call($verb, $name) {
  Add-Content -LiteralPath $env:T_LOG -Value "$verb $name"
  if ("$verb $name" -eq $env:T_FAIL) { throw "stub failure: $verb $name" }
}
function Disable-ScheduledTask { [CmdletBinding()] param($TaskPath, $TaskName) Write-Call disable $TaskName }
function Stop-ScheduledTask { [CmdletBinding()] param($TaskPath, $TaskName) Write-Call stop $TaskName }
function Enable-ScheduledTask { [CmdletBinding()] param($TaskPath, $TaskName) Write-Call enable $TaskName }
function Start-ScheduledTask { [CmdletBinding()] param($TaskPath, $TaskName) Write-Call start $TaskName }
if ($env:T_BLOCK) {
  # Once the first program is swapped, put a folder where the undo wants to move the new program.
  function Join-Path($Path, $ChildPath) {
    if ([IO.File]::Exists("$env:T_BLOCK.old")) { [void][IO.Directory]::CreateDirectory("$env:T_BLOCK.new") }
    Microsoft.PowerShell.Management\\Join-Path $Path $ChildPath
  }
}
& $env:T_SCRIPT -Source $env:T_SOURCE -InstallDir $env:T_INSTALL -MailHome $env:T_HOME -BackupRoot $env:T_BACKUPS
`);
    const result = spawnSync(shell, ["-NoProfile", "-ExecutionPolicy", "Bypass", "-File", stub], { encoding: "utf8", env: {
      ...process.env, T_SCRIPT: script, T_LOG: log, T_FAIL: fail, T_STATE: state, T_BLOCK: block, T_SOURCE: dir("source"), T_BACKUPS: dir("backups"),
      // Real tasks hold long paths, but TEMP on a CI runner can be a short one.
      T_INSTALL: realpathSync.native(dir("install")), T_HOME: realpathSync.native(dir("home")) } });
    return { result, calls: readFileSync(log, "utf8").trim().split(/\r?\n/) };
  };

  test(`${shell}: a task that does not start again does not keep the other one off`, (t) => {
    const dir = setup(t);
    const { result, calls } = upgradeWithTasks(dir, "start mailer");
    assert.notEqual(result.status, 0);
    assert.match(errors(result), /Task mailer did not start again/);
    assert.deepEqual(calls, ["disable mailer", "stop mailer", "disable tray", "stop tray",
      "enable mailer", "start mailer", "enable tray", "start tray"]);
    assert.deepEqual(installed(dir), newPrograms);
  });

  test(`${shell}: a task that can't be disabled stops the upgrade, and the tasks run again`, (t) => {
    const dir = setup(t);
    const { result, calls } = upgradeWithTasks(dir, "disable tray");
    assert.notEqual(result.status, 0);
    assert.deepEqual(calls.slice(-4), ["enable mailer", "start mailer", "enable tray", "start tray"]);
    assert.deepEqual(installed(dir), oldPrograms);
  });

  test(`${shell}: a mailer that ran while its task showed Ready is started again`, async (t) => {
    const dir = setup(t);
    await run(dir, "install", "agent-maild.exe");
    // The failed start ends the script before it waits for a real mailer.
    const { result, calls } = upgradeWithTasks(dir, "start mailer", "Ready");
    assert.notEqual(result.status, 0);
    assert.deepEqual(calls.slice(-3), ["enable mailer", "start mailer", "enable tray"]);
    assert.match(errors(result), /Task tray was not running, so it was not started/);
    assert.deepEqual(installed(dir), newPrograms);
  });

  test(`${shell}: tasks that were not running stay stopped and are named`, (t) => {
    const dir = setup(t);
    const { result, calls } = upgradeWithTasks(dir, "", "Ready");
    assert.equal(result.status, 0, errors(result));
    assert.ok(!calls.some((call) => call.startsWith("start")));
    assert.match(errors(result), /Task mailer was not running/);
    assert.match(errors(result), /Task tray was not running/);
  });

  test(`${shell}: when an old program can't be put back, both tasks stay off and are named`, (t) => {
    const dir = setup(t);
    mkdirSync(join(dir("install"), "agent-mail-tray.exe.old"));
    const { result, calls } = upgradeWithTasks(dir, "", "Running", join(dir("install"), "agent-mail.exe"));
    assert.notEqual(result.status, 0);
    assert.deepEqual(calls, ["disable mailer", "stop mailer", "disable tray", "stop tray"]);
    const output = errors(result);
    assert.match(output, /agent-mail\.exe could not be put back/);
    assert.match(output, /enable and start each task/);
    assert.match(output, /-TaskName 'mailer' Start-ScheduledTask/);
    assert.match(output, /-TaskName 'tray' Start-ScheduledTask/);
  });

  test(`${shell}: a read-only source does not make the installed programs read-only`, (t) => {
    const dir = setup(t);
    for (const name of programs) chmodSync(join(dir("source"), name), 0o444);
    const result = upgrade(dir);
    assert.equal(result.status, 0, errors(result));
    for (const name of programs) accessSync(join(dir("install"), name), constants.W_OK);
  });
}
