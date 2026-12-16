[CmdletBinding()]
param(
    [string]$RustRoot = 'C:\Users\Jxcz2\Documents\ChatGPT\local-message-hub-rs',
    [string]$LegacyRoot = '',
    [string]$CodexConfig = (Join-Path $env:USERPROFILE '.codex\config.toml'),
    [string]$MagpieLibrary = (Join-Path $env:USERPROFILE '.config\magpie\library.json'),
    [string]$TaskXmlDir = '',
    [string]$LegacyScriptsDir = '',
    [string]$BackupRoot = '',
    [ValidateSet('All','Magpie','Codex')]
    [string]$Client = 'All',
    [string]$GrantId = 'local.client',
    [switch]$DryRun,
    [switch]$Apply,
    [switch]$SkipCanary,
    [switch]$StopLegacyProcesses
)

$ErrorActionPreference = 'Stop'
if ($DryRun -and $Apply) { throw 'Specify either -DryRun or -Apply, not both.' }
if (-not $DryRun -and -not $Apply) { throw 'Specify -DryRun or -Apply.' }

$ApprovedTools = @(
    'download_attachment','get_annual_report','get_attachment','get_campus_briefing',
    'get_campus_information','get_contact_avatar','get_import_status','get_message',
    'get_message_context','get_moment_media','get_pair_report','get_qq_cache_resource',
    'get_qq_forward_attachment','get_quoted_message_context','get_relationship_achievements',
    'get_relationship_timeline','get_source_status','get_wechat_article_full_text',
    'get_wechat_send_status','get_wechat_source_media','index_messages','list_accounts',
    'list_campus_sources','list_contacts','list_conversations','list_group_chat_profiles',
    'list_group_members','list_imports','list_media','list_messages','list_private_chat_profiles',
    'list_qq_cache_resources','list_qq_forward_attachments','list_recent_messages',
    'list_relationship_footprint','list_sources','list_wechat_source_media',
    'search_campus_information','search_messages','search_moments','send_wechat_message',
    'sync_sources','wait_for_new_messages'
) | Sort-Object -Unique
if ($ApprovedTools.Count -ne 43) { throw "Approved tool list must contain 43 unique names (got $($ApprovedTools.Count))." }

$GrantPermissions = @(
    'conversations.read','messages.read','contacts.read','mcp.sync.run','media.read',
    'mcp.incoming.read','mcp.sources.read','campus.read','imports.read',
    'analytics.annual.read','analytics.pair.read','analytics.relationships',
    'analytics.profiles','send.prepare','send.read','moments.mcp.read'
)
$LegacyTaskNames = @('LocalMessageHub-CodexWeChat','LocalMessageHub-CodexWeChatVenv','LocalMessageHub-Watchdog')
$RustTaskNames = @('LocalMessageHub-RustLive','LocalMessageHubHttpMcp')
$TaskNames = @($LegacyTaskNames + $RustTaskNames)
$LegacyScriptNames = @('start_hub.py','start_hub.bat','START.cmd','START_MCP.cmd')

if (-not $LegacyRoot) {
    $candidate = Get-ChildItem -LiteralPath (Join-Path $env:USERPROFILE 'Documents\ChatGPT') -Directory -ErrorAction SilentlyContinue |
        Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName 'webui') } | Select-Object -First 1
    if (-not $candidate) { throw 'Legacy root with webui directory was not found.' }
    $LegacyRoot = $candidate.FullName
}
if (-not $LegacyScriptsDir) { $LegacyScriptsDir = $LegacyRoot }
if (-not $BackupRoot) {
    $BackupRoot = Join-Path $RustRoot ('.data\backups\cutover-' + (Get-Date -Format 'yyyyMMdd-HHmmss'))
}
$RustRoot = [IO.Path]::GetFullPath($RustRoot)
$LegacyRoot = [IO.Path]::GetFullPath($LegacyRoot)
$BackupRoot = [IO.Path]::GetFullPath($BackupRoot)
$Launcher = Join-Path $PSScriptRoot 'lmh-rs-local-mcp.py'
$RustExe = Join-Path $RustRoot 'target\release\local-message-hub-rs.exe'
$LiveDir = Join-Path $RustRoot '.data\live'
$PluginsPath = Join-Path $RustRoot '.data\plugins.json'
$TokenPath = Join-Path $RustRoot ('.data\' + $GrantId + '.token')
$PythonExe = 'C:\Users\Jxcz2\AppData\Local\Programs\Python\Python312\python.exe'
if (-not (Test-Path -LiteralPath $PythonExe)) {
    $cmd = Get-Command python -ErrorAction SilentlyContinue
    if ($cmd) { $PythonExe = $cmd.Source } else { throw 'Python launcher not found for local MCP.' }
}
foreach ($required in @($RustExe, $PluginsPath, (Join-Path $LiveDir 'native-v1.sqlite3'),
    $CodexConfig, $MagpieLibrary, $Launcher)) {
    if (-not (Test-Path -LiteralPath $required)) { throw "Required cutover file missing: $required" }
}
if ($TaskXmlDir) { $TaskXmlDir = [IO.Path]::GetFullPath($TaskXmlDir) }

function Get-Sha256Hex([string]$Path) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try {
        $stream = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]::ReadWrite)
        try {
            return (($sha.ComputeHash($stream) | ForEach-Object { $_.ToString('x2') }) -join '')
        } finally { $stream.Dispose() }
    } finally { $sha.Dispose() }
}

function New-GrantToken {
    $bytes = New-Object byte[] 32
    $rng = [Security.Cryptography.RandomNumberGenerator]::Create()
    try { $rng.GetBytes($bytes) } finally { $rng.Dispose() }
    return (($bytes | ForEach-Object { $_.ToString('x2') }) -join '')
}

function Quote-Toml([string]$Value) {
    return '"' + ($Value -replace '\\','/').Replace('"','\"') + '"'
}

function Quote-ProcessArg([string]$Value) {
    if ($Value -match '[\s"]') { return '"' + $Value.Replace('"','\"') + '"' }
    return $Value
}

function Write-Utf8Atomic([string]$Path, [string]$Text) {
    $directory = Split-Path -Parent $Path
    if (-not (Test-Path -LiteralPath $directory)) {
        [void][IO.Directory]::CreateDirectory($directory)
    }
    $temporary = $Path + '.cutover-' + [Guid]::NewGuid().ToString('N') + '.tmp'
    [IO.File]::WriteAllText($temporary, $Text, (New-Object Text.UTF8Encoding($false)))
    if (Test-Path -LiteralPath $Path) {
        $previous = $Path + '.previous-' + [Guid]::NewGuid().ToString('N') + '.tmp'
        [IO.File]::Replace($temporary, $Path, $previous)
        if (Test-Path -LiteralPath $previous) { [IO.File]::Delete($previous) }
    } else {
        [IO.File]::Move($temporary, $Path)
    }
}

function Backup-OneFile([string]$Path, [string]$Kind, [string]$BackupName) {
    $entry = [ordered]@{
        kind = $Kind
        originalPath = $Path
        backupPath = $null
        existed = $false
        sha256 = $null
        bytes = $null
    }
    if (Test-Path -LiteralPath $Path) {
        $entry.existed = $true
        $entry.sha256 = Get-Sha256Hex $Path
        $entry.bytes = (Get-Item -LiteralPath $Path).Length
        if ($Apply) {
            $relative = Join-Path 'files' $BackupName
            $destination = Join-Path $BackupRoot $relative
            $parent = Split-Path -Parent $destination
            if (-not (Test-Path -LiteralPath $parent)) { [void][IO.Directory]::CreateDirectory($parent) }
            [IO.File]::Copy($Path, $destination, $true)
            if ((Get-Sha256Hex $destination) -ne $entry.sha256) {
                throw "Backup verification failed for $Path"
            }
            $entry.backupPath = $destination
        }
    }
    return [pscustomobject]$entry
}

function Update-CodexConfigFile {
    $raw = [IO.File]::ReadAllText($CodexConfig, [Text.Encoding]::UTF8)
    $newline = if ($raw.Contains("`r`n")) { "`r`n" } else { "`n" }
    $block = @(
        '[mcp_servers.local-message-hub]'
        'command = ' + (Quote-Toml $PythonExe)
        'args = [' + ((@($Launcher,'--root',$RustRoot,'--grant-id',$GrantId) | ForEach-Object { Quote-Toml $_ }) -join ', ') + ']'
        'startup_timeout_sec = 30.0'
    ) -join $newline
    $pattern = '(?ms)^\[mcp_servers\.local-message-hub\][ \t]*\r?\n.*?(?=^\[|\z)'
    if ([regex]::IsMatch($raw, $pattern)) {
        $updated = [regex]::Replace($raw, $pattern, ($block + $newline), 1)
    } else {
        $separator = if ($raw.EndsWith("`n")) { $newline } else { $newline + $newline }
        $updated = $raw + $separator + $block + $newline
    }
    Write-Utf8Atomic $CodexConfig $updated
}

function Update-MagpieLibraryFile {
    $raw = [IO.File]::ReadAllText($MagpieLibrary, [Text.Encoding]::UTF8)
    $library = $raw | ConvertFrom-Json
    $entry = @($library.mcp | Where-Object { $_.name -eq 'local-message-hub' }) | Select-Object -First 1
    if (-not $entry) { throw 'Magpie library has no local-message-hub connector.' }
    $entry.transport = 'stdio'
    $entry.command = $PythonExe
    $entry.args = @($Launcher, '--root', $RustRoot, '--grant-id', $GrantId)
    $entry.env = [pscustomobject]@{}
    if ($entry.PSObject.Properties.Name -contains 'url') {
        $entry.PSObject.Properties.Remove('url')
    }
    $updated = $library | ConvertTo-Json -Depth 30
    Write-Utf8Atomic $MagpieLibrary ($updated + "`n")
}

function Update-RustGrant {
    $raw = [IO.File]::ReadAllText($PluginsPath, [Text.Encoding]::UTF8)
    $plugins = $raw | ConvertFrom-Json
    if (-not $plugins.grants) { throw 'Rust plugins.json has no grants array.' }
    $grant = @($plugins.grants | Where-Object { $_.id -eq $GrantId }) | Select-Object -First 1
    $token = $null
    if (Test-Path -LiteralPath $TokenPath) {
        $token = ([IO.File]::ReadAllText($TokenPath, [Text.Encoding]::ASCII)).Trim()
    }
    $tokenHash = if ($token -and $token.Length -ge 16) {
        $sha = [Security.Cryptography.SHA256]::Create()
        try { (($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($token)) | ForEach-Object { $_.ToString('x2') }) -join '') }
        finally { $sha.Dispose() }
    } else { $null }
    if (-not $grant -or -not $tokenHash -or $grant.token_sha256 -ne $tokenHash) {
        $token = New-GrantToken
        $sha = [Security.Cryptography.SHA256]::Create()
        try { $tokenHash = (($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($token)) | ForEach-Object { $_.ToString('x2') }) -join '') }
        finally { $sha.Dispose() }
        if ($grant) {
            $grant.kind = 'tool'
            $grant.token_sha256 = $tokenHash
            $grant.permissions = @($GrantPermissions)
            if ($grant.PSObject.Properties.Name -contains 'account_scope') {
                $grant.PSObject.Properties.Remove('account_scope')
            }
        } else {
            $newGrant = [pscustomobject][ordered]@{
                id = $GrantId
                kind = 'tool'
                token_sha256 = $tokenHash
                permissions = @($GrantPermissions)
            }
            $plugins.grants = @($plugins.grants) + $newGrant
        }
        Write-Utf8Atomic $PluginsPath (($plugins | ConvertTo-Json -Depth 30) + "`n")
        if ($Apply) {
            Write-Utf8Atomic $TokenPath $token
            & icacls.exe $TokenPath /inheritance:r /grant:r "$($env:USERNAME):(R,W)" *> $null
        }
    } elseif (@($grant.permissions) -join ',' -ne (@($GrantPermissions) -join ',')) {
        $grant.kind = 'tool'
        $grant.permissions = @($GrantPermissions)
        Write-Utf8Atomic $PluginsPath (($plugins | ConvertTo-Json -Depth 30) + "`n")
    }
    return [pscustomobject]@{
        grant_id = $GrantId
        token_file = $TokenPath
        token_sha256 = $tokenHash
        permissions = @($GrantPermissions)
    }
}

function Invoke-LauncherCanary {
    $psi = New-Object Diagnostics.ProcessStartInfo
    $psi.FileName = $PythonExe
    $psi.Arguments = (@($Launcher, '--root', $RustRoot, '--grant-id', $GrantId) |
        ForEach-Object { Quote-ProcessArg $_ }) -join ' '
    $psi.UseShellExecute = $false
    $psi.RedirectStandardInput = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.StandardOutputEncoding = [Text.Encoding]::UTF8
    $psi.StandardErrorEncoding = [Text.Encoding]::UTF8
    $process = [Diagnostics.Process]::Start($psi)
    $requests = @(
        @{jsonrpc='2.0';id=1;method='initialize';params=@{protocolVersion='2025-11-25';capabilities=@{};clientInfo=@{name='cutover-canary';version='1'}}},
        @{jsonrpc='2.0';method='notifications/initialized'},
        @{jsonrpc='2.0';id=2;method='tools/list';params=@{}},
        @{jsonrpc='2.0';id=3;method='tools/call';params=@{name='list_accounts';arguments=@{platform='all';limit=5}}}
    )
    foreach ($request in $requests) {
        $process.StandardInput.WriteLine(($request | ConvertTo-Json -Compress -Depth 10))
    }
    $process.StandardInput.Close()
    $stdout = $process.StandardOutput.ReadToEnd()
    $stderr = $process.StandardError.ReadToEnd()
    if (-not $process.WaitForExit(30000)) {
        try { $process.Kill() } catch {}
        throw 'Rust MCP canary timed out.'
    }
    if ($process.ExitCode -ne 0) {
        throw ('Rust MCP canary exited with code ' + $process.ExitCode + ': ' + $stderr.Substring(0, [Math]::Min(300, $stderr.Length)))
    }
    $responses = @($stdout -split "`r?`n" | Where-Object { $_.Trim() } | ForEach-Object { $_ | ConvertFrom-Json })
    $listResponse = $responses | Where-Object { $_.id -eq 2 } | Select-Object -First 1
    if (-not $listResponse -or -not $listResponse.result.tools) { throw 'Canary tools/list response missing.' }
    $names = @($listResponse.result.tools | ForEach-Object { $_.name } | Sort-Object -Unique)
    $expected = @($ApprovedTools | Sort-Object)
    if ($names.Count -ne 43 -or ($names -join "`n") -ne ($expected -join "`n")) {
        $missing = @($expected | Where-Object { $names -notcontains $_ })
        $extra = @($names | Where-Object { $expected -notcontains $_ })
        throw ("Canary tool list mismatch: count=$($names.Count) missing=$($missing -join ',') extra=$($extra -join ',')")
    }
    $callResponse = $responses | Where-Object { $_.id -eq 3 } | Select-Object -First 1
    if (-not $callResponse -or $callResponse.result.isError) { throw 'Canary representative read failed.' }
    return [pscustomobject]@{
        tool_count = $names.Count
        tools_sha256 = (Get-Sha256HexFromText ($names -join "`n"))
        representative_read = 'ok'
    }
}

function Get-Sha256HexFromText([string]$Text) {
    $sha = [Security.Cryptography.SHA256]::Create()
    try { return (($sha.ComputeHash([Text.Encoding]::UTF8.GetBytes($Text)) | ForEach-Object { $_.ToString('x2') }) -join '') }
    finally { $sha.Dispose() }
}

$sw = [Diagnostics.Stopwatch]::StartNew()
$manifestFiles = New-Object System.Collections.Generic.List[object]
$manifestTasks = New-Object System.Collections.Generic.List[object]

# Backups are always enumerated; only -Apply writes them.
$manifestFiles.Add((Backup-OneFile $CodexConfig 'client-config' 'codex-config.toml'))
$manifestFiles.Add((Backup-OneFile $MagpieLibrary 'magpie-library' 'magpie-library.json'))
$manifestFiles.Add((Backup-OneFile $PluginsPath 'rust-plugins' 'rust-plugins.json'))
$manifestFiles.Add((Backup-OneFile $TokenPath 'grant-token' ($GrantId + '.token')))
foreach ($name in $LegacyScriptNames) {
    $path = Join-Path $LegacyScriptsDir $name
    if (Test-Path -LiteralPath $path) {
        $manifestFiles.Add((Backup-OneFile $path 'legacy-script' ('legacy-' + $name)))
    }
}
if ($TaskXmlDir) {
    foreach ($taskName in $TaskNames) {
        $path = Join-Path $TaskXmlDir ($taskName + '.xml')
        $entry = [ordered]@{ kind = 'task-xml-file'; taskName = $taskName; originalPath = $path; backupPath = $null; existed = $false; sha256 = $null }
        if (Test-Path -LiteralPath $path) {
            $entry.existed = $true
            $entry.sha256 = Get-Sha256Hex $path
            if ($Apply) {
                $destination = Join-Path $BackupRoot ('tasks\' + $taskName + '.xml')
                $parent = Split-Path -Parent $destination
                if (-not (Test-Path -LiteralPath $parent)) { [void][IO.Directory]::CreateDirectory($parent) }
                [IO.File]::Copy($path, $destination, $true)
                $entry.backupPath = $destination
            }
        }
        $manifestTasks.Add([pscustomobject]$entry)
    }
} else {
    foreach ($taskName in $TaskNames) {
        $entry = [ordered]@{ kind = 'scheduled-task'; taskName = $taskName; backupPath = $null; existed = $false; sha256 = $null }
        try {
            $xml = Export-ScheduledTask -TaskName $taskName -ErrorAction Stop
            $entry.existed = $true
            $entry.sha256 = Get-Sha256HexFromText $xml
            if ($Apply) {
                $destination = Join-Path $BackupRoot ('tasks\' + $taskName + '.xml')
                $parent = Split-Path -Parent $destination
                if (-not (Test-Path -LiteralPath $parent)) { [void][IO.Directory]::CreateDirectory($parent) }
                [IO.File]::WriteAllText($destination, $xml, (New-Object Text.UTF8Encoding($false)))
                $entry.backupPath = $destination
            }
        } catch {}
        $manifestTasks.Add([pscustomobject]$entry)
    }
}

$plannedClients = switch ($Client) { 'All' { @('Magpie','Codex') } default { @($Client) } }
if ($DryRun) {
    $sw.Stop()
    [ordered]@{
        mode = 'cutover-dry-run'
        clients = $plannedClients
        grant = [ordered]@{ id = $GrantId; token_file = $TokenPath; permissions = $GrantPermissions }
        approved_tool_count = $ApprovedTools.Count
        planned_backup_root = $BackupRoot
        backed_up_files = @($manifestFiles | ForEach-Object { [ordered]@{ kind = $_.kind; path = $_.originalPath; existed = $_.existed; sha256 = $_.sha256 } })
        backed_up_tasks = @($manifestTasks | ForEach-Object { [ordered]@{ task = $_.taskName; existed = $_.existed; sha256 = $_.sha256 } })
        elapsed_seconds = [Math]::Round($sw.Elapsed.TotalSeconds, 3)
        changed = $false
    } | ConvertTo-Json -Depth 12
    exit 0
}

[void][IO.Directory]::CreateDirectory($BackupRoot)
$manifest = @{
    version = 1
    createdAt = (Get-Date).ToString('o')
    rustRoot = $RustRoot
    legacyRoot = $LegacyRoot
    codexConfig = $CodexConfig
    magpieLibrary = $MagpieLibrary
    pluginsPath = $PluginsPath
    tokenPath = $TokenPath
    taskXmlDir = $TaskXmlDir
    files = $manifestFiles.ToArray()
    tasks = $manifestTasks.ToArray()
}
Write-Utf8Atomic (Join-Path $BackupRoot 'manifest.json') ($manifest | ConvertTo-Json -Depth 12)

$grantResult = Update-RustGrant
foreach ($c in $plannedClients) {
    if ($c -eq 'Codex') { Update-CodexConfigFile }
    if ($c -eq 'Magpie') { Update-MagpieLibraryFile }
}

$canary = $null
if (-not $SkipCanary) {
    $canary = Invoke-LauncherCanary
}

$taskAction = 'not-applied'
if (-not $TaskXmlDir) {
    foreach ($taskName in $LegacyTaskNames) {
        try { Disable-ScheduledTask -TaskName $taskName -ErrorAction Stop | Out-Null } catch {}
    }
    Get-CimInstance Win32_Process | Where-Object {
        $_.CommandLine -and $_.ProcessId -ne $PID -and $_.Name -in @('python.exe','pythonw.exe') -and (
            $_.CommandLine -like '*hub.server*' -or $_.CommandLine -like '*start_hub.py*'
        ) -and $_.CommandLine -like ('*' + $LegacyRoot + '*')
    } | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    foreach ($taskName in $RustTaskNames) {
        try { Start-ScheduledTask -TaskName $taskName -ErrorAction Stop } catch {}
    }
    $taskAction = 'applied'
} else {
    $taskAction = 'simulated-file-backed-task-xml'
}
$sw.Stop()
[ordered]@{
    mode = 'cutover-applied'
    clients = $plannedClients
    backup_dir = $BackupRoot
    grant = $grantResult
    canary = $canary
    approved_tool_count = $ApprovedTools.Count
    task_action = $taskAction
    archives_deleted = $false
    elapsed_seconds = [Math]::Round($sw.Elapsed.TotalSeconds, 3)
    changed = $true
} | ConvertTo-Json -Depth 12
