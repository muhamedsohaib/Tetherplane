param(
    [switch]$PreferWindowless
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$root = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$tetherdConsole = Join-Path $root "bin\tetherd.exe"
$tetherdWindowless = Join-Path $root "bin\tetherdw.exe"
$tetherd = $tetherdConsole
if ($PreferWindowless -and (Test-Path -LiteralPath $tetherdWindowless -PathType Leaf)) {
    $tetherd = $tetherdWindowless
}
elseif (-not (Test-Path -LiteralPath $tetherd -PathType Leaf) -and (Test-Path -LiteralPath $tetherdWindowless -PathType Leaf)) {
    $tetherd = $tetherdWindowless
}

$argsPath = Join-Path $root "config\agent-args.json"
$receiptPath = Join-Path $root "config\install.json"
$manifestPath = Join-Path $root "manifest.json"
$lifecycleModule = Join-Path $PSScriptRoot "Tetherplane.Lifecycle.psm1"
$hasLifecycle = Test-Path -LiteralPath $lifecycleModule -PathType Leaf
if ($hasLifecycle) {
    Import-Module $lifecycleModule -Force
}

if (-not (Test-Path -LiteralPath $tetherd -PathType Leaf)) {
    throw "tetherd binary not found: $tetherd"
}
if (-not (Test-Path -LiteralPath $argsPath -PathType Leaf)) {
    throw "agent arguments file not found: $argsPath"
}

$rawArgs = Get-Content -LiteralPath $argsPath -Raw | ConvertFrom-Json
if ($rawArgs -is [string]) {
    $arguments = @([string]$rawArgs)
}
else {
    $arguments = @($rawArgs | ForEach-Object { [string]$_ })
}

$stateDir = $null
$credFile = $null
for ($i = 0; $i -lt $arguments.Count; $i++) {
    if ($arguments[$i] -eq "--state-dir" -and ($i + 1) -lt $arguments.Count) {
        $stateDir = $arguments[$i + 1]
    }
    elseif ($arguments[$i] -eq "--device-credential-file" -and ($i + 1) -lt $arguments.Count) {
        $credFile = $arguments[$i + 1]
    }
}

$hasInstallReceipt = Test-Path -LiteralPath $receiptPath -PathType Leaf
$taskName = "Tetherplane Agent"
if ($hasInstallReceipt) {
    try {
        $receipt = Get-Content -LiteralPath $receiptPath -Raw | ConvertFrom-Json
        if (-not $stateDir -and ($receipt.PSObject.Properties.Name -contains "state_dir")) {
            $stateDir = [string]$receipt.state_dir
        }
        if ($receipt.PSObject.Properties.Name -contains "scheduled_task" -and $receipt.scheduled_task) {
            $taskName = [string]$receipt.scheduled_task
        }
    }
    catch {
        Write-Warning "Failed to read install.json: $($_.Exception.Message)"
    }
}

$taskStorePath = if ($env:TETHERPLANE_TASK_STORE_PATH) { $env:TETHERPLANE_TASK_STORE_PATH } else { $null }
$installLockPath = Join-Path $root "config\agent.instance.lock"

$mutex = $null
$mutexAcquired = $false
if ($hasLifecycle) {
    $mutexName = Get-TetherplaneSupervisorMutexName -InstallPrefix $root -StateDir $stateDir
    $createdNew = $false
    $mutex = New-Object System.Threading.Mutex($false, $mutexName, [ref]$createdNew)
    try {
        $mutexAcquired = $mutex.WaitOne(0)
    }
    catch [System.Threading.AbandonedMutexException] {
        $mutexAcquired = $true
    }
    if (-not $mutexAcquired) {
        Write-Warning "Tetherplane agent supervisor is already active for $root"
        $mutex.Dispose()
        exit 0
    }
}

try {
    if ($hasLifecycle -and $hasInstallReceipt) {
        $env:TETHERPLANE_INSTANCE_LOCK_PATH = $installLockPath
    }

    $minimumDelaySeconds = 2
    $maximumDelaySeconds = 60
    $restartDelaySeconds = $minimumDelaySeconds

    while ($true) {
        if ($hasLifecycle -and $hasInstallReceipt) {
            $null = Invoke-TetherplaneInterruptedUpdateRecovery `
                -InstallPrefix $root `
                -StateDir $stateDir `
                -ScheduledTaskName $taskName `
                -TaskStorePath $taskStorePath `
                -CalledFromSupervisor

            if (Test-Path -LiteralPath $manifestPath -PathType Leaf) {
                $crit = Test-TetherplaneCriticalIntegrity -InstallPrefix $root
                if (-not $crit.Valid) {
                    throw ("Tetherplane supervisor refused to start corrupted install: " + ($crit.Errors -join "; "))
                }
            }
        }

        $startedAt = Get-Date
        if ($env:TETHERPLANE_AGENT_STDERR_LOG) {
            $errLogDir = Split-Path -Path $env:TETHERPLANE_AGENT_STDERR_LOG -Parent
            if ($errLogDir -and -not (Test-Path -LiteralPath $errLogDir)) {
                New-Item -ItemType Directory -Force -Path $errLogDir | Out-Null
            }
            $childProc = Start-Process -FilePath $tetherd -ArgumentList $arguments -NoNewWindow -PassThru -RedirectStandardError $env:TETHERPLANE_AGENT_STDERR_LOG
            $childProc.WaitForExit()
            $exitCode = [int]$childProc.ExitCode
        }
        else {
            & $tetherd @arguments
            $exitCode = if ($null -ne $LASTEXITCODE) { [int]$LASTEXITCODE } else { 0 }
        }
        $runtimeSeconds = ((Get-Date) - $startedAt).TotalSeconds

        if ($exitCode -eq 3 -and $hasLifecycle) {
            $lockInfo = Get-TetherplaneAgentLockInfo -StateDir $stateDir -InstanceLockPath $installLockPath
            if ($lockInfo.Alive) {
                Write-Warning "tetherd exited with code 3 (instance lock held by PID $($lockInfo.Pid)); exiting duplicate supervisor."
                break
            }
        }

        if ($exitCode -eq 4) {
            $credMtime = if ($credFile -and (Test-Path -LiteralPath $credFile -PathType Leaf)) {
                (Get-Item -LiteralPath $credFile).LastWriteTimeUtc
            }
            else {
                $null
            }
            Write-Warning "tetherd exited with code 4 (fatal authentication failure); holding 60s backoff unless credential file updates."
            $waited = 0
            while ($waited -lt $maximumDelaySeconds) {
                Start-Sleep -Seconds 2
                $waited += 2
                if ($credFile -and (Test-Path -LiteralPath $credFile -PathType Leaf)) {
                    $nowMtime = (Get-Item -LiteralPath $credFile).LastWriteTimeUtc
                    if ($null -eq $credMtime -or $nowMtime -ne $credMtime) {
                        break
                    }
                }
            }
            $restartDelaySeconds = $minimumDelaySeconds
            continue
        }

        Start-Sleep -Seconds $restartDelaySeconds

        if ($runtimeSeconds -ge 60) {
            $restartDelaySeconds = $minimumDelaySeconds
        }
        else {
            $restartDelaySeconds = [Math]::Min(
                $restartDelaySeconds * 2,
                $maximumDelaySeconds
            )
        }
    }
}
finally {
    if ($mutex) {
        if ($mutexAcquired) {
            try { $mutex.ReleaseMutex() } catch {}
        }
        $mutex.Dispose()
    }
}
