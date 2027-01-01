param(
    [string]$PackagePath,
    [string]$InstallPrefix = (Join-Path $env:LOCALAPPDATA "Programs\Tetherplane"),
    [string]$AuthorizationFile,
    [string]$ExpectedManifestSha256,
    [switch]$RequireAuthenticode,
    [switch]$IncludeRelay,
    [string]$TaskStorePath,
    [string]$RunRegistryPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run",
    [string]$StartupDir,
    [switch]$AllowDowngrade,
    [switch]$RecoverInterrupted,
    [switch]$FaultInjectMidSwitch,
    [switch]$FaultInjectPostVerify,
    [int]$MinimumHealthySeconds = 2
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$install = [IO.Path]::GetFullPath($InstallPrefix)
$lifecycleModule = Join-Path $install "launch\Tetherplane.Lifecycle.psm1"
if (-not (Test-Path -LiteralPath $lifecycleModule -PathType Leaf)) {
    $lifecycleModule = Join-Path (Split-Path -Path $PSScriptRoot -Parent) "packaging\windows\Tetherplane.Lifecycle.psm1"
}
if (-not (Test-Path -LiteralPath $lifecycleModule -PathType Leaf)) {
    throw "Tetherplane.Lifecycle.psm1 missing for updater"
}
Import-Module $lifecycleModule -Force

function Compare-TetherplanePackageVersion {
    param(
        [string]$CandidateVersion,
        [string]$CurrentVersion
    )

    function Split-Ver([string]$v) {
        if (-not $v) { return @{ Core = [version]"0.0.0"; Pre = "" } }
        $parts = $v.Trim().Split([char[]]@('-'), 2)
        $core = [version]"0.0.0"
        if (-not [version]::TryParse($parts[0], [ref]$core)) {
            $core = [version]"0.0.0"
        }
        $pre = if (@($parts).Count -gt 1) { $parts[1] } else { "" }
        return @{ Core = $core; Pre = $pre }
    }

    $c = Split-Ver $CandidateVersion
    $cur = Split-Ver $CurrentVersion
    if ($c.Core -gt $cur.Core) { return 1 }
    if ($c.Core -lt $cur.Core) { return -1 }
    if ($c.Pre -eq "" -and $cur.Pre -ne "") { return 1 }
    if ($c.Pre -ne "" -and $cur.Pre -eq "") { return -1 }
    return 0
}

if (-not (Test-Path -LiteralPath $install -PathType Container)) {
    throw "install prefix does not exist: $install"
}

$configDir = Join-Path $install "config"
$receiptPath = Join-Path $configDir "install.json"
$argsFile = Join-Path $configDir "agent-args.json"
$txPath = Join-Path $configDir "update-state.json"
$historyPath = Join-Path $configDir "update-history.jsonl"

$receipt = if (Test-Path -LiteralPath $receiptPath -PathType Leaf) { Read-TetherplaneJson -Path $receiptPath } else { $null }
$parsedArgs = if (Test-Path -LiteralPath $argsFile -PathType Leaf) { Get-TetherplaneParsedAgentArgs -ArgumentsFilePath $argsFile } else { $null }

$stateDir = if ($parsedArgs -and $parsedArgs.StateDir) {
    $parsedArgs.StateDir
}
elseif ($receipt -and ($receipt.PSObject.Properties.Name -contains "state_dir") -and $receipt.state_dir) {
    [string]$receipt.state_dir
}
else {
    Join-Path $env:LOCALAPPDATA "Tetherplane"
}

$deviceId = if ($parsedArgs -and $parsedArgs.DeviceId) {
    $parsedArgs.DeviceId
}
elseif ($receipt -and ($receipt.PSObject.Properties.Name -contains "device_id")) {
    [string]$receipt.device_id
}
else {
    $null
}

$taskName = if ($receipt -and ($receipt.PSObject.Properties.Name -contains "scheduled_task") -and $receipt.scheduled_task) {
    [string]$receipt.scheduled_task
}
else {
    "Tetherplane Agent"
}

$includeRelayEffective = [bool]$IncludeRelay
if (-not $PSBoundParameters.ContainsKey("IncludeRelay") -and $receipt -and ($receipt.PSObject.Properties.Name -contains "include_relay")) {
    $includeRelayEffective = [bool]$receipt.include_relay
}

$effectiveStartupDir = if ($StartupDir) { $StartupDir } else { [Environment]::GetFolderPath("Startup") }
[string[]]$shortcutPaths = @(
    if ($receipt -and ($receipt.PSObject.Properties.Name -contains "shortcut_paths")) {
        foreach ($sp in @($receipt.shortcut_paths)) {
            if ($sp) { [string]$sp }
        }
    }
)

$ccScript = Join-Path $install "launch\tetherplane-connection-control.ps1"

function Invoke-ConnectionControlSubcommand {
    param(
        [Parameter(Mandatory = $true)][string]$CcAction
    )
    $ccArgs = @(
        "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass",
        "-File", $ccScript,
        "-Action", $CcAction,
        "-InstallPrefix", $install,
        "-StateDir", $stateDir,
        "-ScheduledTaskName", $taskName,
        "-RunRegistryPath", $RunRegistryPath,
        "-StartupDir", $effectiveStartupDir,
        "-Json"
    )
    if ($TaskStorePath) { $ccArgs += @("-TaskStorePath", $TaskStorePath) }
    if (@($shortcutPaths).Count -gt 0) { $ccArgs += @("-ShortcutPaths", ($shortcutPaths -join ",")) }

    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $out = & powershell.exe @ccArgs 2>&1
        $exit = $LASTEXITCODE
    }
    finally {
        $ErrorActionPreference = $prevEap
    }
    if ($exit -ne 0) {
        throw ("Connection Control '$CcAction' failed (exit $exit): " + ($out -join " "))
    }
    return (($out -join "`n") | ConvertFrom-Json)
}

# Recover any prior interrupted update first
$priorRecovery = Invoke-TetherplaneInterruptedUpdateRecovery `
    -InstallPrefix $install `
    -StateDir $stateDir `
    -ScheduledTaskName $taskName `
    -TaskStorePath $TaskStorePath

if ($RecoverInterrupted) {
    if ((Test-Path -LiteralPath $argsFile -PathType Leaf) -and (Test-Path -LiteralPath $ccScript -PathType Leaf)) {
        $null = Invoke-ConnectionControlSubcommand -CcAction "start"
    }
    Write-Output ("TETHERPLANE_RECOVERY_OK action=" + $priorRecovery.Action)
    exit 0
}

if (-not $PackagePath) {
    throw "-PackagePath is required unless -RecoverInterrupted is passed"
}
$package = (Resolve-Path -LiteralPath $PackagePath).Path

# --- Phase 1: Independent Update Authorization Verification BEFORE interrupting live agent ---
if (-not $AuthorizationFile) {
    throw "update authorization is required: pass -AuthorizationFile"
}
$authFull = (Resolve-Path -LiteralPath $AuthorizationFile).Path
$auth = Read-TetherplaneJson -Path $authFull
foreach ($reqField in @("schema_version", "authorization_id", "issuer", "device_id", "account_id", "current_manifest_sha256", "target_manifest_sha256", "expected_manifest_sha256", "target_version", "operation_scope", "issued_at_utc", "expires_at_utc")) {
    if (-not ($auth.PSObject.Properties.Name -contains $reqField) -or [string]::IsNullOrWhiteSpace([string]$auth.$reqField)) {
        throw "invalid update authorization: missing required field '$reqField'"
    }
}
if ([int]$auth.schema_version -ne 2) { throw "unsupported update authorization schema_version: $($auth.schema_version) (expected 2)" }
# Binding: account_id must match principal profile if present
if($auth.PSObject.Properties.Name -contains "account_id" -and $parsedArgs -and $parsedArgs.PrincipalProfile -and (Test-Path -LiteralPath $parsedArgs.PrincipalProfile -PathType Leaf)){
    try{ $pp=Read-TetherplaneJson -Path $parsedArgs.PrincipalProfile; if($pp.account_id -and [string]$pp.account_id -ne [string]$auth.account_id){ throw "authorization account_id '$($auth.account_id)' does not match principal profile account_id '$($pp.account_id)'" } } catch { if($_.Exception.Message -like "*does not match*"){ throw } }
}
$trustStore = Get-TetherplaneUpdateTrust -InstallPrefix $install
if (-not $trustStore) { throw "update trust store missing at $install\config\update-trust.json - provision with provision-update-trust.ps1" }
$null = Test-TetherplaneUpdateAuthorizationSignature -Authorization $auth -TrustStore $trustStore
Test-TetherplaneUpdateAuthorizationReplay -AuthorizationId ([string]$auth.authorization_id) -InstallPrefix $install
$nowUtc = [DateTime]::UtcNow
$expiresUtc = [DateTimeOffset]::Parse([string]$auth.expires_at_utc).UtcDateTime
$issuedUtc = [DateTimeOffset]::Parse([string]$auth.issued_at_utc).UtcDateTime
if ($expiresUtc -le $nowUtc) { throw "update authorization '$($auth.authorization_id)' expired at $($auth.expires_at_utc)" }
if ($issuedUtc -gt $nowUtc.AddMinutes(5)) { throw "update authorization '$($auth.authorization_id)' issued_at_utc is too far in the future" }
if ($deviceId -and ([string]$auth.device_id -ne $deviceId)) { throw "update authorization device_id '$($auth.device_id)' does not match installed device '$deviceId'" }
if ([string]$auth.operation_scope -notin @("update","reinstall","rollback")) { throw "invalid operation_scope '$($auth.operation_scope)'" }
if (-not $AllowDowngrade -and $auth.PSObject.Properties.Name -contains "allow_downgrade" -and -not [bool]$auth.allow_downgrade) {
    # honor explicit deny; verifier below still checks version
}
# Current manifest binding
$currentManifestPath = Join-Path $install "manifest.json"
$currentShaForBind = if (Test-Path -LiteralPath $currentManifestPath -PathType Leaf) { Get-TetherplaneFileSha256 -Path $currentManifestPath } else { $null }
if($currentShaForBind -and [string]$auth.current_manifest_sha256 -ne $currentShaForBind){ throw "authorization current_manifest_sha256 '$($auth.current_manifest_sha256)' does not match installed '$currentShaForBind'" }
if([string]$auth.target_manifest_sha256 -ne [string]$auth.expected_manifest_sha256){ throw "target_manifest_sha256 must equal expected_manifest_sha256" }
$pinnedSha = [string]$auth.expected_manifest_sha256
if ($ExpectedManifestSha256 -and -not (Compare-TetherplaneHashHex -Left $ExpectedManifestSha256 -Right $pinnedSha)) { throw "ExpectedManifestSha256 does not match authorization expected_manifest_sha256" }
# Atomic single-use consumption BEFORE any mutation
$txIdEarly = "upd-" + [DateTime]::UtcNow.ToString("yyyyMMddHHmmss") + "-" + [guid]::NewGuid().ToString("N").Substring(0, 8)
$claimPath = Register-TetherplaneAuthorizationConsumption -InstallPrefix $install -Authorization $auth -TxId $txIdEarly
$txId = $txIdEarly

function Complete-ValidationFailure { param([string]$Reason) Complete-TetherplaneAuthorizationConsumption -ClaimPath $claimPath -Outcome "aborted_pre_switch" -Reason "validation_failed: $Reason" }

# --- Phase 2: Complete Candidate Package Integrity, Version, ACL & Compatibility Check ---
try {
$pkgIntegrity = Test-TetherplanePackageIntegrity `
    -PackageRoot $package `
    -ExpectedManifestSha256 $pinnedSha `
    -RequireAuthenticode:$RequireAuthenticode
if (-not $pkgIntegrity.Valid) {
    throw ("candidate package integrity validation failed before update: " + ($pkgIntegrity.Errors -join "; "))
}

if ([string]$pkgIntegrity.Manifest.version -ne [string]$auth.target_version) {
    throw "candidate package version '$($pkgIntegrity.Manifest.version)' does not match authorized target_version '$($auth.target_version)'"
}

$currentManifestPath = Join-Path $install "manifest.json"
$previousManifestSha = if (Test-Path -LiteralPath $currentManifestPath -PathType Leaf) { Get-TetherplaneFileSha256 -Path $currentManifestPath } else { $null }
$currentManifest = if (Test-Path -LiteralPath $currentManifestPath -PathType Leaf) { Read-TetherplaneJson -Path $currentManifestPath } else { $null }
$previousVersion = if ($currentManifest -and $currentManifest.version) { [string]$currentManifest.version } elseif ($receipt -and $receipt.package_version) { [string]$receipt.package_version } else { "0.0.0" }

if (-not $AllowDowngrade) {
    # downgrade must also be explicitly allowed by authorization allow_downgrade=true
    if($auth.PSObject.Properties.Name -contains "allow_downgrade" -and [bool]$auth.allow_downgrade){ }
    else {
        $cmp = Compare-TetherplanePackageVersion -CandidateVersion ([string]$pkgIntegrity.Manifest.version) -CurrentVersion $previousVersion
        if ($cmp -lt 0) { throw "downgrade blocked ($previousVersion -> $($pkgIntegrity.Manifest.version)); pass -AllowDowngrade with explicit authorization carrying allow_downgrade=true" }
    }
} elseif(-not [bool]$auth.allow_downgrade){ throw "downgrade requires authorization allow_downgrade=true" }

$compat = Test-TetherplaneCompatibility `
    -PackageRoot $package `
    -Manifest $pkgIntegrity.Manifest `
    -AgentArgumentsFile $(if (Test-Path -LiteralPath $argsFile -PathType Leaf) { $argsFile } else { $null }) `
    -StateDir $stateDir
if (-not $compat.Valid) {
    throw ("candidate compatibility validation failed before update: " + ($compat.Errors -join "; "))
}

if (Test-Path -LiteralPath $stateDir) {
    $stateAcl = Test-TetherplaneDirectoryAcl -Path $stateDir -Kind "StateDir"
    if (-not $stateAcl.Valid) {
        throw ("state directory ACL check failed before update: " + ($stateAcl.Issues -join "; "))
    }
}

} catch { $msg=$_.Exception.Message; Complete-ValidationFailure $msg; throw }

# --- Phase 3: Transaction Staging (txId already claimed atomically above) ---
$stagingDir = Join-Path $install (".update-staging\" + $txId)
$backupDir = Join-Path $install (".update-backup\" + $txId)

function Write-TxState {
    param(
        [Parameter(Mandatory = $true)][string]$State,
        [string]$ExtraReason = $null,
        [string]$RestoredSha = $null
    )
    $doc = [ordered]@{
        tx_id = $txId
        state = $State
        updater_pid = $PID
        authorization_id = [string]$auth.authorization_id
        device_id = $deviceId
        previous_version = $previousVersion
        previous_manifest_sha256 = $previousManifestSha
        target_version = [string]$pkgIntegrity.Manifest.version
        target_manifest_sha256 = $pinnedSha
        staging_dir = $stagingDir
        backup_dir = $backupDir
        updated_at_utc = [DateTime]::UtcNow.ToString("o")
    }
    if ($ExtraReason) { $doc["rollback_reason"] = $ExtraReason }
    if ($RestoredSha) { $doc["restored_manifest_sha256"] = $RestoredSha }
    if ($State -eq "committed") {
        $doc["active_version"] = [string]$pkgIntegrity.Manifest.version
        $doc["active_manifest_sha256"] = $pinnedSha
    }
    elseif ($State -eq "rolled_back") {
        $doc["active_version"] = $previousVersion
        $doc["active_manifest_sha256"] = $previousManifestSha
    }
    Write-TetherplaneJsonAtomic -Path $txPath -Data $doc -Depth 6
}

Write-TxState -State "validating"

$preProcs = Get-TetherplaneOwnedProcesses -InstallPrefix $install -StateDir $stateDir -DeviceId $deviceId
$preLock = Get-TetherplaneAgentLockInfo -StateDir $stateDir -InstanceLockPath (Join-Path $configDir "agent.instance.lock")
$wasRunning = (@($preProcs.AuthoritativeAgents).Count -gt 0 -or $preLock.Alive)

try {
    $null = [IO.Directory]::CreateDirectory($stagingDir)
    foreach ($sub in @("bin", "adapters", "protocol", "launch")) {
        $src = Join-Path $package $sub
        if (Test-Path -LiteralPath $src -PathType Container) {
            Copy-TetherplaneTreeClean -SourceDir $src -DestinationDir (Join-Path $stagingDir $sub)
        }
    }
    if ($includeRelayEffective -and (Test-Path -LiteralPath (Join-Path $package "relay") -PathType Container)) {
        Copy-TetherplaneTreeClean -SourceDir (Join-Path $package "relay") -DestinationDir (Join-Path $stagingDir "relay")
    }
    foreach ($file in @("manifest.json", "SHA256SUMS.txt", "README.md", "SECURITY.md", "CONTRIBUTING.md", "LICENSE-MIT", "LICENSE-APACHE", "install-windows.ps1", "update-windows.ps1", "install-model-worker-windows.ps1", "uninstall-windows.ps1")) {
        $src = Join-Path $package $file
        if (Test-Path -LiteralPath $src -PathType Leaf) {
            [IO.File]::Copy($src, (Join-Path $stagingDir $file), $true)
        }
    }
    Write-TxState -State "staged"
}
catch {
    Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
    Write-TxState -State "idle" -ExtraReason $_.Exception.Message
    Complete-ValidationFailure $_.Exception.Message
    throw
}

# --- Phase 4: Backup live install & stop agent cleanly ---
Stop-TetherplaneAuthoritativeAgent `
    -InstallPrefix $install `
    -StateDir $stateDir `
    -ScheduledTaskName $taskName `
    -TaskStorePath $TaskStorePath `
    -DeviceId $deviceId `
    -IncludeCompeting `
    -WaitSeconds 12

Backup-TetherplaneInstallPayload -InstallPrefix $install -BackupDir $backupDir
if ($previousManifestSha) {
    $backupManifestSha = Get-TetherplaneFileSha256 -Path (Join-Path $backupDir "manifest.json")
    if (-not (Compare-TetherplaneHashHex -Left $backupManifestSha -Right $previousManifestSha)) {
        $m="backup manifest verification failed before switch"; Complete-ValidationFailure $m; throw $m
    }
}
Write-TxState -State "backup_ready"

function Invoke-AutomaticRollback {
    param(
        [Parameter(Mandatory = $true)][string]$Reason
    )

    Write-Warning "Update $txId failed; initiating automatic rollback to $previousVersion ($Reason)"
    Write-TxState -State "rolling_back" -ExtraReason $Reason

    Stop-TetherplaneAuthoritativeAgent `
        -InstallPrefix $install `
        -StateDir $stateDir `
        -ScheduledTaskName $taskName `
        -TaskStorePath $TaskStorePath `
        -DeviceId $deviceId `
        -IncludeCompeting `
        -WaitSeconds 12

    Restore-TetherplaneInstallPayload -InstallPrefix $install -BackupDir $backupDir

    $rbIntegrity = Test-TetherplaneInstalledIntegrity -InstallPrefix $install -IncludeRelay $includeRelayEffective
    if (-not $rbIntegrity.Valid) {
        throw ("CRITICAL: rollback integrity check failed after update failure '$Reason': " + ($rbIntegrity.Errors -join "; "))
    }
    $rbAcl = Test-TetherplaneDirectoryAcl -Path $install -Kind "InstallPrefix" -Recursive
    if (-not $rbAcl.Valid) {
        throw ("CRITICAL: rollback ACL check failed: " + ($rbAcl.Issues -join "; "))
    }

    if (Test-Path -LiteralPath $stagingDir) {
        Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
    }

    if (@($shortcutPaths).Count -gt 0) {
        Repair-TetherplaneShortcuts -ShortcutPaths $shortcutPaths -InstallPrefix $install -Action "ui"
    }

    $null = Sync-TetherplaneLogonRegistrations `
        -InstallPrefix $install `
        -CanonicalTaskName $taskName `
        -TaskStorePath $TaskStorePath `
        -RunRegistryPath $RunRegistryPath `
        -StartupDir $effectiveStartupDir

    Write-TxState -State "rolled_back" -ExtraReason $Reason -RestoredSha $rbIntegrity.ManifestSha256
    Add-TetherplaneHistoryEvent -HistoryPath $historyPath -Event ([ordered]@{
        ts_utc = [DateTime]::UtcNow.ToString("o")
        tx_id = $txId
        event = "update_rolled_back"
        authorization_id = [string]$auth.authorization_id
        device_id = $deviceId
        target_version = [string]$pkgIntegrity.Manifest.version
        restored_version = $previousVersion
        restored_manifest_sha256 = $rbIntegrity.ManifestSha256
        reason = $Reason
    })
    Complete-TetherplaneAuthorizationConsumption -ClaimPath $claimPath -Outcome "rolled_back" -Reason $Reason

    if ($wasRunning -and (Test-Path -LiteralPath $argsFile -PathType Leaf)) {
        $null = Invoke-ConnectionControlSubcommand -CcAction "start"
    }
}

# --- Phase 5: Switch live payload ---
Write-TxState -State "switching"

if ($FaultInjectMidSwitch) {
    # Corrupt / swap a single binary half-way to simulate crash during switching without committing or rolling back
    [IO.File]::Copy((Join-Path $stagingDir "bin\tetherd.exe"), (Join-Path $install "bin\tetherd.exe"), $true)
    Write-Error "FAULT_INJECTED_MID_SWITCH"
    exit 1
}

try {
    foreach ($sub in @("bin", "adapters", "protocol", "launch", "relay")) {
        $dst = Join-Path $install $sub
        if (Test-Path -LiteralPath $dst) {
            Remove-Item -LiteralPath $dst -Recurse -Force
        }
        $src = Join-Path $stagingDir $sub
        if (Test-Path -LiteralPath $src -PathType Container) {
            Copy-TetherplaneTreeClean -SourceDir $src -DestinationDir $dst
        }
    }
    foreach ($file in @("manifest.json", "SHA256SUMS.txt", "README.md", "SECURITY.md", "CONTRIBUTING.md", "LICENSE-MIT", "LICENSE-APACHE", "install-windows.ps1", "update-windows.ps1", "install-model-worker-windows.ps1", "uninstall-windows.ps1")) {
        $src = Join-Path $stagingDir $file
        $dst = Join-Path $install $file
        if (Test-Path -LiteralPath $src -PathType Leaf) {
            [IO.File]::Copy($src, $dst, $true)
        }
        elseif (Test-Path -LiteralPath $dst -PathType Leaf) {
            Remove-Item -LiteralPath $dst -Force
        }
    }

    Repair-TetherplaneInstallAcl -InstallPrefix $install
    $null = Sync-TetherplaneLogonRegistrations `
        -InstallPrefix $install `
        -CanonicalTaskName $taskName `
        -TaskStorePath $TaskStorePath `
        -RunRegistryPath $RunRegistryPath `
        -StartupDir $effectiveStartupDir
    if (@($shortcutPaths).Count -gt 0) {
        Repair-TetherplaneShortcuts -ShortcutPaths $shortcutPaths -InstallPrefix $install -Action "ui"
    }

    # --- Phase 6: Post-Switch Verification (integrity + ACL + live startup health) ---
    Write-TxState -State "verifying"

    $postInt = Test-TetherplaneInstalledIntegrity -InstallPrefix $install -IncludeRelay $includeRelayEffective
    if (-not $postInt.Valid -or -not (Compare-TetherplaneHashHex -Left $postInt.ManifestSha256 -Right $pinnedSha)) {
        throw ("post-update integrity mismatch: " + ($postInt.Errors -join "; "))
    }
    $postAcl = Test-TetherplaneDirectoryAcl -Path $install -Kind "InstallPrefix" -Recursive
    if (-not $postAcl.Valid) {
        throw ("post-update ACL validation failed: " + ($postAcl.Issues -join "; "))
    }
    if ($FaultInjectPostVerify) {
        throw "FAULT_INJECTED_POST_VERIFY"
    }

    if ((Test-Path -LiteralPath $argsFile -PathType Leaf) -and ($wasRunning -or ($receipt -and $receipt.scheduled_task))) {
        $startCheck = Invoke-ConnectionControlSubcommand -CcAction "start"
        if ([int]$startCheck.agent_count -ne 1 -or -not $startCheck.lock_alive) {
            throw "post-update agent failed single-instance lock verification"
        }
        $candidatePid = [int]$startCheck.agent_pid
        $candidatePath = (Get-Process -Id $candidatePid -ErrorAction SilentlyContinue).Path
        Write-Output "TETHERPLANE_UPDATE_VERIFY pid=$candidatePid path=$candidatePath lock_pid=$($startCheck.lock_pid)"
        $holdDeadline = [DateTime]::UtcNow.AddSeconds($MinimumHealthySeconds)
        while ([DateTime]::UtcNow -lt $holdDeadline) {
            Start-Sleep -Milliseconds 350
            $proc = Get-Process -Id $candidatePid -ErrorAction SilentlyContinue
            if (-not $proc -or $proc.HasExited) { throw "upgraded agent PID $candidatePid crashed during $MinimumHealthySeconds s stability hold" }
            $lockNow = Get-TetherplaneAgentLockInfo -StateDir $stateDir -InstanceLockPath (Join-Path $configDir "agent.instance.lock")
            if (-not $lockNow.Alive -or [int]$lockNow.Pid -ne $candidatePid) { throw "upgraded agent lost single-instance lock during stability window" }
        }
        $evidenceDeadline = [DateTime]::UtcNow.AddSeconds(30)
        $pol = $null
        $lastEvidenceError = "no observation"
        do {
            try { $pol = Test-TetherplanePostUpdateFreshEvidence -StateDir $stateDir -DeviceId $deviceId -CandidatePid $candidatePid -FreshWindowSeconds 15 } catch { $lastEvidenceError = $_.Exception.Message }
            if (-not $pol) { Start-Sleep -Milliseconds 250 }
        } while (-not $pol -and [DateTime]::UtcNow -lt $evidenceDeadline)
        if (-not $pol) { throw "fresh authenticated post-update evidence unavailable: $lastEvidenceError" }
        Write-Output "TETHERPLANE_POST_UPDATE_GATE_OK generation=$($pol.generation) device=$deviceId pid=$candidatePid"
    }
    else {
        Write-Output "VERIFY_CANDIDATE_SKIPPED wasRunning=$wasRunning argsExists=$(Test-Path -LiteralPath $argsFile -PathType Leaf)"
    }
}
catch {
    $failureReason = $_.Exception.Message
    try { Invoke-AutomaticRollback -Reason $failureReason } catch { throw ("Update failed; rollback NOT verified: " + $_.Exception.Message + "; original failure: " + $failureReason) }
    throw "Update aborted and rolled back to previous healthy version ${previousVersion}: $failureReason"
}

# --- Phase 7: Commit Update Transaction ---
if ($receipt) {
    $receipt.package_version = [string]$pkgIntegrity.Manifest.version
    $receipt.package_commit = [string]$pkgIntegrity.Manifest.source_commit
    $receipt.package_manifest_sha256 = $pinnedSha
    $receipt | Add-Member -NotePropertyName "updated_at_utc" -NotePropertyValue ([DateTime]::UtcNow.ToString("o")) -Force
    Write-TetherplaneJsonAtomic -Path $receiptPath -Data $receipt -Depth 6
}

Write-TxState -State "committed"
Add-TetherplaneHistoryEvent -HistoryPath $historyPath -Event ([ordered]@{
    ts_utc = [DateTime]::UtcNow.ToString("o")
    tx_id = $txId
    event = "update_committed"
    authorization_id = [string]$auth.authorization_id
    device_id = $deviceId
    previous_version = $previousVersion
    previous_manifest_sha256 = $previousManifestSha
    active_version = [string]$pkgIntegrity.Manifest.version
    active_manifest_sha256 = $pinnedSha
})
Complete-TetherplaneAuthorizationConsumption -ClaimPath $claimPath -Outcome "committed"
Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
# Preserve last-known-good until post-update gate passed: backup deleted only after durable ACK (already verified above)
Remove-Item -LiteralPath $backupDir -Recurse -Force -ErrorAction SilentlyContinue

Write-Output "TETHERPLANE_UPDATE_OK version=$($pkgIntegrity.Manifest.version) manifest_sha256=$pinnedSha"
