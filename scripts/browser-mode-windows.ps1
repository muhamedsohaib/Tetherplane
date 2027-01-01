param(
    [Parameter(Mandatory = $true)]
    [ValidateSet("isolated", "authenticated")]
    [string]$Mode,
    [string]$InstallPrefix = (Join-Path $env:LOCALAPPDATA "Programs\Tetherplane"),
    [string]$StateDir,
    [string]$TaskStorePath,
    [string]$RunRegistryPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run",
    [string]$StartupDir
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$install = [IO.Path]::GetFullPath($InstallPrefix)
$argsPath = Join-Path $install "config\agent-args.json"
$tetherd = Join-Path $install "bin\tetherd.exe"
$ccScript = Join-Path $install "launch\tetherplane-connection-control.ps1"
$lifecycleModule = Join-Path $install "launch\Tetherplane.Lifecycle.psm1"
if (-not (Test-Path -LiteralPath $lifecycleModule -PathType Leaf)) {
    $lifecycleModule = Join-Path (Split-Path -Path $PSScriptRoot -Parent) "packaging\windows\Tetherplane.Lifecycle.psm1"
}
Import-Module $lifecycleModule -Force

$resolvedState = if ($StateDir) { [IO.Path]::GetFullPath($StateDir) } else { Join-Path $env:LOCALAPPDATA "Tetherplane" }
$tokenPath = Join-Path $resolvedState "browser-bridge.token"
$targetPort = if ($Mode -eq "authenticated") { 17657 } else { 17655 }

function Test-LoopbackPort {
    param([int]$Port)

    $client = New-Object System.Net.Sockets.TcpClient
    try {
        $client.Connect("127.0.0.1", $Port)
        return $client.Connected
    }
    catch {
        return $false
    }
    finally {
        $client.Dispose()
    }
}

if (-not (Test-LoopbackPort $targetPort)) {
    throw "Requested browser backend is not ready on loopback port $targetPort."
}

if (-not (Test-Path -LiteralPath $tokenPath -PathType Leaf)) {
    throw "Browser bridge token file is missing."
}

$tokenAcl = Test-TetherplaneDirectoryAcl -Path $tokenPath -Kind "SecretFile"
if (-not $tokenAcl.Valid) {
    throw ("Browser bridge token ACL failed security validation: " + ($tokenAcl.Issues -join "; "))
}

$agentArgs = Get-Content -LiteralPath $argsPath -Raw | ConvertFrom-Json
if (-not ($agentArgs -is [System.Array])) {
    throw "agent-args.json is not a JSON array."
}

$newArgs = New-Object System.Collections.Generic.List[string]
for ($i = 0; $i -lt $agentArgs.Count; $i++) {
    $arg = [string]$agentArgs[$i]
    if ($arg -in @("--browser-bridge", "--browser-bridge-token-file")) {
        $i++
        continue
    }
    $newArgs.Add($arg)
}

$newArgs.Add("--browser-bridge")
$newArgs.Add("127.0.0.1:$targetPort")
$newArgs.Add("--browser-bridge-token-file")
$newArgs.Add($tokenPath)

# Validate candidate arguments before overwriting live agent-args.json
$candidateArgsPath = Join-Path ([IO.Path]::GetTempPath()) ("tp-browser-mode-" + [guid]::NewGuid().ToString("N") + ".json")
try {
    Write-TetherplaneJsonAtomic -Path $candidateArgsPath -Data $newArgs.ToArray() -Depth 4
    $compat = Test-TetherplaneCompatibility -PackageRoot $install -AgentArgumentsFile $candidateArgsPath -StateDir $resolvedState
    if (-not $compat.Valid) {
        throw ("browser mode configuration validation failed: " + ($compat.Errors -join "; "))
    }
    Write-TetherplaneJsonAtomic -Path $argsPath -Data $newArgs.ToArray() -Depth 4
}
finally {
    Remove-Item -LiteralPath $candidateArgsPath -Force -ErrorAction SilentlyContinue
}

if (-not (Test-Path -LiteralPath $ccScript -PathType Leaf)) {
    throw "Connection Control script missing: $ccScript"
}

$ccArgs = @(
    "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass",
    "-File", $ccScript,
    "-Action", "restart",
    "-InstallPrefix", $install,
    "-StateDir", $resolvedState,
    "-RunRegistryPath", $RunRegistryPath,
    "-Json"
)
if ($TaskStorePath) { $ccArgs += @("-TaskStorePath", $TaskStorePath) }
if ($StartupDir) { $ccArgs += @("-StartupDir", $StartupDir) }

$restartOut = & powershell.exe @ccArgs
if ($LASTEXITCODE -ne 0) {
    throw "Connection Control restart failed after switching browser mode"
}
$restartStatus = ($restartOut -join "`n") | ConvertFrom-Json

Write-Output "BROWSER_MODE=$Mode"
Write-Output "BROWSER_RPC_PORT=$targetPort"
Write-Output "AGENT_STATUS=$($restartStatus.status)"
Write-Output "TETHERD_PROCESS_COUNT=$($restartStatus.agent_count)"

if ([int]$restartStatus.agent_count -ne 1 -or -not $restartStatus.lock_alive) {
    throw "Expected exactly one authoritative locked tetherd after browser mode switch."
}

Write-Output "TETHERPLANE_BROWSER_MODE_SWITCH=PASS"
