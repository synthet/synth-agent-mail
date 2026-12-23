# Replaces agent-mail.exe, agent-maild.exe and agent-mail-tray.exe together, with a backup and a rollback.
# Close every Claude Code and Codex session first: each one runs agent-mail.exe. See docs/operations.md.
#   scripts\upgrade-rust.ps1 -WhatIf     show what would happen, change nothing
#   scripts\upgrade-rust.ps1             upgrade from rust\target\release
param(
    # Folder with the three programs, all from one build.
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
# Absolute, and with short names such as RUNNER~1 expanded.
function Get-FullPath([string]$Path) {
    [IO.Path]::GetFullPath($ExecutionContext.SessionState.Path.GetUnresolvedProviderPathFromPSPath($Path)).TrimEnd('\')
}
$Source = Get-FullPath $Source
$InstallDir = Get-FullPath $InstallDir
$MailHome = Get-FullPath $MailHome
$backup = Join-Path (Get-FullPath $BackupRoot) ('agent-mail-backup-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))

function Get-Installed([string[]]$Names) {
    foreach ($name in $Names) {
        $path = Join-Path $InstallDir $name
        Get-Process -Name ([IO.Path]::GetFileNameWithoutExtension($name)) -ErrorAction SilentlyContinue |
            Where-Object { $_.Path -and [IO.Path]::GetFullPath($_.Path) -eq $path }
    }
}

# Windows refuses this open while the program runs, also when it was started through another path.
function Test-InUse([string]$Name) {
    try {
        [IO.File]::Open((Join-Path $InstallDir $Name), 'Open', 'ReadWrite', 'None').Dispose()
        $false
    } catch {
        $true
    }
}

function Assert-NoSession {
    if (Test-InUse 'agent-mail.exe') {
        throw "agent-mail.exe is in use ($(@(Get-Installed 'agent-mail.exe').Count) processes found). Close every Claude Code and Codex session, then run this again."
    }
}

foreach ($name in $programs) {
    if (-not (Test-Path -LiteralPath (Join-Path $Source $name) -PathType Leaf)) { throw "$name is missing in $Source" }
    if (Test-Path -LiteralPath (Join-Path $InstallDir "$name.old") -PathType Leaf) {
        throw "$name.old in $InstallDir is left from an upgrade that was cut off. See 'If an upgrade was cut off' in docs/operations.md."
    }
    if (-not (Test-Path -LiteralPath (Join-Path $InstallDir $name) -PathType Leaf)) { throw "$name is missing in $InstallDir" }
}
if (-not (Test-Path -LiteralPath (Join-Path $MailHome 'mail.db') -PathType Leaf)) { throw "No mail.db in $MailHome" }

# Task cmdlets need their own -ErrorAction: at a prompt they ignore $ErrorActionPreference.
$tasks = @()
if (-not $SkipTasks) {
    # Only the tasks that start a program from this install folder.
    $tasks = @(Get-ScheduledTask -ErrorAction Stop | Where-Object { $_.TaskPath -eq '\AgentMail\' } | ForEach-Object {
            $action = ($_.Actions | ForEach-Object { "$($_.Execute) $($_.Arguments)" }) -join ' '
            if ($action.IndexOf("$InstallDir\", [StringComparison]::OrdinalIgnoreCase) -ge 0) {
                $program = if ($action -match 'agent-maild\.exe') { 'agent-maild.exe' } else { 'agent-mail-tray.exe' }
                [pscustomobject]@{
                    Path = $_.TaskPath; Name = $_.TaskName; State = "$($_.State)"; Action = $action; Program = $program
                    # The program can run while its task shows Ready.
                    WasRunning = "$($_.State)" -eq 'Running' -or @(Get-Installed $program).Count -gt 0
                }
            }
        })
    if ($tasks.Count -eq 0) { throw "No task under \AgentMail\ starts a program from $InstallDir" }
    foreach ($task in $tasks) {
        if ($task.State -eq 'Disabled') {
            throw "Task $($task.Name) is disabled. If an earlier upgrade was cut off, follow 'If an upgrade was cut off' in docs/operations.md. Otherwise enable and start the task. Then run this again."
        }
        if ($task.Action.IndexOf($MailHome, [StringComparison]::OrdinalIgnoreCase) -lt 0) {
            throw "Task $($task.Name) uses another mail home than $MailHome"
        }
    }
}

if ($WhatIf) {
    "Sessions to close first: $(@(Get-Installed 'agent-mail.exe').Count)"
    "Tasks to pause: $(($tasks | ForEach-Object Name) -join ', ')"
    "Backup folder: $backup"
    "Replace $($programs -join ', ') in $InstallDir from $Source"
    exit 0
}

Assert-NoSession
$done = $false
$problems = @()
try {
    # Copy everything next to the old programs first, so an unreadable source stops nothing.
    foreach ($name in $programs) {
        $new = Join-Path $InstallDir "$name.new"
        Copy-Item -LiteralPath (Join-Path $Source $name) -Destination $new -Force
        # A read-only program would block the next upgrade.
        Set-ItemProperty -LiteralPath $new -Name IsReadOnly -Value $false
    }

    foreach ($task in $tasks) {
        # Disable first: the mailer task has a keep-alive trigger that starts it again within a minute.
        Disable-ScheduledTask -TaskPath $task.Path -TaskName $task.Name -ErrorAction Stop | Out-Null
        Stop-ScheduledTask -TaskPath $task.Path -TaskName $task.Name -ErrorAction Stop
    }
    # Stopping a task can leave its program running, so end what is left in the install folder.
    $deadline = (Get-Date).AddSeconds(5)
    while (@(Get-Installed 'agent-maild.exe', 'agent-mail-tray.exe').Count -gt 0 -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 250
    }
    Get-Installed 'agent-maild.exe', 'agent-mail-tray.exe' | ForEach-Object {
        "Ending $($_.Name) (process $($_.Id))"
        Stop-Process -Id $_.Id -Force -ErrorAction SilentlyContinue
        $_.WaitForExit(10000) | Out-Null
    }
    Assert-NoSession
    foreach ($name in $programs) {
        if (Test-InUse $name) { throw "$name is still in use, or can't be written. Nothing was replaced." }
    }

    New-Item -ItemType Directory -Path $backup | Out-Null
    foreach ($name in $programs) { Copy-Item -LiteralPath (Join-Path $InstallDir $name) -Destination $backup }
    # mail.db-wal and mail.db-shm are absent after a clean stop.
    Get-ChildItem -LiteralPath $MailHome -File | Where-Object { $_.Name -like 'mail.db*' -or $_.Name -eq 'policy.json' } |
        Copy-Item -Destination $backup

    foreach ($name in $programs) {
        $path = Join-Path $InstallDir $name
        [IO.File]::Move($path, "$path.old")
        [IO.File]::Move("$path.new", $path)
    }
    $done = $true
} finally {
    # Runs after an error and after Ctrl+C. A program that has an .old file was moved aside: put it back.
    foreach ($name in $programs) {
        $path = Join-Path $InstallDir $name
        try {
            if (-not $done -and [IO.File]::Exists("$path.old")) {
                if ([IO.File]::Exists($path)) { [IO.File]::Move($path, "$path.new") }
                [IO.File]::Move("$path.old", $path)
            }
        } catch {
            $problems += "$name could not be put back: $($_.Exception.Message)"
        }
        foreach ($rest in "$path.new", $(if ($done) { "$path.old" })) {
            try { if ($rest) { [IO.File]::Delete($rest) } } catch { Write-Warning "Could not delete $rest" }
        }
    }
    if ($problems.Count -gt 0) {
        $problems += "The logon tasks stay disabled. Copy the three programs from $backup to $InstallDir, delete any .exe.old file there, then enable and start each task:"
        foreach ($task in $tasks) {
            $problems += "Enable-ScheduledTask -TaskPath '$($task.Path)' -TaskName '$($task.Name)' | Start-ScheduledTask"
        }
    } else {
        foreach ($task in $tasks) {
            try {
                Enable-ScheduledTask -TaskPath $task.Path -TaskName $task.Name -ErrorAction Stop | Out-Null
                if ($task.WasRunning) {
                    Start-ScheduledTask -TaskPath $task.Path -TaskName $task.Name -ErrorAction Stop
                } else {
                    Write-Warning "Task $($task.Name) was not running, so it was not started. To start it: Start-ScheduledTask -TaskPath '$($task.Path)' -TaskName '$($task.Name)'"
                }
            } catch {
                $problems += "Task $($task.Name) did not start again: $($_.Exception.Message)"
            }
        }
    }
    $problems | ForEach-Object { Write-Warning $_ }
}
if ($problems.Count -gt 0) { throw "The programs were replaced, but see the warnings above. Backup: $backup" }

if (@($tasks | Where-Object { $_.WasRunning -and $_.Program -eq 'agent-maild.exe' }).Count -gt 0) {
    # Not just a process: the mailer has to answer, which it does only after it has opened mail.db.
    $deadline = (Get-Date).AddSeconds(30)
    do {
        Start-Sleep -Seconds 2
        $status = "$(& (Join-Path $InstallDir 'agent-mail.exe') --home $MailHome status)"
    } until ($status -match '"mailer_running":\s*true' -or (Get-Date) -gt $deadline)
    if ($status -notmatch '"mailer_running":\s*true') {
        throw "The programs were replaced, but the mailer has not answered within 30 seconds. Wait a minute, then run: & '$(Join-Path $InstallDir 'agent-mail.exe')' --home '$MailHome' status. Only if mailer_running stays false, follow 'Go back to the old version' in docs/operations.md with $backup"
    }
}
if (@($tasks | Where-Object { $_.WasRunning -and $_.Program -eq 'agent-mail-tray.exe' }).Count -gt 0) {
    $deadline = (Get-Date).AddSeconds(10)
    while (@(Get-Installed 'agent-mail-tray.exe').Count -eq 0 -and (Get-Date) -lt $deadline) {
        Start-Sleep -Milliseconds 500
    }
    if (@(Get-Installed 'agent-mail-tray.exe').Count -eq 0) { Write-Warning 'The tray is not running.' }
}
"Upgraded. Backup: $backup"
