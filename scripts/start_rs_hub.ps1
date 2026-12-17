$ErrorActionPreference = "Stop"
$root = "C:\Users\Jxcz2\Documents\ChatGPT\local-message-hub-rs"
$bin = Join-Path $root "target\release\local-message-hub-rs.exe"
$live = Join-Path $root ".data\live"
$grants = Join-Path $root ".data\plugins.json"
$bridgeScript = Join-Path $root ".data\lmh_rs_http_mcp.py"
$desktopTokenFile = Join-Path $root ".data\desktop.token"
$bridgeTokenFile = Join-Path $root ".data\mcp-bridge.token"
$embeddingModel = Join-Path $root ".data\models\tencent-ailab-zh-d200-35k.vec"
$indexScript = Join-Path $root "scripts\index-live-messages.py"
$indexLog = Join-Path $root ".data\index-watchdog.log"
$outLog = Join-Path $root ".data\hub-rs.out.log"
$errLog = Join-Path $root ".data\hub-rs.err.log"
$bridgeOutLog = Join-Path $root ".data\http-mcp.stdout.log"
$bridgeErrLog = Join-Path $root ".data\http-mcp.err.log"
$wechatImageKeyFile = Join-Path $root ".data\secrets\wechat-image-key.dpapi"

$legacyCandidates = @(Get-ChildItem -LiteralPath (Join-Path $env:USERPROFILE "Documents\ChatGPT") `
    -Directory | Where-Object { Test-Path -LiteralPath (Join-Path $_.FullName "webui") })
$legacyRoot = $legacyCandidates | Select-Object -First 1 -ExpandProperty FullName
if (-not $legacyRoot) {
    throw "Legacy hub directory with webui was not found"
}
$webui = Join-Path $legacyRoot "webui"
$localData = Join-Path $legacyRoot ".local"
$wechatCfg = Join-Path $localData "wechat.json"
$qqCfg = Join-Path $localData "qq-local.json"
$wecomCfg = Join-Path $legacyRoot "integrations\wecom\.local\wecom.json"
$bridgePython = Join-Path $legacyRoot "integrations\wechat\runtime\venv\Scripts\python.exe"
$bind = if ($env:LMH_RS_BIND) { $env:LMH_RS_BIND } else { "100.123.79.110" }
$bridgePort = if ($env:LMH_RS_PORT) { $env:LMH_RS_PORT } else { "18510" }
$bridgeHealthUrl = "http://${bind}:${bridgePort}/health"

function Quote-Arg([string]$value) {
    return '"' + $value.Replace('"', '\"') + '"'
}

function Get-LiveProcesses {
    return @(Get-CimInstance Win32_Process -Filter "Name='local-message-hub-rs.exe'" `
        -ErrorAction SilentlyContinue | Where-Object {
            $_.CommandLine -and
            $_.CommandLine -match '(?i)(^|\s)serve(\s|$)' -and
            $_.CommandLine -match '(?i)--port\s+"?8766"?(\s|$)'
        })
}

function Test-LiveHealth {
    try {
        $raw = (& curl.exe --noproxy "*" --fail -sS -m 2 "http://127.0.0.1:8766/healthz" `
            2>$null | Out-String).Trim()
        return ($LASTEXITCODE -eq 0 -and $raw -and
            ($raw | ConvertFrom-Json).status -eq "ok")
    } catch {
        return $false
    }
}

function Test-PortOpen([string]$address, [int]$port) {
    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $result = $client.BeginConnect($address, $port, $null, $null)
        if (-not $result.AsyncWaitHandle.WaitOne(300)) {
            return $false
        }
        $client.EndConnect($result)
        return $true
    } catch {
        return $false
    } finally {
        $client.Close()
    }
}

function Wait-PortClosed([string]$address, [int]$port) {
    for ($attempt = 0; $attempt -lt 40; $attempt++) {
        if (-not (Test-PortOpen $address $port)) {
            return
        }
        Start-Sleep -Milliseconds 250
    }
    throw "Port ${address}:${port} did not close"
}

function Sync-LegacyQuietPid {
    if (-not $localData) { return }
    $stateFile = Join-Path $localData "server.json"
    if (-not (Test-Path -LiteralPath $stateFile -PathType Leaf)) { return }
    $processes = @(Get-LiveProcesses)
    if ($processes.Count -ne 1 -or -not (Test-LiveHealth)) { return }
    $livePid = [int]$processes[0].ProcessId
    $tempFile = $null
    $backupFile = $null
    try {
        $state = Get-Content -LiteralPath $stateFile -Raw -Encoding UTF8 | ConvertFrom-Json
        if ([string]$state.url -ne "http://127.0.0.1:8766") { return }
        if ([int]$state.pid -eq $livePid) { return }
        $payload = "{`n  `"pid`": $livePid,`n  `"url`": `"http://127.0.0.1:8766`"`n}`n"
        $tempFile = "$stateFile.$($PID).tmp"
        $backupFile = "$stateFile.$($PID).bak"
        [System.IO.File]::WriteAllText(
            $tempFile, $payload, (New-Object System.Text.UTF8Encoding($false))
        )
        if (Test-Path -LiteralPath $stateFile) {
            [System.IO.File]::Replace($tempFile, $stateFile, $backupFile, $true)
        } else {
            [System.IO.File]::Move($tempFile, $stateFile)
        }
        $tempFile = $null
        if ($backupFile -and (Test-Path -LiteralPath $backupFile)) {
            [System.IO.File]::Delete($backupFile)
        }
    } catch {
        foreach ($leftover in @($tempFile, $backupFile)) {
            if ($leftover -and (Test-Path -LiteralPath $leftover)) {
                try { [System.IO.File]::Delete($leftover) } catch { }
            }
        }
    }
}

function Ensure-Live {
    $processes = @(Get-LiveProcesses)
    if ($processes.Count -eq 1 -and (Test-LiveHealth)) {
        return
    }

    foreach ($process in $processes) {
        Stop-Process -Id $process.ProcessId -Force -ErrorAction SilentlyContinue
        Wait-Process -Id $process.ProcessId -Timeout 5 -ErrorAction SilentlyContinue
    }
    if ($processes.Count -gt 0) {
        Wait-PortClosed "127.0.0.1" 8766
    }
    if (-not (Test-Path -LiteralPath $bin)) {
        throw "Rust hub binary not found: $bin"
    }

    $cliArgs = @(
        "serve",
        "--live", (Quote-Arg $live),
        "--grants", (Quote-Arg $grants),
        "--port", "8766",
        "--webui-dir", (Quote-Arg $webui)
    )
    if (Test-Path -LiteralPath $wechatCfg) {
        $cliArgs += @("--wechat-config", (Quote-Arg $wechatCfg))
        $cliArgs += @("--moments-config", (Quote-Arg $wechatCfg))
    }
    if (Test-Path -LiteralPath $qqCfg) {
        $cliArgs += @("--qq-config", (Quote-Arg $qqCfg))
    }
    if (Test-Path -LiteralPath $wecomCfg) {
        $cliArgs += @("--wecom-config", (Quote-Arg $wecomCfg))
    }
    foreach ($emailCandidate in @(
        (Join-Path $root ".data\email-sync.dpapi"),
        (Join-Path $root ".data\email-sync.json")
    )) {
        if (Test-Path -LiteralPath $emailCandidate) {
            $cliArgs += @("--email-config", (Quote-Arg $emailCandidate))
            break
        }
    }

    $previousKey = $env:LMH_WECHAT_IMAGE_KEY
    $injected = $false
    try {
        if (-not $previousKey) {
            $material = Get-WechatImageKey
            if ($material) {
                $env:LMH_WECHAT_IMAGE_KEY = $material.Key
                $env:LMH_WECHAT_IMAGE_XOR = [string]$material.Xor
                $injected = $true
            }
        }
        $child = Start-Process -FilePath $bin -ArgumentList $cliArgs -WorkingDirectory $root `
            -WindowStyle Hidden -RedirectStandardOutput $outLog -RedirectStandardError $errLog -PassThru
    } finally {
        if ($injected) {
            Remove-Item Env:LMH_WECHAT_IMAGE_KEY -ErrorAction SilentlyContinue
            Remove-Item Env:LMH_WECHAT_IMAGE_XOR -ErrorAction SilentlyContinue
        }
    }
    try { $child.PriorityClass = [System.Diagnostics.ProcessPriorityClass]::Normal } catch {}
    for ($attempt = 0; $attempt -lt 40; $attempt++) {
        if (Test-LiveHealth) {
            return
        }
        Start-Sleep -Milliseconds 500
    }
    Stop-Process -Id $child.Id -Force -ErrorAction SilentlyContinue
    throw "Rust hub did not become healthy on port 8766"
}

function Get-BridgeProcesses {
    return @(Get-CimInstance Win32_Process -Filter "Name='python.exe'" `
        -ErrorAction SilentlyContinue | Where-Object {
            $_.CommandLine -and
            $_.CommandLine.IndexOf($bridgeScript, [System.StringComparison]::OrdinalIgnoreCase) -ge 0
        })
}

function Test-BridgeHealth {
    try {
        $raw = (& curl.exe --noproxy "*" -sS -m 2 $bridgeHealthUrl 2>$null | Out-String).Trim()
        if ($LASTEXITCODE -ne 0 -or -not $raw) {
            return $false
        }
        $body = $raw | ConvertFrom-Json
        return ($body.status -eq "ok" -and $body.transport -eq "http-mcp")
    } catch {
        return $false
    }
}

function Get-WechatImageKey {
    Add-Type -AssemblyName System.Security -ErrorAction SilentlyContinue
    $candidates = @()
    if (Test-Path -LiteralPath $wechatImageKeyFile) {
        $candidates += $wechatImageKeyFile
    }
    $account = $null
    if (Test-Path -LiteralPath $wechatCfg) {
        try {
            $account = [string]((Get-Content -LiteralPath $wechatCfg -Raw | ConvertFrom-Json).account)
        } catch {
            $account = $null
        }
    }
    if ($account) {
        $wxidAccount = $account -replace '_\w{4}$', ''
        $sha = [System.Security.Cryptography.SHA256]::Create()
        try {
            $digests = @(
                ([System.BitConverter]::ToString($sha.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($account))) -replace '-', '').ToLowerInvariant(),
                ([System.BitConverter]::ToString($sha.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($wxidAccount))) -replace '-', '').ToLowerInvariant()
            ) | Select-Object -Unique
        } finally {
            $sha.Dispose()
        }
        foreach ($digest in $digests) {
            foreach ($candidate in @(
                (Join-Path $root ".data\image_keys\$digest.dpapi"),
                (Join-Path $legacyRoot ".local\integrations\wechat\cache\image_keys\$digest.dpapi")
            )) {
                if (Test-Path -LiteralPath $candidate) { $candidates += $candidate }
            }
        }
    }
    $acceptedAccounts = @()
    if ($account) {
        $acceptedAccounts += $account
        $acceptedAccounts += ($account -replace '_\w{4}$', '')
    }
    $existingCandidates = @($candidates | Where-Object { Test-Path -LiteralPath $_ })
    if ($existingCandidates.Count -eq 0 -and $account) {
        $extractScript = Join-Path $root "scripts\extract-wechat-image-key.py"
        if ((Test-Path -LiteralPath $extractScript) -and (Test-Path -LiteralPath $bridgePython)) {
            try {
                & $bridgePython -u $extractScript --account $account --rust-root $root 2>$null | Out-Null
            } catch { }
            if (Test-Path -LiteralPath $wechatImageKeyFile) {
                $candidates = @($wechatImageKeyFile) + $candidates
            }
        }
    }
    foreach ($candidate in $candidates) {
        try {
            $bytes = [System.Security.Cryptography.ProtectedData]::Unprotect(
                [System.IO.File]::ReadAllBytes($candidate),
                $null,
                [System.Security.Cryptography.DataProtectionScope]::CurrentUser
            )
            $text = [System.Text.Encoding]::UTF8.GetString($bytes)
            try {
                $value = $text | ConvertFrom-Json
                if ($value.key -and ((-not $value.account_id) -or (-not $account) -or ($acceptedAccounts -contains [string]$value.account_id))) {
                    $key = [string]$value.key
                    if ($key.Length -eq 16 -and $key -match '^[\x20-\x7E]{16}$') {
                        $xor = 0x88
                        if ($null -ne $value.xor) {
                            try { $xor = [int]$value.xor } catch { $xor = 0x88 }
                            if ($xor -lt 0 -or $xor -gt 255) { $xor = 0x88 }
                        }
                        return [pscustomobject]@{ Key = $key; Xor = $xor }
                    }
                }
            } catch {
                $key = [string]$text
                if ($bytes.Length -eq 16 -and $key.Length -eq 16 -and $key -match '^[\x20-\x7E]{16}$') {
                    return [pscustomobject]@{ Key = $key; Xor = 0x88 }
                }
            }
        } catch {
            continue
        }
    }
    return $null
}

function Ensure-Bridge {
    if (Test-BridgeHealth) {
        return
    }

    $processes = @(Get-BridgeProcesses)
    if ($processes.Count -gt 0) {
        for ($attempt = 0; $attempt -lt 20; $attempt++) {
            if (Test-BridgeHealth) {
                return
            }
            Start-Sleep -Milliseconds 500
        }
        foreach ($process in $processes) {
            Stop-Process -Id $process.ProcessId -Force -ErrorAction SilentlyContinue
            Wait-Process -Id $process.ProcessId -Timeout 5 -ErrorAction SilentlyContinue
        }
        Wait-PortClosed $bind ([int]$bridgePort)
    }
    if (-not (Test-Path -LiteralPath $bridgePython)) {
        throw "Python launcher not found: $bridgePython"
    }
    if (-not (Test-Path -LiteralPath $bridgeScript)) {
        throw "HTTP MCP bridge not found: $bridgeScript"
    }

    $cliArgs = @(
        (Quote-Arg $bridgeScript),
        "--bind", (Quote-Arg $bind),
        "--port", $bridgePort,
        "--public-origin", "https://hub.jxcz.top",
        "--media-ttl", "900"
    )
    $previousKey = $env:LMH_WECHAT_IMAGE_KEY
    $injectedKey = $false
    try {
        if (-not $previousKey) {
            $material = Get-WechatImageKey
            if ($material) {
                $env:LMH_WECHAT_IMAGE_KEY = $material.Key
                $env:LMH_WECHAT_IMAGE_XOR = [string]$material.Xor
                $injectedKey = $true
            }
        }
        $bridge = Start-Process -FilePath $bridgePython -ArgumentList $cliArgs -WorkingDirectory $root `
            -WindowStyle Hidden -RedirectStandardOutput $bridgeOutLog `
            -RedirectStandardError $bridgeErrLog -PassThru
        try { $bridge.PriorityClass = [System.Diagnostics.ProcessPriorityClass]::Normal } catch {}
    } finally {
        if ($injectedKey) {
            Remove-Item Env:LMH_WECHAT_IMAGE_KEY -ErrorAction SilentlyContinue
            Remove-Item Env:LMH_WECHAT_IMAGE_XOR -ErrorAction SilentlyContinue
        }
    }
    for ($attempt = 0; $attempt -lt 40; $attempt++) {
        if (Test-BridgeHealth) {
            return
        }
        Start-Sleep -Milliseconds 500
    }
    foreach ($process in (Get-BridgeProcesses)) {
        Stop-Process -Id $process.ProcessId -Force -ErrorAction SilentlyContinue
    }
    throw "HTTP MCP bridge did not become healthy at $bridgeHealthUrl"
}

function Update-IncrementalIndex {
    if (-not (Test-Path -LiteralPath $desktopTokenFile)) {
        return
    }
    $token = (Get-Content -LiteralPath $desktopTokenFile -Raw).Trim()
    try {
        $raw = (& curl.exe --noproxy "*" --fail -sS -m 20 `
            -H "Authorization: Bearer $token" http://127.0.0.1:8766/api/v1/status `
            2>$null | Out-String).Trim()
    } catch {
        return
    }
    if ($LASTEXITCODE -ne 0 -or -not $raw) {
        return
    }
    $status = $raw | ConvertFrom-Json
    $total = [int64]$status.total_messages
    if ($total -le [int64]$status.fts_indexed_count -and
        $total -le [int64]$status.vector_indexed_count) {
        return
    }

    $indexArgs = @(
        "-B", $indexScript,
        "--exe", $bin,
        "--live", $live,
        "--grants", $grants,
        "--plugin-id", "local.http-bridge",
        "--embedding-model", $embeddingModel,
        "--token-file", $bridgeTokenFile,
        "--batch", "500",
        "--sleep", "0.2",
        "--idle-retries", "3"
    )
    try {
        & $bridgePython @indexArgs *>> $indexLog
    } catch {
        Add-Content -LiteralPath $indexLog `
            -Value ("{0} incremental index retry needed" -f (Get-Date).ToString("s"))
        return
    }
    if ($LASTEXITCODE -ne 0) {
        Add-Content -LiteralPath $indexLog `
            -Value ("{0} incremental index retry needed; exit={1}" -f (Get-Date).ToString("s"), $LASTEXITCODE)
    }
}

$mutex = New-Object System.Threading.Mutex($false, "Local\LocalMessageHub-Rust-Watchdog")
$acquired = $false
try {
    $acquired = $mutex.WaitOne(0)
} catch [System.Threading.AbandonedMutexException] {
    $acquired = $true
}
if (-not $acquired) {
    $mutex.Dispose()
    exit 0
}

try {
    Ensure-Live
    Sync-LegacyQuietPid
    Ensure-Bridge
    Update-IncrementalIndex
} finally {
    $mutex.ReleaseMutex()
    $mutex.Dispose()
}
