[CmdletBinding()]
param(
    [Parameter(Mandatory=$true)]
    [string]$BackupDir,
    [string]$TaskXmlDir = '',
    [switch]$DryRun,
    [switch]$Apply,
    [switch]$StopRustProcesses
)

$ErrorActionPreference = 'Stop'
if ($DryRun -and $Apply) { throw 'Specify either -DryRun or -Apply, not both.' }
if (-not $DryRun -and -not $Apply) { throw 'Specify -DryRun or -Apply.' }
$BackupDir = [IO.Path]::GetFullPath($BackupDir)
$manifestPath = Join-Path $BackupDir 'manifest.json'
if (-not (Test-Path -LiteralPath $manifestPath)) { throw "Cutover manifest not found: $manifestPath" }

function Get-Sha256Hex([string]$Path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        $stream = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
        try { return (($sha.ComputeHash($stream) | ForEach-Object { $_.ToString('x2') }) -join '') }
        finally { $stream.Dispose() }
    } finally { $sha.Dispose() }
}

function Get-Sha256HexFromText([string]$Text) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return (($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($Text)) | ForEach-Object { $_.ToString('x2') }) -join '') }
    finally { $sha.Dispose() }
}

function Restore-ExactFile([string]$BackupPath, [string]$Destination, [string]$ExpectedSha) {
    if (-not (Test-Path -LiteralPath $BackupPath)) { throw "Backup file missing: $BackupPath" }
    $backupSha = Get-Sha256Hex $BackupPath
    if ($backupSha -ne $ExpectedSha) { throw "Backup checksum mismatch for $BackupPath" }
    $parent = Split-Path -Parent $Destination
    if (-not (Test-Path -LiteralPath $parent)) { [void][IO.Directory]::CreateDirectory($parent) }
    $temporary = $Destination + '.rollback-' + [Guid]::NewGuid().ToString('N') + '.tmp'
    [IO.File]::Copy($BackupPath, $temporary, $true)
    if ((Get-Sha256Hex $temporary) -ne $ExpectedSha) {
        [IO.File]::Delete($temporary)
        throw "Restored temporary file checksum mismatch for $Destination"
    }
    if (Test-Path -LiteralPath $Destination) {
        $previous = $Destination + '.previous-' + [Guid]::NewGuid().ToString('N') + '.tmp'
        [IO.File]::Replace($temporary, $Destination, $previous)
        if (Test-Path -LiteralPath $previous) { [IO.File]::Delete($previous) }
    } else {
        [IO.File]::Move($temporary, $Destination)
    }
    if ((Get-Sha256Hex $Destination) -ne $ExpectedSha) {
        throw "Restored file checksum mismatch for $Destination"
    }
}

$manifest = [IO.File]::ReadAllText($manifestPath, [Text.Encoding]::UTF8) | ConvertFrom-Json
if ($manifest.version -ne 1) { throw 'Unsupported cutover manifest version.' }
$taskMode = if ($TaskXmlDir) { 'file' } elseif ($manifest.taskXmlDir) { 'file' } else { 'scheduled-task' }
if (-not $TaskXmlDir -and $manifest.taskXmlDir) { $TaskXmlDir = [string]$manifest.taskXmlDir }
$RustTaskNames = @('LocalMessageHub-RustLive','LocalMessageHubHttpMcp')
$LegacyTaskNames = @('LocalMessageHub-CodexWeChat','LocalMessageHub-CodexWeChatVenv','LocalMessageHub-Watchdog')
$sw = [Diagnostics.Stopwatch]::StartNew()
$actions = New-Object System.Collections.Generic.List[string]

foreach ($entry in @($manifest.files)) {
    if ($entry.existed) {
        if (-not $entry.backupPath) { throw "Manifest entry has no backup path: $($entry.originalPath)" }
        if (-not (Test-Path -LiteralPath $entry.backupPath)) { throw "Backup file missing: $($entry.backupPath)" }
        if ((Get-Sha256Hex $entry.backupPath) -ne $entry.sha256) {
            throw "Backup checksum mismatch for $($entry.backupPath)"
        }
        if ($Apply) {
            Restore-ExactFile $entry.backupPath $entry.originalPath $entry.sha256
            if ($entry.kind -eq 'grant-token') {
                & icacls.exe $entry.originalPath /inheritance:r /grant:r "$($env:USERNAME):(R,W)" *> $null
            }
        }
        $actions.Add(('restore:' + $entry.kind + ':' + $entry.originalPath))
    } else {
        if ($Apply -and (Test-Path -LiteralPath $entry.originalPath)) {
            [IO.File]::Delete($entry.originalPath)
        }
        $actions.Add(('remove-created:' + $entry.kind + ':' + $entry.originalPath))
    }
}

foreach ($task in @($manifest.tasks)) {
    if ($task.existed) {
        if (-not $task.backupPath -or -not (Test-Path -LiteralPath $task.backupPath)) {
            throw "Task backup missing for $($task.taskName)"
        }
        if ((Get-Sha256Hex $task.backupPath) -ne $task.sha256) {
            throw "Task backup checksum mismatch for $($task.taskName)"
        }
        if ($Apply) {
            if ($taskMode -eq 'file') {
                $destination = if ($TaskXmlDir) { Join-Path $TaskXmlDir ($task.taskName + '.xml') } else { $task.originalPath }
                Restore-ExactFile $task.backupPath $destination $task.sha256
            } else {
                $xml = [IO.File]::ReadAllText($task.backupPath, [Text.Encoding]::UTF8)
                Register-ScheduledTask -TaskName $task.taskName -Xml $xml -Force | Out-Null
            }
        }
        $actions.Add(('restore-task:' + $task.taskName))
    } elseif ($Apply) {
        if ($taskMode -eq 'file') {
            $destination = if ($TaskXmlDir) { Join-Path $TaskXmlDir ($task.taskName + '.xml') } else { $task.originalPath }
            if (Test-Path -LiteralPath $destination) { [IO.File]::Delete($destination) }
        } else {
            try { Unregister-ScheduledTask -TaskName $task.taskName -Confirm:$false -ErrorAction Stop } catch {}
        }
        $actions.Add(('remove-created-task:' + $task.taskName))
    }
}

if ($Apply) {
    if ($taskMode -eq 'file') {
        $actions.Add('task-service-control:simulated-file-backed')
    } else {
        foreach ($name in $RustTaskNames) {
            try { Stop-ScheduledTask -TaskName $name -ErrorAction Stop } catch {}
        }
        if ($manifest.rustRoot) {
            Get-CimInstance Win32_Process | Where-Object {
                $_.ProcessId -ne $PID -and $_.Name -eq 'local-message-hub-rs.exe' -and
                $_.CommandLine -and $_.CommandLine -like ('*' + $manifest.rustRoot + '*')
            } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
        }
        if ($manifest.legacyRoot) {
            $legacyState = Join-Path $manifest.legacyRoot '.local\server.json'
            if (Test-Path -LiteralPath $legacyState) {
                [IO.File]::Delete($legacyState)
                $actions.Add('remove-legacy-runtime-state:server.json')
            }
        }
        try { Start-ScheduledTask -TaskName 'LocalMessageHub-Watchdog' -ErrorAction Stop } catch {}
        $actions.Add('legacy-watchdog:started')
    }
}

$sw.Stop()
$elapsed = [Math]::Round($sw.Elapsed.TotalSeconds, 3)
[ordered]@{
    mode = if ($DryRun) { 'rollback-dry-run' } else { 'rollback-applied' }
    backup_dir = $BackupDir
    task_mode = $taskMode
    restored_files = @($actions | Where-Object { $_ -like 'restore:*' -or $_ -like 'restore-task:*' })
    removed_created_files = @($actions | Where-Object { $_ -like 'remove-created:*' -or $_ -like 'remove-created-task:*' })
    actions = @($actions)
    archives_deleted = $false
    archives_touched = $false
    elapsed_seconds = $elapsed
    within_one_minute = ($elapsed -lt 60)
    changed = [bool]$Apply
} | ConvertTo-Json -Depth 10
if ($elapsed -ge 60) { throw "Rollback exceeded one minute ($elapsed seconds)." }
