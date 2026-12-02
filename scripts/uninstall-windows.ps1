param(
    [string]$InstallPrefix = (Join-Path $env:LOCALAPPDATA "Programs\Tetherplane"),
    [switch]$PurgeState,
    [string]$ScheduledTaskName = "Tetherplane Agent",
    [string]$TaskStorePath,
    [string]$RunRegistryPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run",
    [string]$StartupDir,
    [string[]]$ShortcutPaths = @(),
    [switch]$ReconcileLogon
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$install = [IO.Path]::GetFullPath($InstallPrefix)
$config = Join-Path $install "config\install.json"
$receipt = $null
if (Test-Path -LiteralPath $config -PathType Leaf) {
    $receipt = Get-Content -LiteralPath $config -Raw | ConvertFrom-Json
}

$lifecycleModule = Join-Path $install "launch\Tetherplane.Lifecycle.psm1"
if (-not (Test-Path -LiteralPath $lifecycleModule -PathType Leaf)) {
    $lifecycleModule = Join-Path (Split-Path -Path $PSScriptRoot -Parent) "packaging\windows\Tetherplane.Lifecycle.psm1"
}
$hasLifecycle = Test-Path -LiteralPath $lifecycleModule -PathType Leaf
if ($hasLifecycle) {
    Import-Module $lifecycleModule -Force
}

$stateDir = $null
$stateManaged = $false
$deviceId = $null
$effectiveTaskName = $ScheduledTaskName
$effectiveShortcuts = New-Object System.Collections.Generic.List[string]
if ($receipt) {
    if ($receipt.PSObject.Properties.Name -contains "state_dir" -and $receipt.state_dir) {
        $stateDir = [IO.Path]::GetFullPath([string]$receipt.state_dir)
    }
    $stateManaged = [bool]$receipt.state_created_by_installer
    if ($receipt.PSObject.Properties.Name -contains "device_id" -and $receipt.device_id) {
        $deviceId = [string]$receipt.device_id
    }
    if (-not $PSBoundParameters.ContainsKey("ScheduledTaskName") -and ($receipt.PSObject.Properties.Name -contains "scheduled_task") -and $receipt.scheduled_task) {
        $effectiveTaskName = [string]$receipt.scheduled_task
    }
    if ($receipt.PSObject.Properties.Name -contains "shortcut_paths") {
        foreach ($sc in @($receipt.shortcut_paths)) {
            if ($sc) { $effectiveShortcuts.Add([IO.Path]::GetFullPath([string]$sc)) }
        }
    }
}
foreach ($sc in @($ShortcutPaths)) {
    if ($sc) { $effectiveShortcuts.Add([IO.Path]::GetFullPath([string]$sc)) }
}

if ($hasLifecycle) {
    Stop-TetherplaneAuthoritativeAgent `
        -InstallPrefix $install `
        -StateDir $stateDir `
        -ScheduledTaskName $effectiveTaskName `
        -TaskStorePath $TaskStorePath `
        -DeviceId $deviceId `
        -IncludeCompeting `
        -WaitSeconds 12
}

$effectiveStartupDir = if ($StartupDir) { $StartupDir } else { [Environment]::GetFolderPath("Startup") }

if ($TaskStorePath) {
    if ($hasLifecycle) {
        # Remove canonical and redundant agent logon registrations in isolated test stores
        $null = Sync-TetherplaneLogonRegistrations `
            -InstallPrefix $install `
            -CanonicalTaskName "__TETHERPLANE_NONE__" `
            -TaskStorePath $TaskStorePath `
            -RunRegistryPath $RunRegistryPath `
            -StartupDir $effectiveStartupDir
    }
}
else {
    if ($receipt -and $receipt.scheduled_task) {
        $taskName = [string]$receipt.scheduled_task
        $task = Get-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
        if ($task) {
            Stop-ScheduledTask -TaskName $taskName -ErrorAction SilentlyContinue
            Unregister-ScheduledTask -TaskName $taskName -Confirm:$false
        }
    }
    if ($hasLifecycle -and (($receipt -and $receipt.scheduled_task) -or $ReconcileLogon)) {
        $null = Sync-TetherplaneLogonRegistrations `
            -InstallPrefix $install `
            -CanonicalTaskName "__TETHERPLANE_NONE__" `
            -RunRegistryPath $RunRegistryPath `
            -StartupDir $effectiveStartupDir
    }

    $modelWorkerRunKey = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run"
    $modelWorkerRunValue = "TetherplaneModelWorker"
    Remove-ItemProperty -Path $modelWorkerRunKey -Name $modelWorkerRunValue -ErrorAction SilentlyContinue

    $modelWorkerSupervisor = Join-Path $install "config\model-worker-supervisor.ps1"
    $modelWorkerMain = Join-Path $install "adapters\model-client\dist\worker-main.js"
    $modelWorkerProcesses =
        @(
            Get-CimInstance Win32_Process -ErrorAction SilentlyContinue |
            Where-Object {
                $name = [string]$_.Name
                $commandLine = [string]$_.CommandLine
                (
                    ($name -in @("powershell.exe", "pwsh.exe")) -and
                    ($commandLine.IndexOf($modelWorkerSupervisor, [System.StringComparison]::OrdinalIgnoreCase) -ge 0)
                ) -or (
                    ($name -eq "node.exe") -and
                    ($commandLine.IndexOf($modelWorkerMain, [System.StringComparison]::OrdinalIgnoreCase) -ge 0)
                )
            }
        )

    foreach ($process in $modelWorkerProcesses) {
        Stop-Process -Id $process.ProcessId -Force -ErrorAction SilentlyContinue
    }
}

foreach ($sc in @($effectiveShortcuts | Select-Object -Unique)) {
    if ($sc -and (Test-Path -LiteralPath $sc -PathType Leaf)) {
        Remove-Item -LiteralPath $sc -Force -ErrorAction SilentlyContinue
    }
}

if (Test-Path -LiteralPath $install) {
    Remove-Item -LiteralPath $install -Recurse -Force
}

if ($PurgeState) {
    if (-not $stateDir) {
        throw "cannot purge state without an install receipt"
    }
    if (-not $stateManaged) {
        throw "refusing to purge a state directory not created by the Tetherplane installer"
    }
    $root = [IO.Path]::GetPathRoot($stateDir)
    if ($stateDir -eq $root -or $stateDir.Length -le $root.Length + 3) {
        throw "refusing unsafe state purge path: $stateDir"
    }
    Remove-Item -LiteralPath $stateDir -Recurse -Force -ErrorAction SilentlyContinue
}

Write-Output "TETHERPLANE_UNINSTALL_OK $install"
