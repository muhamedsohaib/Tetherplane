param(
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$repo = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
Import-Module (Join-Path $repo "packaging\windows\Tetherplane.Lifecycle.psm1") -Force

$tetherdBin = Join-Path $repo "target\release\tetherd.exe"
if (-not $SkipBuild -or -not (Test-Path -LiteralPath $tetherdBin -PathType Leaf)) {
    Push-Location $repo
    try {
        cargo build --release -p tetherd
        if ($LASTEXITCODE -ne 0) { throw "cargo release build failed" }
    } finally {
        Pop-Location
    }
}

$root = Join-Path ([IO.Path]::GetTempPath()) ("tp-cc-test-" + [guid]::NewGuid().ToString("N"))
$relayProc = $null
$unrelatedProc = $null
$installDir = $null
$stateDir = $null
$taskStore = $null

try {
    New-Item -ItemType Directory -Force -Path $root | Out-Null

    # 1. ACL inheritance mismatch detection & repair
    $aclInstall = Join-Path $root "acl-install"
    $aclBin = Join-Path $aclInstall "bin"
    New-Item -ItemType Directory -Force -Path $aclBin | Out-Null
    $aclFile = Join-Path $aclBin "tetherd.exe"
    Set-Content -LiteralPath $aclFile -Value "stub" -NoNewline

    # Inject inheritance mismatch: disable inheritance on child file and add explicit ACE
    $broken = Get-Acl -LiteralPath $aclFile
    $broken.SetAccessRuleProtection($true, $true)
    Set-Acl -LiteralPath $aclFile -AclObject $broken

    $checkBroken = Test-TetherplaneDirectoryAcl -Path $aclInstall -Kind "InstallPrefix" -Recursive
    if ($checkBroken.Valid) {
        throw "expected Test-TetherplaneDirectoryAcl to detect broken child inheritance"
    }

    Repair-TetherplaneInstallAcl -InstallPrefix $aclInstall
    $checkRepaired = Test-TetherplaneDirectoryAcl -Path $aclInstall -Kind "InstallPrefix" -Recursive
    if (-not $checkRepaired.Valid) {
        throw ("Repair-TetherplaneInstallAcl failed to restore clean inheritance: " + ($checkRepaired.Issues -join "; "))
    }

    # Inject broad Users exposure on a private secret file and repair via Protect-TetherplanePrivatePath
    $secretFile = Join-Path $root "device.cred"
    Set-Content -LiteralPath $secretFile -Value "synthetic-secret-credential-0123456789" -NoNewline
    $badSecretAcl = Get-Acl -LiteralPath $secretFile
    $usersSid = New-Object System.Security.Principal.SecurityIdentifier("S-1-5-32-545")
    $badSecretAcl.AddAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($usersSid, "Read", "Allow")))
    Set-Acl -LiteralPath $secretFile -AclObject $badSecretAcl

    $secretCheckBad = Test-TetherplaneDirectoryAcl -Path $secretFile -Kind "SecretFile"
    if ($secretCheckBad.Valid) {
        throw "expected Test-TetherplaneDirectoryAcl to reject Users Read ACE on SecretFile"
    }
    Protect-TetherplanePrivatePath -Path $secretFile
    $secretCheckGood = Test-TetherplaneDirectoryAcl -Path $secretFile -Kind "SecretFile"
    if (-not $secretCheckGood.Valid) {
        throw ("Protect-TetherplanePrivatePath failed: " + ($secretCheckGood.Issues -join "; "))
    }

    # 2. Build package + create isolated install tree for Connection Control tests
    $pkgDir = Join-Path $root "pkg"
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File (Join-Path $repo "scripts\package-windows.ps1") -OutputPath $pkgDir -SkipBuild
    if ($LASTEXITCODE -ne 0) { throw "package-windows.ps1 failed" }

    $installDir = Join-Path $root "install"
    $stateDir = Join-Path $root "state"
    $allowDir = Join-Path $root "allowed"
    New-Item -ItemType Directory -Force -Path $installDir, $stateDir, $allowDir | Out-Null
    Copy-TetherplaneTreeClean -SourceDir (Join-Path $pkgDir "bin") -DestinationDir (Join-Path $installDir "bin")
    Copy-TetherplaneTreeClean -SourceDir (Join-Path $pkgDir "adapters") -DestinationDir (Join-Path $installDir "adapters")
    Copy-TetherplaneTreeClean -SourceDir (Join-Path $pkgDir "protocol") -DestinationDir (Join-Path $installDir "protocol")
    Copy-TetherplaneTreeClean -SourceDir (Join-Path $pkgDir "launch") -DestinationDir (Join-Path $installDir "launch")
    foreach ($rootAsset in @("install-windows.ps1", "update-windows.ps1", "uninstall-windows.ps1", "install-model-worker-windows.ps1", "manifest.json", "SHA256SUMS.txt")) {
        $srcAsset = Join-Path $pkgDir $rootAsset
        if (Test-Path -LiteralPath $srcAsset -PathType Leaf) {
            Copy-Item -LiteralPath $srcAsset -Destination (Join-Path $installDir $rootAsset) -Force
        }
    }
    Protect-TetherplanePrivatePath -Path $stateDir -IsDirectory -Recursive

    # Start a harmless loopback HTTP stub that holds upgrades so tetherd stays alive in relay mode
    $portFile = Join-Path $root "relay-port.txt"
    $relayScript = Join-Path $root "hold-relay.mjs"
    @'
import http from "node:http";
import { writeFileSync } from "node:fs";
const server = http.createServer((_req, res) => { res.statusCode = 404; res.end(); });
server.on("upgrade", () => { /* hold socket open */ });
server.listen(0, "127.0.0.1", () => {
  writeFileSync(process.argv[2], String(server.address().port), "utf8");
});
'@ | Set-Content -LiteralPath $relayScript -Encoding UTF8
    $relayProc = Start-Process -FilePath "node.exe" -ArgumentList @($relayScript, $portFile) -WindowStyle Hidden -PassThru
    $deadline = [DateTime]::UtcNow.AddSeconds(5)
    while (-not (Test-Path -LiteralPath $portFile) -and [DateTime]::UtcNow -lt $deadline) {
        Start-Sleep -Milliseconds 50
    }
    $relayPort = (Get-Content -LiteralPath $portFile -Raw).Trim()

    $configDir = Join-Path $installDir "config"
    New-Item -ItemType Directory -Force -Path $configDir | Out-Null
    $argsJson = @(
        "--relay-url", "ws://127.0.0.1:$relayPort/device",
        "--relay-allow-insecure-localhost",
        "--device-id", "cc-test-device",
        "--device-credential-file", $secretFile,
        "--state-dir", $stateDir,
        "--allow", $allowDir
    )
    Write-TetherplaneJsonAtomic -Path (Join-Path $configDir "agent-args.json") -Data $argsJson -Depth 4
    Write-TetherplaneJsonAtomic -Path (Join-Path $configDir "install.json") -Data ([ordered]@{
        install_prefix = $installDir
        state_dir = $stateDir
        state_created_by_installer = $true
        scheduled_task = "Tetherplane Agent"
        include_relay = $false
        device_id = "cc-test-device"
    }) -Depth 4

    # 3. Redundant login tasks + wrong shortcut targets in disposable fixtures
    $taskStore = Join-Path $root "tasks.json"
    $runStore = Join-Path $root "run.json"
    $startupDir = Join-Path $root "Startup"
    $desktopDir = Join-Path $root "Desktop"
    New-Item -ItemType Directory -Force -Path $startupDir, $desktopDir | Out-Null

    Write-TetherplaneJsonAtomic -Path $taskStore -Data ([ordered]@{
        tasks = @(
            [ordered]@{ name = "Tetherplane Agent"; execute = "powershell.exe"; arguments = ('-File "' + (Join-Path $installDir "launch\tetherplane-agent.ps1") + '"') },
            [ordered]@{ name = "Tetherplane Agent Legacy"; execute = "C:\OldTethrd\tetherd.exe"; arguments = "--relay-url wss://old" }
        )
    }) -Depth 5

    Write-TetherplaneJsonAtomic -Path $runStore -Data ([ordered]@{
        TetherplaneAgentDuplicate = 'C:\OldTethrd\tetherd.exe --arguments-file C:\Old\args.json'
        TetherplaneModelWorker = 'powershell.exe -File "C:\Keep\model-worker-supervisor.ps1"'
        TetherplaneAuthenticatedBrowserHost = 'powershell.exe -File "C:\Keep\browser-extension-host-supervisor.ps1"'
    }) -Depth 4

    Set-TetherplaneShortcutTarget `
        -ShortcutPath (Join-Path $startupDir "Tetherplane Startup Duplicate.lnk") `
        -TargetPath "C:\OldTethrd\tetherd.exe" `
        -Arguments "--relay-url wss://stale" `
        -WorkingDirectory "C:\OldTethrd"

    $ccShortcut = Join-Path $desktopDir "Tetherplane Connection Control.lnk"
    Set-TetherplaneShortcutTarget `
        -ShortcutPath $ccShortcut `
        -TargetPath "C:\WrongOldPath\tetherd.exe" `
        -Arguments "--stale" `
        -WorkingDirectory "C:\WrongOldPath"

    $ccScript = Join-Path $installDir "launch\tetherplane-connection-control.ps1"

    $statusRaw = & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $ccScript `
        -Action status -InstallPrefix $installDir -TaskStorePath $taskStore -RunRegistryPath $runStore `
        -StartupDir $startupDir -ShortcutPaths @($ccShortcut) -Json
    if ($LASTEXITCODE -ne 0) { throw "Connection Control status failed" }
    $status = $statusRaw | ConvertFrom-Json
    if (-not $status.has_redundant_logon_tasks) {
        throw "Connection Control failed to detect redundant login tasks/Run/Startup entries"
    }
    if ($status.shortcuts_valid) {
        throw "Connection Control failed to detect incorrect Connection Control shortcut target"
    }

    # Reconcile fixes redundant login registrations and repairs shortcut target while preserving companions
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $ccScript `
        -Action reconcile -InstallPrefix $installDir -TaskStorePath $taskStore -RunRegistryPath $runStore `
        -StartupDir $startupDir -ShortcutPaths @($ccShortcut) -Json | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Connection Control reconcile failed" }

    $tasksAfter = Read-TetherplaneJson -Path $taskStore
    if (@($tasksAfter.tasks).Count -ne 1 -or $tasksAfter.tasks[0].name -ne "Tetherplane Agent") {
        throw "expected exactly 1 canonical Tetherplane Agent task after reconcile"
    }
    $runAfter = Read-TetherplaneJson -Path $runStore
    if ($runAfter.PSObject.Properties.Name -contains "TetherplaneAgentDuplicate") {
        throw "redundant Run key agent entry was not removed"
    }
    if (-not ($runAfter.PSObject.Properties.Name -contains "TetherplaneModelWorker") -or -not ($runAfter.PSObject.Properties.Name -contains "TetherplaneAuthenticatedBrowserHost")) {
        throw "companion Run entries must be preserved during reconcile"
    }
    if (@(Get-ChildItem -LiteralPath $startupDir -Force).Count -ne 0) {
        throw "redundant Startup folder agent shortcut was not removed"
    }
    $shortcutVerify = Test-TetherplaneShortcut -ShortcutPath $ccShortcut -InstallPrefix $installDir -Action "ui"
    if (-not $shortcutVerify.Valid) {
        throw ("Connection Control shortcut repair failed verification: " + ($shortcutVerify.Issues -join "; "))
    }

    # 4. Unrelated tetherd in another directory must NOT be killed by stop/restart!
    $otherState = Join-Path $root "other-state"
    New-Item -ItemType Directory -Force -Path $otherState | Out-Null
    $unrelatedProc = Start-Process -FilePath $tetherdBin -ArgumentList @(
        "--relay-url", "ws://127.0.0.1:$relayPort/device",
        "--relay-allow-insecure-localhost",
        "--device-id", "other-isolated-device",
        "--device-credential-file", $secretFile,
        "--state-dir", $otherState,
        "--allow", $allowDir
    ) -WindowStyle Hidden -PassThru

    # 5. Start via Connection Control + idempotent duplicate start prevention + restart + stop
    $start1 = (& powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $ccScript `
        -Action start -InstallPrefix $installDir -TaskStorePath $taskStore -RunRegistryPath $runStore `
        -StartupDir $startupDir -ShortcutPaths @($ccShortcut) -Json) | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0 -or $start1.agent_count -ne 1) {
        throw "Connection Control start did not produce exactly 1 agent"
    }
    $pid1 = [int]$start1.agent_pid

    # Idempotent second start AND direct second supervisor launch must keep the exact same PID
    $start2 = (& powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $ccScript `
        -Action start -InstallPrefix $installDir -TaskStorePath $taskStore -RunRegistryPath $runStore `
        -StartupDir $startupDir -ShortcutPaths @($ccShortcut) -Json) | ConvertFrom-Json
    if ([int]$start2.agent_pid -ne $pid1 -or $start2.agent_count -ne 1 -or $start2.start_outcome -ne "already_running") {
        throw "Connection Control second start spawned a duplicate or changed PID"
    }

    # Launch competing supervisor directly; mutex/lock must prevent duplicate tetherd
    $dupSup = Start-Process -FilePath "powershell.exe" -ArgumentList @(
        "-NoProfile", "-NonInteractive", "-WindowStyle", "Hidden", "-ExecutionPolicy", "Bypass",
        "-File", (Join-Path $installDir "launch\tetherplane-agent.ps1")
    ) -PassThru
    $dupSup.WaitForExit(5000) | Out-Null
    if (-not $dupSup.HasExited) {
        Stop-Process -Id $dupSup.Id -Force -ErrorAction SilentlyContinue
        throw "competing supervisor did not exit under single-instance mutex"
    }

    $restartRes = (& powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $ccScript `
        -Action restart -InstallPrefix $installDir -TaskStorePath $taskStore -RunRegistryPath $runStore `
        -StartupDir $startupDir -ShortcutPaths @($ccShortcut) -Json) | ConvertFrom-Json
    if ($restartRes.agent_count -ne 1 -or [int]$restartRes.agent_pid -eq $pid1) {
        throw "Connection Control restart failed to cleanly replace authoritative agent with 1 instance"
    }

    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $ccScript `
        -Action stop -InstallPrefix $installDir -TaskStorePath $taskStore -RunRegistryPath $runStore `
        -StartupDir $startupDir -ShortcutPaths @($ccShortcut) -Json | Out-Null
    if ($LASTEXITCODE -ne 0) { throw "Connection Control stop failed" }

    $afterStop = Get-TetherplaneOwnedProcesses -InstallPrefix $installDir -StateDir $stateDir -DeviceId "cc-test-device"
    if ($afterStop.AuthoritativeAgents.Count -ne 0 -or $afterStop.AuthoritativeSupervisors.Count -ne 0) {
        throw "Connection Control stop left authoritative processes running"
    }
    $unrelatedCheck = Get-Process -Id $unrelatedProc.Id -ErrorAction SilentlyContinue
    if (-not $unrelatedCheck -or $unrelatedCheck.HasExited) {
        throw "Connection Control stop killed unrelated isolated tetherd instance!"
    }

    Write-Output "CONNECTION_CONTROL_TEST_PASS"
}
finally {
    if ($installDir -and (Test-Path -LiteralPath $installDir)) {
        if ($taskStore) {
            Stop-TetherplaneAuthoritativeAgent -InstallPrefix $installDir -StateDir $stateDir -TaskStorePath $taskStore -ErrorAction SilentlyContinue
        } else {
            Stop-TetherplaneAuthoritativeAgent -InstallPrefix $installDir -StateDir $stateDir -ErrorAction SilentlyContinue
        }
    }
    if ($unrelatedProc -and -not $unrelatedProc.HasExited) {
        Stop-Process -Id $unrelatedProc.Id -Force -ErrorAction SilentlyContinue
    }
    if ($relayProc -and -not $relayProc.HasExited) {
        Stop-Process -Id $relayProc.Id -Force -ErrorAction SilentlyContinue
    }
    Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
}
