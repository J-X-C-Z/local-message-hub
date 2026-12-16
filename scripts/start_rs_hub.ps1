$ErrorActionPreference = "Stop"
$root = "C:\Users\Jxcz2\Documents\ChatGPT\local-message-hub-rs"
$bin = Join-Path $root "target\release\local-message-hub-rs.exe"
$live = Join-Path $root ".data\live"
$grants = Join-Path $root ".data\plugins.json"
$bridgeScript = Join-Path $root ".data\lmh_rs_http_mcp.py"
$outLog = Join-Path $root ".data\hub-rs.out.log"
$errLog = Join-Path $root ".data\hub-rs.err.log"
$bridgeOutLog = Join-Path $root ".data\http-mcp.stdout.log"
$bridgeErrLog = Join-Path $root ".data\http-mcp.err.log"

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
    }
    if (Test-Path -LiteralPath $qqCfg) {
        $cliArgs += @("--qq-config", (Quote-Arg $qqCfg))
    }
    if (Test-Path -LiteralPath $wecomCfg) {
        $cliArgs += @("--wecom-config", (Quote-Arg $wecomCfg))
    }

    $child = Start-Process -FilePath $bin -ArgumentList $cliArgs -WorkingDirectory $root `
        -WindowStyle Hidden -RedirectStandardOutput $outLog -RedirectStandardError $errLog -PassThru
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
    Start-Process -FilePath $bridgePython -ArgumentList $cliArgs -WorkingDirectory $root `
        -WindowStyle Hidden -RedirectStandardOutput $bridgeOutLog `
        -RedirectStandardError $bridgeErrLog | Out-Null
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
    Ensure-Bridge
} finally {
    $mutex.ReleaseMutex()
    $mutex.Dispose()
}
