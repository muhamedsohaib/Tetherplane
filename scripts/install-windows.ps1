param(
    [Parameter(Mandatory = $true)]
    [string]$PackagePath,
    [string]$InstallPrefix = (Join-Path $env:LOCALAPPDATA "Programs\Tetherplane"),
    [string]$StateDir = (Join-Path $env:LOCALAPPDATA "Tetherplane"),
    [switch]$Force,
    [switch]$IncludeRelay,
    [switch]$InstallScheduledTask,
    [string]$ScheduledTaskName = "Tetherplane Agent",
    [string]$AgentArgumentsFile,
    [string]$ExpectedManifestSha256,
    [switch]$RequireAuthenticode,
    [switch]$RepairAcl,
    [switch]$InstallShortcuts,
    [string[]]$ShortcutPaths = @(),
    [string]$TaskStorePath,
    [string]$RunRegistryPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run",
    [string]$StartupDir,
    [string]$DeviceId,
    [string]$UpdateTrustIssuer = "tetherplane-owner",
    [string]$UpdateTrustHmacKeyBase64,
    [switch]$StartAgent
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$package = (Resolve-Path -LiteralPath $PackagePath).Path
$install = [IO.Path]::GetFullPath($InstallPrefix)
$state = [IO.Path]::GetFullPath($StateDir)

$lifecycleModule = Join-Path $package "launch\Tetherplane.Lifecycle.psm1"
if (-not (Test-Path -LiteralPath $lifecycleModule -PathType Leaf)) {
    $lifecycleModule = Join-Path (Split-Path -Path $PSScriptRoot -Parent) "packaging\windows\Tetherplane.Lifecycle.psm1"
}
if (-not (Test-Path -LiteralPath $lifecycleModule -PathType Leaf)) {
    throw "Tetherplane.Lifecycle.psm1 missing from package: $package"
}
Import-Module $lifecycleModule -Force

if ((Test-Path -LiteralPath $install) -and -not $Force) {
    throw "install prefix already exists: $install (pass -Force to replace existing binaries while preserving config/ and state)"
}

if ($InstallScheduledTask -and -not $AgentArgumentsFile) {
    throw "-InstallScheduledTask requires -AgentArgumentsFile"
}

# --- Phase 1: Complete pre-interruption validation BEFORE stopping or deleting any live agent ---
$integrity = Test-TetherplanePackageIntegrity `
    -PackageRoot $package `
    -ExpectedManifestSha256 $ExpectedManifestSha256 `
    -RequireAuthenticode:$RequireAuthenticode
if (-not $integrity.Valid) {
    throw ("package integrity validation failed before install: " + ($integrity.Errors -join "; "))
}

$resolvedArgsPath = if ($AgentArgumentsFile) { (Resolve-Path -LiteralPath $AgentArgumentsFile).Path } else { $null }
$compat = Test-TetherplaneCompatibility `
    -PackageRoot $package `
    -Manifest $integrity.Manifest `
    -AgentArgumentsFile $resolvedArgsPath `
    -StateDir $state
if (-not $compat.Valid) {
    throw ("compatibility validation failed before install: " + ($compat.Errors -join "; "))
}

$resolvedDeviceId = $DeviceId
if ($compat.ParsedArgs -and $compat.ParsedArgs.DeviceId) {
    if ($resolvedDeviceId -and $resolvedDeviceId -ne $compat.ParsedArgs.DeviceId) {
        throw "configured DeviceId '$resolvedDeviceId' conflicts with agent arguments device_id '$($compat.ParsedArgs.DeviceId)'"
    }
    $resolvedDeviceId = $compat.ParsedArgs.DeviceId
}
if (-not $resolvedDeviceId -and (Test-Path -LiteralPath (Join-Path $state "policy\synchronized-policy.json") -PathType Leaf)) {
    try {
        $pol = Read-TetherplaneJson -Path (Join-Path $state "policy\synchronized-policy.json")
        if ($pol.device_id) { $resolvedDeviceId = [string]$pol.device_id }
    }
    catch {}
}

$stateExistedBefore = Test-Path -LiteralPath $state
$stateCreatedByInstaller = -not $stateExistedBefore
if ($stateExistedBefore) {
    $preStateAcl = Test-TetherplaneDirectoryAcl -Path $state -Kind "StateDir"
    if (-not $preStateAcl.Valid) {
        if ($RepairAcl) {
            Protect-TetherplanePrivatePath -Path $state -IsDirectory
        }
        else {
            throw ("existing StateDir ACL failed validation (pass -RepairAcl to tighten): " + ($preStateAcl.Issues -join "; "))
        }
    }
}

# --- Phase 2: Stage clean payload before modifying target prefix ---
$installParent = Split-Path -Path $install -Parent
if ($installParent -and -not (Test-Path -LiteralPath $installParent)) {
    $null = [IO.Directory]::CreateDirectory($installParent)
}
$stageDir = Join-Path $installParent (".tp-install-stage-" + [guid]::NewGuid().ToString("N"))

try {
    $null = [IO.Directory]::CreateDirectory($stageDir)
    foreach ($sub in @("bin", "adapters", "protocol", "launch")) {
        $src = Join-Path $package $sub
        if (Test-Path -LiteralPath $src -PathType Container) {
            Copy-TetherplaneTreeClean -SourceDir $src -DestinationDir (Join-Path $stageDir $sub)
        }
    }
    if ($IncludeRelay -and (Test-Path -LiteralPath (Join-Path $package "relay") -PathType Container)) {
        Copy-TetherplaneTreeClean -SourceDir (Join-Path $package "relay") -DestinationDir (Join-Path $stageDir "relay")
    }
    foreach ($file in @("manifest.json", "SHA256SUMS.txt", "README.md", "SECURITY.md", "CONTRIBUTING.md", "LICENSE-MIT", "LICENSE-APACHE", "install-windows.ps1", "update-windows.ps1", "install-model-worker-windows.ps1", "uninstall-windows.ps1")) {
        $src = Join-Path $package $file
        if (Test-Path -LiteralPath $src -PathType Leaf) {
            [IO.File]::Copy($src, (Join-Path $stageDir $file), $true)
        }
    }

    # --- Phase 3: Stop running agents only after staging & validation succeeded ---
    if (Test-Path -LiteralPath $install) {
        Stop-TetherplaneAuthoritativeAgent `
            -InstallPrefix $install `
            -StateDir $state `
            -ScheduledTaskName $ScheduledTaskName `
            -TaskStorePath $TaskStorePath `
            -DeviceId $resolvedDeviceId `
            -IncludeCompeting `
            -WaitSeconds 12
    }

    # Preserve existing config if reinstalling with -Force
    $existingHistory = $null
    $oldHistoryPath = Join-Path $install "config\update-history.jsonl"
    if (Test-Path -LiteralPath $oldHistoryPath -PathType Leaf) {
        $existingHistory = Get-Content -LiteralPath $oldHistoryPath -Raw
    }

    if (Test-Path -LiteralPath $install) {
        foreach ($sub in @("bin", "adapters", "protocol", "launch", "relay")) {
            $dst = Join-Path $install $sub
            if (Test-Path -LiteralPath $dst) {
                Remove-Item -LiteralPath $dst -Recurse -Force
            }
        }
    }
    else {
        $null = [IO.Directory]::CreateDirectory($install)
    }

    # Copy from staging cleanly (never preserving staging/%TEMP% ACLs)
    foreach ($sub in @("bin", "adapters", "protocol", "launch", "relay")) {
        $src = Join-Path $stageDir $sub
        if (Test-Path -LiteralPath $src -PathType Container) {
            Copy-TetherplaneTreeClean -SourceDir $src -DestinationDir (Join-Path $install $sub)
        }
    }
    foreach ($file in @("manifest.json", "SHA256SUMS.txt", "README.md", "SECURITY.md", "CONTRIBUTING.md", "LICENSE-MIT", "LICENSE-APACHE", "install-windows.ps1", "update-windows.ps1", "install-model-worker-windows.ps1", "uninstall-windows.ps1")) {
        $src = Join-Path $stageDir $file
        if (Test-Path -LiteralPath $src -PathType Leaf) {
            [IO.File]::Copy($src, (Join-Path $install $file), $true)
        }
    }
}
finally {
    if (Test-Path -LiteralPath $stageDir) {
        Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}

$configDir = Join-Path $install "config"
New-Item -ItemType Directory -Force -Path $configDir | Out-Null
New-Item -ItemType Directory -Force -Path $state,(Join-Path $state "logs"),(Join-Path $state "policy") | Out-Null

# Enforce clean inherited DACL on InstallPrefix and strict private DACL on StateDir
Repair-TetherplaneInstallAcl -InstallPrefix $install
if ($stateCreatedByInstaller -or $RepairAcl) {
    Protect-TetherplanePrivatePath -Path $state -IsDirectory -Recursive:$stateCreatedByInstaller
}

$agentArgsDestination = Join-Path $configDir "agent-args.json"
if ($resolvedArgsPath) {
    Write-TetherplaneUtf8NoBom -Path $agentArgsDestination -Content (Get-Content -LiteralPath $resolvedArgsPath -Raw)
}

$effectiveStartupDir = if ($StartupDir) { $StartupDir } else { [Environment]::GetFolderPath("Startup") }
$effectiveShortcuts = New-Object System.Collections.Generic.List[string]
if ($InstallShortcuts) {
    $candidates = if ($ShortcutPaths -and @($ShortcutPaths).Count -gt 0) {
        @($ShortcutPaths | ForEach-Object { $_ -split ',' })
    }
    else {
        @((Join-Path ([Environment]::GetFolderPath("DesktopDirectory")) "Tetherplane Connection Control.lnk"))
    }
    foreach ($sc in $candidates) {
        if ($sc -and $sc.Trim()) { $effectiveShortcuts.Add([IO.Path]::GetFullPath($sc.Trim())) }
    }
    if ($effectiveShortcuts.Count -gt 0) {
        Repair-TetherplaneShortcuts -ShortcutPaths @($effectiveShortcuts.ToArray()) -InstallPrefix $install -Action "ui"
    }
}

$receipt = [ordered]@{
    install_prefix = $install
    state_dir = $state
    state_created_by_installer = $stateCreatedByInstaller
    scheduled_task = $(if ($InstallScheduledTask) { $ScheduledTaskName } else { $null })
    include_relay = [bool]$IncludeRelay
    device_id = $resolvedDeviceId
    package_version = [string]$integrity.Manifest.version
    package_commit = [string]$integrity.Manifest.source_commit
    package_manifest_sha256 = $integrity.ManifestSha256
    shortcut_paths = @($effectiveShortcuts.ToArray())
    installed_at_utc = [DateTime]::UtcNow.ToString("o")
}
Write-TetherplaneJsonAtomic -Path (Join-Path $configDir "install.json") -Data $receipt -Depth 6

$trustPath = Join-Path $configDir "update-trust.json"
if (-not (Test-Path -LiteralPath $trustPath -PathType Leaf)) {
    if($UpdateTrustHmacKeyBase64){ throw "HMAC trust provisioning removed - use provision-update-trust.ps1 to provision RSA public key" }
    # PS5.1 compatible random: use RNGCryptoServiceProvider
    $kp = New-TetherplaneRsaKeyPair -KeySize 2048
    $trustData = [ordered]@{ trusted_issuers = [ordered]@{} }
    $trustData.trusted_issuers[$UpdateTrustIssuer] = [ordered]@{ algorithm = "rsa-pkcs1-sha256"; modulus_base64 = $kp.ModulusB64; exponent_base64 = $kp.ExponentB64 }
    Write-TetherplaneJsonAtomic -Path $trustPath -Data $trustData -Depth 6
    Protect-TetherplanePrivatePath -Path $trustPath
    # Private key is NOT stored on device - emit to provisioning log only for isolated test lab; operator must archive securely
    $privLog = Join-Path $configDir "update-trust-private.log"
    Write-Warning "Generated ephemeral RSA keypair for isolated provisioning. Private key archived to $privLog - move to offline vault and delete from device in production."
    [IO.File]::WriteAllText($privLog, $kp.PrivateXml, [Text.Encoding]::UTF8)
    Protect-TetherplanePrivatePath -Path $privLog
}

$txStatePath = Join-Path $configDir "update-state.json"
if (-not (Test-Path -LiteralPath $txStatePath -PathType Leaf)) {
    Write-TetherplaneJsonAtomic -Path $txStatePath -Data ([ordered]@{
        tx_id = "initial-install"
        state = "idle"
        active_version = [string]$integrity.Manifest.version
        active_manifest_sha256 = $integrity.ManifestSha256
        updated_at_utc = [DateTime]::UtcNow.ToString("o")
    }) -Depth 4
}

if ($InstallScheduledTask) {
    if (-not (Test-Path -LiteralPath $agentArgsDestination -PathType Leaf)) {
        throw "scheduled task requested, but agent arguments were not found at $agentArgsDestination"
    }
    # Canonical single logon task; flags include -NoProfile -NonInteractive -WindowStyle Hidden
    $null = Sync-TetherplaneLogonRegistrations `
        -InstallPrefix $install `
        -CanonicalTaskName $ScheduledTaskName `
        -EnsureCanonicalTask `
        -TaskStorePath $TaskStorePath `
        -RunRegistryPath $RunRegistryPath `
        -StartupDir $effectiveStartupDir
}

# --- Phase 4: Post-install independent integrity, ACL, and shortcut verification ---
$postIntegrity = Test-TetherplaneInstalledIntegrity -InstallPrefix $install -IncludeRelay ([bool]$IncludeRelay)
if (-not $postIntegrity.Valid -or -not (Compare-TetherplaneHashHex -Left $postIntegrity.ManifestSha256 -Right $integrity.ManifestSha256)) {
    throw ("post-install integrity check failed: " + ($postIntegrity.Errors -join "; "))
}
$postInstallAcl = Test-TetherplaneDirectoryAcl -Path $install -Kind "InstallPrefix" -Recursive
if (-not $postInstallAcl.Valid) {
    throw ("post-install ACL check failed: " + ($postInstallAcl.Issues -join "; "))
}
if ($stateCreatedByInstaller) {
    $postStateAcl = Test-TetherplaneDirectoryAcl -Path $state -Kind "StateDir"
    if (-not $postStateAcl.Valid) {
        throw ("post-install StateDir ACL check failed: " + ($postStateAcl.Issues -join "; "))
    }
}
foreach ($sc in $effectiveShortcuts) {
    $scVerify = Test-TetherplaneShortcut -ShortcutPath $sc -InstallPrefix $install -Action "ui"
    if (-not $scVerify.Valid) {
        throw ("post-install shortcut verification failed for ${sc}: " + ($scVerify.Issues -join "; "))
    }
}

if ($StartAgent) {
    $ccScript = Join-Path $install "launch\tetherplane-connection-control.ps1"
    $ccArgs = @("-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", $ccScript, "-Action", "start", "-InstallPrefix", $install, "-ScheduledTaskName", $ScheduledTaskName, "-RunRegistryPath", $RunRegistryPath, "-StartupDir", $effectiveStartupDir)
    if ($TaskStorePath) { $ccArgs += @("-TaskStorePath", $TaskStorePath) }
    if ($effectiveShortcuts.Count -gt 0) { $ccArgs += @("-ShortcutPaths", ($effectiveShortcuts -join ",")) }
    & powershell.exe @ccArgs
    if ($LASTEXITCODE -ne 0) {
        throw "Connection Control failed to start newly installed agent"
    }
}

Write-Output "TETHERPLANE_INSTALL_OK $install"
