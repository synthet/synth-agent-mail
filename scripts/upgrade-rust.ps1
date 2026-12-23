# Replaces agent-mail.exe, agent-maild.exe and agent-mail-tray.exe together, with a backup and a rollback.
# Close every Claude Code and Codex session first: each one runs agent-mail.exe. See docs/operations.md.
#   scripts\upgrade-rust.ps1 -WhatIf     show what would happen, change nothing
#   scripts\upgrade-rust.ps1             upgrade from rust\target\release
param(
    [string]$Source = (Join-Path (Split-Path -Parent $PSScriptRoot) 'rust\target\release'),
    [string]$InstallDir = (Join-Path $env:LOCALAPPDATA 'Programs\agent-mail-rs'),
    [string]$MailHome = (Join-Path $env:USERPROFILE '.agent-mail-rs'),
    [string]$BackupRoot = $env:LOCALAPPDATA,
    # For a scratch home that has no logon tasks.
    [switch]$SkipTasks,
    [switch]$WhatIf
)
$ErrorActionPreference = 'Stop'

$programs = 'agent-mail.exe', 'agent-maild.exe', 'agent-mail-tray.exe'
$InstallDir = [IO.Path]::GetFullPath($InstallDir).TrimEnd('\')
$backup = Join-Path $BackupRoot ('agent-mail-backup-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))

function Get-Installed([string[]]$Names) {
    foreach ($name in $Names) {
        $path = Join-Path $InstallDir $name
        Get-Process -Name ([IO.Path]::GetFileNameWithoutExtension($name)) -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -eq $path }
    }
}

# Not Get-FileHash: Windows PowerShell can't load it when PowerShell 7 started this script.
function Test-SameContent([string]$A, [string]$B) {
    $sha = [Security.Cryptography.SHA256]::Create()
    [BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($A))) -eq
        [BitConverter]::ToString($sha.ComputeHash([IO.File]::ReadAllBytes($B)))
}

function Assert-NoSession {
    $open = @(Get-Installed 'agent-mail.exe').Count
    if ($open -gt 0) {
        throw "$open agent-mail.exe process(es) are still running. Close every Claude Code and Codex session, then run this again."
    }
}

foreach ($name in $programs) {
    foreach ($dir in $Source, $InstallDir) {
        if (-not (Test-Path -LiteralPath (Join-Path $dir $name) -PathType Leaf)) { throw "$name is missing in $dir" }
    }
}
if (-not (Test-Path -LiteralPath $MailHome -PathType Container)) { throw "Mail home not found: $MailHome" }

# Only the tasks that start a program from this install folder.
$tasks = @()
if (-not $SkipTasks) {
    $tasks = @(Get-ScheduledTask -TaskPath '\AgentMail\' -ErrorAction SilentlyContinue | Where-Object {
            $action = ($_.Actions | ForEach-Object { "$($_.Execute) $($_.Arguments)" }) -join ' '
            $_.State -ne 'Disabled' -and $action.IndexOf("$InstallDir\", [StringComparison]::OrdinalIgnoreCase) -ge 0
        })
    if ($tasks.Count -eq 0) { throw "No enabled task under \AgentMail\ starts a program from $InstallDir" }
}

if ($WhatIf) {
    "Sessions to close first: $(@(Get-Installed 'agent-mail.exe').Count)"
    "Tasks to pause: $(($tasks | ForEach-Object TaskName) -join ', ')"
    "Backup folder: $backup"
    "Replace $($programs -join ', ') in $InstallDir from $Source"
    exit 0
}

Assert-NoSession
try {
    foreach ($task in $tasks) {
        # Disable first: the mailer task has a keep-alive trigger that starts it again within a minute.
        Disable-ScheduledTask -TaskPath $task.TaskPath -TaskName $task.TaskName | Out-Null
        Stop-ScheduledTask -TaskPath $task.TaskPath -TaskName $task.TaskName
    }
    # Stopping a task can leave its program running, so end what is left in the install folder.
    $deadline = (Get-Date).AddSeconds(5)
    while (@(Get-Installed 'agent-maild.exe', 'agent-mail-tray.exe').Count -gt 0 -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 250
    }
    Get-Installed 'agent-maild.exe', 'agent-mail-tray.exe' | ForEach-Object {
        "Ending $($_.Name) (process $($_.Id))"
        Stop-Process -Id $_.Id -Force
        $_.WaitForExit(10000) | Out-Null
    }
    Assert-NoSession

    New-Item -ItemType Directory -Path $backup | Out-Null
    foreach ($name in $programs) { Copy-Item -LiteralPath (Join-Path $InstallDir $name) -Destination $backup }
    # mail.db-wal and mail.db-shm are absent after a clean stop.
    Get-ChildItem -LiteralPath $MailHome -File | Where-Object { $_.Name -like 'mail.db*' -or $_.Name -eq 'policy.json' } |
        Copy-Item -Destination $backup

    try {
        foreach ($name in $programs) {
            Copy-Item -LiteralPath (Join-Path $Source $name) -Destination (Join-Path $InstallDir $name) -Force
        }
    } catch {
        $reason = $_.Exception.Message
        foreach ($name in $programs) {
            $old = Join-Path $backup $name
            $now = Join-Path $InstallDir $name
            if (-not (Test-SameContent $old $now)) {
                Copy-Item -LiteralPath $old -Destination $now -Force
            }
        }
        throw "The copy failed, so the old programs are back in place: $reason"
    }
} finally {
    foreach ($task in $tasks) {
        Enable-ScheduledTask -TaskPath $task.TaskPath -TaskName $task.TaskName | Out-Null
        Start-ScheduledTask -TaskPath $task.TaskPath -TaskName $task.TaskName
    }
}

if ($tasks.Count -gt 0) {
    $deadline = (Get-Date).AddSeconds(20)
    while (@(Get-Installed 'agent-maild.exe').Count -eq 0) {
        if ((Get-Date) -gt $deadline) { throw "The new mailer did not start. To go back, follow docs/operations.md with the files in $backup" }
        Start-Sleep -Milliseconds 500
    }
}
"Upgraded. Backup: $backup"
