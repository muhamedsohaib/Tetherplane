param(
    [ValidateSet("status", "start", "stop", "restart", "reconcile", "repair-shortcuts", "verify", "ui")]
    [string]$Action = "status",
    [string]$InstallPrefix,
    [string]$StateDir,
    [string]$ScheduledTaskName = "Tetherplane Agent",
    [string]$TaskStorePath,
    [string]$RunRegistryPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run",
    [string]$StartupDir,
    [string[]]$ShortcutPaths = @(),
    [switch]$Reconcile,
    [switch]$Json
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

if (-not $InstallPrefix) {
    $candidateRoot = Split-Path -Path $PSScriptRoot -Parent
    if ($candidateRoot -and (Test-Path -LiteralPath (Join-Path $candidateRoot "launch\tetherplane-agent.ps1") -PathType Leaf)) {
        $InstallPrefix = $candidateRoot
    }
    else {
        $InstallPrefix = Join-Path $env:LOCALAPPDATA "Programs\Tetherplane"
    }
}

$installFull = [IO.Path]::GetFullPath($InstallPrefix)
$lifecycleModule = Join-Path $PSScriptRoot "Tetherplane.Lifecycle.psm1"
if (-not (Test-Path -LiteralPath $lifecycleModule -PathType Leaf)) {
    $lifecycleModule = Join-Path $installFull "launch\Tetherplane.Lifecycle.psm1"
}
Import-Module $lifecycleModule -Force

if (-not $StartupDir) {
    $StartupDir = [Environment]::GetFolderPath("Startup")
}

function Resolve-ConnectionControlContext {
    $configDir = Join-Path $installFull "config"
    $receiptPath = Join-Path $configDir "install.json"
    $argsFile = Join-Path $configDir "agent-args.json"
    $txPath = Join-Path $configDir "update-state.json"

    $receipt = $null
    if (Test-Path -LiteralPath $receiptPath -PathType Leaf) {
        try { $receipt = Read-TetherplaneJson -Path $receiptPath } catch {}
    }

    $parsedArgs = $null
    $argsValid = $false
    $argsError = $null
    if (Test-Path -LiteralPath $argsFile -PathType Leaf) {
        try {
            $parsedArgs = Get-TetherplaneParsedAgentArgs -ArgumentsFilePath $argsFile
            $argsValid = $true
        }
        catch {
            $argsError = $_.Exception.Message
        }
    }
    else {
        $argsError = "agent-args.json missing at $argsFile"
    }

    $resolvedStateDir = $StateDir
    if (-not $resolvedStateDir -and $parsedArgs -and $parsedArgs.StateDir) {
        $resolvedStateDir = $parsedArgs.StateDir
    }
    if (-not $resolvedStateDir -and $receipt -and ($receipt.PSObject.Properties.Name -contains "state_dir")) {
        $resolvedStateDir = [string]$receipt.state_dir
    }
    if (-not $resolvedStateDir) {
        $resolvedStateDir = Join-Path $env:LOCALAPPDATA "Tetherplane"
    }

    $resolvedDeviceId = $null
    if ($parsedArgs -and $parsedArgs.DeviceId) {
        $resolvedDeviceId = $parsedArgs.DeviceId
    }
    elseif ($receipt -and ($receipt.PSObject.Properties.Name -contains "device_id")) {
        $resolvedDeviceId = [string]$receipt.device_id
    }

    $resolvedTaskName = $ScheduledTaskName
    if (-not $PSBoundParameters.ContainsKey("ScheduledTaskName") -and $receipt -and ($receipt.PSObject.Properties.Name -contains "scheduled_task") -and $receipt.scheduled_task) {
        $resolvedTaskName = [string]$receipt.scheduled_task
    }

    $includeRelay = $false
    if ($receipt -and ($receipt.PSObject.Properties.Name -contains "include_relay")) {
        $includeRelay = [bool]$receipt.include_relay
    }

    $effectiveShortcuts = New-Object System.Collections.Generic.List[string]
    $seenShortcuts = @{}
    foreach ($p in @($ShortcutPaths)) {
        if ($p) {
            foreach ($part in ($p -split ',')) {
                $trimmed = $part.Trim()
                if ($trimmed) {
                    $fp = [IO.Path]::GetFullPath($trimmed)
                    if (-not $seenShortcuts.ContainsKey($fp.ToLowerInvariant())) {
                        $seenShortcuts[$fp.ToLowerInvariant()] = $true
                        $effectiveShortcuts.Add($fp)
                    }
                }
            }
        }
    }
    if ($effectiveShortcuts.Count -eq 0 -and $receipt -and ($receipt.PSObject.Properties.Name -contains "shortcut_paths")) {
        foreach ($p in @($receipt.shortcut_paths)) {
            if ($p) {
                $fp = [IO.Path]::GetFullPath([string]$p)
                if (-not $seenShortcuts.ContainsKey($fp.ToLowerInvariant())) {
                    $seenShortcuts[$fp.ToLowerInvariant()] = $true
                    $effectiveShortcuts.Add($fp)
                }
            }
        }
    }

    $txState = $null
    if (Test-Path -LiteralPath $txPath -PathType Leaf) {
        try { $txState = Read-TetherplaneJson -Path $txPath } catch {}
    }

    return [PSCustomObject]@{
        ConfigDir = $configDir
        ReceiptPath = $receiptPath
        Receipt = $receipt
        ArgsFile = $argsFile
        ParsedArgs = $parsedArgs
        ArgsValid = $argsValid
        ArgsError = $argsError
        StateDir = $resolvedStateDir
        DeviceId = $resolvedDeviceId
        TaskName = $resolvedTaskName
        IncludeRelay = $includeRelay
        ShortcutPaths = @($effectiveShortcuts.ToArray())
        InstallLockPath = (Join-Path $configDir "agent.instance.lock")
        UpdateState = $txState
    }
}

function Get-ConnectionControlStatusObject {
    param(
        [Parameter(Mandatory = $true)]$Context,
        [string]$StartOutcome = "none",
        [Nullable[int]]$PreviousAgentPid = $null,
        [string]$RecoveryAction = "none",
        [switch]$FullVerify
    )

    $procs = Get-TetherplaneOwnedProcesses -InstallPrefix $installFull -StateDir $Context.StateDir -DeviceId $Context.DeviceId
    $lock = Get-TetherplaneAgentLockInfo -StateDir $Context.StateDir -InstanceLockPath $Context.InstallLockPath
    $reg = Get-TetherplaneLogonRegistrations `
        -CanonicalTaskName $Context.TaskName `
        -InstallPrefix $installFull `
        -TaskStorePath $TaskStorePath `
        -RunRegistryPath $RunRegistryPath `
        -StartupDir $StartupDir

    $shortcutChecks = New-Object System.Collections.Generic.List[object]
    $shortcutsValid = $true
    foreach ($sc in $Context.ShortcutPaths) {
        $chk = Test-TetherplaneShortcut -ShortcutPath $sc -InstallPrefix $installFull -Action "ui"
        $shortcutChecks.Add([ordered]@{
            path = $sc
            exists = $chk.Exists
            valid = $chk.Valid
            issues = $chk.Issues
        })
        if (-not $chk.Valid) {
            $shortcutsValid = $false
        }
    }

    $installAcl = Test-TetherplaneDirectoryAcl -Path $installFull -Kind "InstallPrefix" -Recursive
    $aclIssues = New-Object System.Collections.Generic.List[string]
    foreach ($iss in $installAcl.Issues) { $aclIssues.Add($iss) }
    if ($Context.StateDir -and (Test-Path -LiteralPath $Context.StateDir)) {
        $stateAcl = Test-TetherplaneDirectoryAcl -Path $Context.StateDir -Kind "StateDir"
        foreach ($iss in $stateAcl.Issues) { $aclIssues.Add($iss) }
    }
    if ($Context.ParsedArgs) {
        foreach ($sec in @($Context.ParsedArgs.CredentialFile, $Context.ParsedArgs.BrowserBridgeTokenFile)) {
            if ($sec -and (Test-Path -LiteralPath $sec -PathType Leaf)) {
                $secAcl = Test-TetherplaneDirectoryAcl -Path $sec -Kind "SecretFile"
                foreach ($iss in $secAcl.Issues) { $aclIssues.Add($iss) }
            }
        }
    }

    $integrityValid = $true
    $integrityErrors = @()
    $manifestSha = $null
    if (Test-Path -LiteralPath (Join-Path $installFull "manifest.json") -PathType Leaf) {
        $intCheck = if ($FullVerify) {
            Test-TetherplaneInstalledIntegrity -InstallPrefix $installFull -IncludeRelay $Context.IncludeRelay
        }
        else {
            Test-TetherplaneCriticalIntegrity -InstallPrefix $installFull
        }
        $integrityValid = $intCheck.Valid
        $integrityErrors = $intCheck.Errors
        $manifestSha = $intCheck.ManifestSha256
    }

    $authAgents = @($procs.AuthoritativeAgents)
    $compAgents = @($procs.CompetingAgents)
    $authSups = @($procs.AuthoritativeSupervisors)
    $compSups = @($procs.CompetingSupervisors)
    $totalAgents = $authAgents.Count + $compAgents.Count

    $agentPid = $null
    if ($authAgents.Count -gt 0) {
        if ($lock.Alive -and $lock.Pid) {
            $matchingLock = @($authAgents | Where-Object { [int]$_.ProcessId -eq [int]$lock.Pid })
            $agentPid = if ($matchingLock.Count -gt 0) { [int]$lock.Pid } else { [int]$authAgents[0].ProcessId }
        }
        else {
            $agentPid = [int]$authAgents[0].ProcessId
        }
    }
    elseif ($lock.Alive -and $lock.Pid) {
        $agentPid = [int]$lock.Pid
    }

    $supPid = if ($authSups.Count -gt 0) { [int]$authSups[0].ProcessId } else { $null }

    $updateTxState = if ($Context.UpdateState) { [string]$Context.UpdateState.state } else { "idle" }
    $interruptedUpdate = ($updateTxState -in @("validating", "staged", "backup_ready", "switching", "verifying", "rolling_back"))

    $hasRedundantLogon = ($reg.HasRedundancy -or $reg.CanonicalMismatch)
    $overallStatus = "stopped"
    if ($interruptedUpdate) {
        $overallStatus = "interrupted_update"
    }
    elseif ($compAgents.Count -gt 0 -or $compSups.Count -gt 0 -or $authAgents.Count -gt 1) {
        $overallStatus = "competing_instances"
    }
    elseif (-not $integrityValid -or $aclIssues.Count -gt 0 -or -not $Context.ArgsValid) {
        $overallStatus = "degraded"
    }
    elseif ($authAgents.Count -eq 1) {
        $overallStatus = "running"
    }

    return [ordered]@{
        install_prefix = $installFull
        state_dir = $Context.StateDir
        device_id = $Context.DeviceId
        scheduled_task = $Context.TaskName
        status = $overallStatus
        start_outcome = $StartOutcome
        recovery_action = $RecoveryAction
        agent_pid = $agentPid
        previous_agent_pid = $PreviousAgentPid
        supervisor_pid = $supPid
        agent_count = $totalAgents
        authoritative_agent_count = $authAgents.Count
        competing_agent_count = $compAgents.Count
        supervisor_count = ($authSups.Count + $compSups.Count)
        lock_alive = $lock.Alive
        lock_pid = $lock.Pid
        args_valid = $Context.ArgsValid
        args_error = $Context.ArgsError
        integrity_valid = $integrityValid
        integrity_errors = @($integrityErrors)
        manifest_sha256 = $manifestSha
        acl_valid = ($aclIssues.Count -eq 0)
        acl_issues = @($aclIssues.ToArray())
        has_redundant_logon_tasks = $hasRedundantLogon
        canonical_task_count = @($reg.CanonicalTasks).Count
        canonical_task_matches_install = (-not $reg.CanonicalMismatch)
        redundant_tasks = @($reg.RedundantTasks | ForEach-Object { $_.Name })
        redundant_run_values = @($reg.RedundantRunValues | ForEach-Object { $_.Name })
        redundant_startup_entries = @($reg.RedundantStartupEntries)
        shortcuts_valid = $shortcutsValid
        shortcut_checks = @($shortcutChecks.ToArray())
        update_state = $updateTxState
    }
}

function Invoke-ReconcileAction {
    param(
        [Parameter(Mandatory = $true)]$Context,
        [switch]$StopAllDuplicates
    )

    $recovery = Invoke-TetherplaneInterruptedUpdateRecovery `
        -InstallPrefix $installFull `
        -StateDir $Context.StateDir `
        -ScheduledTaskName $Context.TaskName `
        -TaskStorePath $TaskStorePath

    $installAcl = Test-TetherplaneDirectoryAcl -Path $installFull -Kind "InstallPrefix" -Recursive
    if (-not $installAcl.Valid) {
        Repair-TetherplaneInstallAcl -InstallPrefix $installFull
    }

    if ($Context.StateDir -and (Test-Path -LiteralPath $Context.StateDir)) {
        $stateAcl = Test-TetherplaneDirectoryAcl -Path $Context.StateDir -Kind "StateDir"
        if (-not $stateAcl.Valid) {
            Protect-TetherplanePrivatePath -Path $Context.StateDir -IsDirectory
        }
    }

    if ($Context.ParsedArgs) {
        foreach ($sec in @($Context.ParsedArgs.CredentialFile, $Context.ParsedArgs.BrowserBridgeTokenFile)) {
            if ($sec -and (Test-Path -LiteralPath $sec -PathType Leaf)) {
                $secAcl = Test-TetherplaneDirectoryAcl -Path $sec -Kind "SecretFile"
                if (-not $secAcl.Valid) {
                    Protect-TetherplanePrivatePath -Path $sec
                }
            }
        }
    }

    $procs = Get-TetherplaneOwnedProcesses -InstallPrefix $installFull -StateDir $Context.StateDir -DeviceId $Context.DeviceId
    foreach ($compSup in $procs.CompetingSupervisors) {
        Stop-Process -Id ([int]$compSup.ProcessId) -Force -ErrorAction SilentlyContinue
    }
    foreach ($compAgent in $procs.CompetingAgents) {
        Stop-Process -Id ([int]$compAgent.ProcessId) -Force -ErrorAction SilentlyContinue
    }

    if ($StopAllDuplicates -or @($procs.AuthoritativeAgents).Count -gt 1) {
        $lock = Get-TetherplaneAgentLockInfo -StateDir $Context.StateDir -InstanceLockPath $Context.InstallLockPath
        $keepPid = if ($lock.Alive -and $lock.Pid) { [int]$lock.Pid } elseif (@($procs.AuthoritativeAgents).Count -gt 0) { [int]$procs.AuthoritativeAgents[0].ProcessId } else { $null }
        foreach ($agent in $procs.AuthoritativeAgents) {
            if ([int]$agent.ProcessId -ne $keepPid) {
                Stop-Process -Id ([int]$agent.ProcessId) -Force -ErrorAction SilentlyContinue
            }
        }
    }

    $null = Sync-TetherplaneLogonRegistrations `
        -InstallPrefix $installFull `
        -CanonicalTaskName $Context.TaskName `
        -TaskStorePath $TaskStorePath `
        -RunRegistryPath $RunRegistryPath `
        -StartupDir $StartupDir

    if (@($Context.ShortcutPaths).Count -gt 0) {
        Repair-TetherplaneShortcuts -ShortcutPaths @($Context.ShortcutPaths) -InstallPrefix $installFull -Action "ui"
    }

    return $recovery.Action
}

function Invoke-StartAction {
    param([Parameter(Mandatory = $true)]$Context)

    $recovery = Invoke-TetherplaneInterruptedUpdateRecovery `
        -InstallPrefix $installFull `
        -StateDir $Context.StateDir `
        -ScheduledTaskName $Context.TaskName `
        -TaskStorePath $TaskStorePath

    $recoveryAction = $recovery.Action
    if ($Reconcile) {
        $recoveryAction = Invoke-ReconcileAction -Context $Context
        $Context = Resolve-ConnectionControlContext
    }
    else {
        # Always clear out stale competing instances or broken ACLs before launch/attach
        $procsPre = Get-TetherplaneOwnedProcesses -InstallPrefix $installFull -StateDir $Context.StateDir -DeviceId $Context.DeviceId
        if (@($procsPre.CompetingSupervisors).Count -gt 0 -or @($procsPre.CompetingAgents).Count -gt 0 -or @($procsPre.AuthoritativeAgents).Count -gt 1) {
            $null = Invoke-ReconcileAction -Context $Context
        }
        $aclPre = Test-TetherplaneDirectoryAcl -Path $installFull -Kind "InstallPrefix" -Recursive
        if (-not $aclPre.Valid) {
            Repair-TetherplaneInstallAcl -InstallPrefix $installFull
        }
    }

    $procsNow = Get-TetherplaneOwnedProcesses -InstallPrefix $installFull -StateDir $Context.StateDir -DeviceId $Context.DeviceId
    $lockNow = Get-TetherplaneAgentLockInfo -StateDir $Context.StateDir -InstanceLockPath $Context.InstallLockPath
    if (@($procsNow.AuthoritativeAgents).Count -eq 1 -and @($procsNow.CompetingAgents).Count -eq 0 -and $lockNow.Alive) {
        return (Get-ConnectionControlStatusObject -Context $Context -StartOutcome "already_running" -RecoveryAction $recoveryAction)
    }

    if (-not $Context.ArgsValid) {
        throw "cannot start agent: $($Context.ArgsError)"
    }
    if (Test-Path -LiteralPath (Join-Path $installFull "manifest.json") -PathType Leaf) {
        $crit = Test-TetherplaneCriticalIntegrity -InstallPrefix $installFull
        if (-not $crit.Valid) {
            throw ("cannot start agent: integrity verification failed: " + ($crit.Errors -join "; "))
        }
    }
    $compat = Test-TetherplaneCompatibility -PackageRoot $installFull -AgentArgumentsFile $Context.ArgsFile -StateDir $Context.StateDir
    if (-not $compat.Valid) {
        throw ("cannot start agent: compatibility validation failed: " + ($compat.Errors -join "; "))
    }

    $supervisorScript = Join-Path $installFull "launch\tetherplane-agent.ps1"
    if (-not (Test-Path -LiteralPath $supervisorScript -PathType Leaf)) {
        throw "supervisor script missing: $supervisorScript"
    }

    $launchedViaTask = $false
    if (-not $TaskStorePath -and $Context.TaskName) {
        $taskObj = Get-ScheduledTask -TaskName $Context.TaskName -ErrorAction SilentlyContinue
        if ($taskObj) {
            $actionText = (@($taskObj.Actions | ForEach-Object {
                if ($_ -and ($_.PSObject.Properties.Name -contains "Execute")) {
                    $ar = if ($_.PSObject.Properties.Name -contains "Arguments") { [string]$_.Arguments } else { "" }
                    "$($_.Execute) $ar"
                }
            }) -join " ")
            if ($actionText.IndexOf($supervisorScript, [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
                try {
                    Start-ScheduledTask -TaskName $Context.TaskName -ErrorAction Stop
                    $launchedViaTask = $true
                }
                catch {
                    $launchedViaTask = $false
                }
            }
        }
    }

    if (-not $launchedViaTask) {
        $psExe = Join-Path $env:WINDIR "System32\WindowsPowerShell\v1.0\powershell.exe"
        Start-Process -FilePath $psExe -ArgumentList @(
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle", "Hidden",
            "-ExecutionPolicy", "Bypass",
            "-File", $supervisorScript
        ) -WorkingDirectory $installFull -WindowStyle Hidden | Out-Null
    }

    $deadline = [DateTime]::UtcNow.AddSeconds(12)
    $ready = $false
    while ([DateTime]::UtcNow -lt $deadline) {
        $procsPoll = Get-TetherplaneOwnedProcesses -InstallPrefix $installFull -StateDir $Context.StateDir -DeviceId $Context.DeviceId
        $lockPoll = Get-TetherplaneAgentLockInfo -StateDir $Context.StateDir -InstanceLockPath $Context.InstallLockPath
        if (@($procsPoll.AuthoritativeAgents).Count -eq 1 -and @($procsPoll.CompetingAgents).Count -eq 0 -and $lockPoll.Alive) {
            $ready = $true
            break
        }
        Start-Sleep -Milliseconds 150
    }

    if (-not $ready -and $launchedViaTask) {
        # Fallback if Task Scheduler did not start in current interactive context
        $psExe = Join-Path $env:WINDIR "System32\WindowsPowerShell\v1.0\powershell.exe"
        Start-Process -FilePath $psExe -ArgumentList @(
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle", "Hidden",
            "-ExecutionPolicy", "Bypass",
            "-File", $supervisorScript
        ) -WorkingDirectory $installFull -WindowStyle Hidden | Out-Null

        $deadline2 = [DateTime]::UtcNow.AddSeconds(10)
        while ([DateTime]::UtcNow -lt $deadline2) {
            $procsPoll = Get-TetherplaneOwnedProcesses -InstallPrefix $installFull -StateDir $Context.StateDir -DeviceId $Context.DeviceId
            $lockPoll = Get-TetherplaneAgentLockInfo -StateDir $Context.StateDir -InstanceLockPath $Context.InstallLockPath
            if (@($procsPoll.AuthoritativeAgents).Count -eq 1 -and @($procsPoll.CompetingAgents).Count -eq 0 -and $lockPoll.Alive) {
                $ready = $true
                break
            }
            Start-Sleep -Milliseconds 150
        }
    }

    $statusObj = Get-ConnectionControlStatusObject -Context $Context -StartOutcome "started" -RecoveryAction $recoveryAction
    if (-not $ready -or $statusObj.agent_count -ne 1) {
        throw "failed to verify single authoritative agent startup (agent_count=$($statusObj.agent_count), lock_alive=$($statusObj.lock_alive))"
    }
    return $statusObj
}

function Invoke-StopAction {
    param([Parameter(Mandatory = $true)]$Context)

    $preStatus = Get-ConnectionControlStatusObject -Context $Context
    Stop-TetherplaneAuthoritativeAgent `
        -InstallPrefix $installFull `
        -StateDir $Context.StateDir `
        -ScheduledTaskName $Context.TaskName `
        -TaskStorePath $TaskStorePath `
        -DeviceId $Context.DeviceId `
        -IncludeCompeting `
        -WaitSeconds 12

    $postStatus = Get-ConnectionControlStatusObject -Context $Context -StartOutcome "stopped" -PreviousAgentPid $preStatus.agent_pid
    if ($postStatus.agent_count -ne 0 -or $postStatus.supervisor_count -ne 0) {
        throw "failed to stop all authoritative Tetherplane processes (agent_count=$($postStatus.agent_count), supervisor_count=$($postStatus.supervisor_count))"
    }
    return $postStatus
}

function Write-ConnectionControlOutput {
    param([Parameter(Mandatory = $true)]$Result)

    if ($Json) {
        Write-Output ($Result | ConvertTo-Json -Depth 8)
        return
    }

    Write-Output ("Tetherplane Connection Control (" + $Action + ")")
    Write-Output ("  Install Prefix:   " + $Result.install_prefix)
    Write-Output ("  State Dir:        " + $Result.state_dir)
    Write-Output ("  Device ID:        " + $(if ($Result.device_id) { $Result.device_id } else { "<unset>" }))
    Write-Output ("  Status:           " + $Result.status + " (agents=$($Result.agent_count), lock_alive=$($Result.lock_alive), pid=$($Result.agent_pid))")
    Write-Output ("  ACL / Integrity:  acl_valid=$($Result.acl_valid), integrity_valid=$($Result.integrity_valid), args_valid=$($Result.args_valid)")
    Write-Output ("  Logon / Shortcut: redundant_logon=$($Result.has_redundant_logon_tasks), shortcuts_valid=$($Result.shortcuts_valid)")
    if (@($Result.acl_issues).Count -gt 0) {
        Write-Output ("  ACL Issues:       " + ($Result.acl_issues -join "; "))
    }
    if (@($Result.integrity_errors).Count -gt 0) {
        Write-Output ("  Integrity Errors: " + ($Result.integrity_errors -join "; "))
    }
}

$context = Resolve-ConnectionControlContext

switch ($Action) {
    "status" {
        $recAction = "none"
        if ($Reconcile) {
            $recAction = Invoke-ReconcileAction -Context $context
            $context = Resolve-ConnectionControlContext
        }
        $res = Get-ConnectionControlStatusObject -Context $context -RecoveryAction $recAction
        Write-ConnectionControlOutput -Result $res
    }
    "reconcile" {
        $recAction = Invoke-ReconcileAction -Context $context
        $context = Resolve-ConnectionControlContext
        $res = Get-ConnectionControlStatusObject -Context $context -StartOutcome "reconciled" -RecoveryAction $recAction
        Write-ConnectionControlOutput -Result $res
        if ($res.has_redundant_logon_tasks -or -not $res.shortcuts_valid -or -not $res.acl_valid) {
            throw "reconcile completed with remaining issues"
        }
    }
    "repair-shortcuts" {
        if (@($context.ShortcutPaths).Count -gt 0) {
            Repair-TetherplaneShortcuts -ShortcutPaths @($context.ShortcutPaths) -InstallPrefix $installFull -Action "ui"
        }
        $res = Get-ConnectionControlStatusObject -Context $context -StartOutcome "shortcuts_repaired"
        Write-ConnectionControlOutput -Result $res
        if (-not $res.shortcuts_valid) {
            throw "shortcut verification failed after repair"
        }
    }
    "verify" {
        $res = Get-ConnectionControlStatusObject -Context $context -FullVerify
        Write-ConnectionControlOutput -Result $res
        $compat = Test-TetherplaneCompatibility -PackageRoot $installFull -AgentArgumentsFile $context.ArgsFile -StateDir $context.StateDir
        if (-not $res.integrity_valid -or -not $res.acl_valid -or -not $compat.Valid -or $res.has_redundant_logon_tasks -or -not $res.shortcuts_valid -or $res.competing_agent_count -gt 0) {
            throw ("verification failed: " + (($res.integrity_errors + $res.acl_issues + $compat.Errors) -join "; "))
        }
    }
    "start" {
        $res = Invoke-StartAction -Context $context
        Write-ConnectionControlOutput -Result $res
    }
    "stop" {
        $res = Invoke-StopAction -Context $context
        Write-ConnectionControlOutput -Result $res
    }
    "restart" {
        $stopped = Invoke-StopAction -Context $context
        $started = Invoke-StartAction -Context (Resolve-ConnectionControlContext)
        $started.start_outcome = "restarted"
        $started.previous_agent_pid = $stopped.previous_agent_pid
        Write-ConnectionControlOutput -Result $started
    }
    "ui" {
        if (-not [Environment]::UserInteractive) {
            $res = Get-ConnectionControlStatusObject -Context $context -FullVerify
            Write-ConnectionControlOutput -Result $res
            break
        }

        Add-Type -AssemblyName System.Windows.Forms
        Add-Type -AssemblyName System.Drawing

        $form = New-Object System.Windows.Forms.Form
        $form.Text = "Tetherplane Connection Control"
        $form.Size = New-Object System.Drawing.Size(640, 440)
        $form.StartPosition = "CenterScreen"

        $infoBox = New-Object System.Windows.Forms.TextBox
        $infoBox.Multiline = $true
        $infoBox.ReadOnly = $true
        $infoBox.ScrollBars = "Vertical"
        $infoBox.Font = New-Object System.Drawing.Font("Consolas", 9.5)
        $infoBox.Location = New-Object System.Drawing.Point(16, 16)
        $infoBox.Size = New-Object System.Drawing.Size(590, 290)
        $form.Controls.Add($infoBox)

        $ccSelf = Join-Path $installFull "launch\tetherplane-connection-control.ps1"
        $refreshText = {
            $ctx = Resolve-ConnectionControlContext
            $st = Get-ConnectionControlStatusObject -Context $ctx
            $lines = @(
                "Status:            $($st.status)"
                "Install Prefix:    $($st.install_prefix)"
                "State Dir:         $($st.state_dir)"
                "Device ID:         $($st.device_id)"
                "Agent PID / Count: $($st.agent_pid) / $($st.agent_count) (lock_alive=$($st.lock_alive))"
                "Update State:      $($st.update_state)"
                "ACL Valid:         $($st.acl_valid)"
                "Integrity Valid:   $($st.integrity_valid)"
                "Redundant Logon:   $($st.has_redundant_logon_tasks)"
                "Shortcuts Valid:   $($st.shortcuts_valid)"
            )
            if ($st.acl_issues.Count -gt 0) { $lines += ("ACL Issues:        " + ($st.acl_issues -join "; ")) }
            if ($st.integrity_errors.Count -gt 0) { $lines += ("Integrity Errors:  " + ($st.integrity_errors -join "; ")) }
            $infoBox.Text = ($lines -join [Environment]::NewLine)
        }

        $runUiAction = {
            param([string]$ActName)
            try {
                $out = & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $ccSelf -InstallPrefix $installFull -Action $ActName 2>&1
                & $refreshText
                if ($LASTEXITCODE -ne 0) {
                    [System.Windows.Forms.MessageBox]::Show(($out -join [Environment]::NewLine), "Tetherplane Action Failed", "OK", "Warning") | Out-Null
                }
            }
            catch {
                [System.Windows.Forms.MessageBox]::Show($_.Exception.Message, "Tetherplane Error", "OK", "Error") | Out-Null
            }
        }

        $buttons = @(
            @{ Text = "Start"; Action = "start"; X = 16 },
            @{ Text = "Stop"; Action = "stop"; X = 112 },
            @{ Text = "Restart"; Action = "restart"; X = 208 },
            @{ Text = "Reconcile"; Action = "reconcile"; X = 304 },
            @{ Text = "Verify"; Action = "verify"; X = 400 },
            @{ Text = "Refresh"; Action = "refresh"; X = 496 }
        )

        foreach ($b in $buttons) {
            $btn = New-Object System.Windows.Forms.Button
            $btn.Text = $b.Text
            $btn.Location = New-Object System.Drawing.Point($b.X, 326)
            $btn.Size = New-Object System.Drawing.Size(88, 36)
            $act = $b.Action
            if ($act -eq "refresh") {
                $btn.Add_Click({ & $refreshText })
            }
            else {
                $btn.Add_Click(({ param($s, $e) & $runUiAction $act }).GetNewClosure())
            }
            $form.Controls.Add($btn)
        }

        & $refreshText
        $null = $form.ShowDialog()
    }
}
