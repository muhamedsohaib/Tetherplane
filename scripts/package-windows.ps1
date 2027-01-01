param(
    [Parameter(Mandatory = $true)]
    [string]$OutputPath,
    [switch]$SkipBuild,
    [switch]$IncludeWindowless
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$repo = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$output = [IO.Path]::GetFullPath($OutputPath)

Import-Module (Join-Path $repo "packaging\windows\Tetherplane.Lifecycle.psm1") -Force

$script:PnpmCmd = Get-Command pnpm.cmd -ErrorAction SilentlyContinue
function Invoke-TetherplanePnpm {
    param([Parameter(ValueFromRemainingArguments = $true)][string[]]$ArgsList)
    if ($script:PnpmCmd) {
        & $script:PnpmCmd.Source @ArgsList
    }
    else {
        & corepack pnpm @ArgsList
    }
}

if (-not $SkipBuild) {
    Push-Location $repo
    try {
        cargo build --release -p tetherd
        if ($LASTEXITCODE -ne 0) { throw "cargo release build failed" }
        if ($IncludeWindowless) {
            Copy-Item -LiteralPath (Join-Path $repo "target\release\tetherd.exe") -Destination (Join-Path $repo "target\release\tetherd.console.tmp.exe") -Force
            cargo build --release -p tetherd --features windows-agentw
            if ($LASTEXITCODE -ne 0) { throw "cargo windowless release build failed" }
            Copy-Item -LiteralPath (Join-Path $repo "target\release\tetherd.exe") -Destination (Join-Path $repo "target\release\tetherdw.exe") -Force
            Move-Item -LiteralPath (Join-Path $repo "target\release\tetherd.console.tmp.exe") -Destination (Join-Path $repo "target\release\tetherd.exe") -Force
        }
        Invoke-TetherplanePnpm --filter @tetherplane/compact-mcp build
        if ($LASTEXITCODE -ne 0) { throw "Compact MCP build failed" }
        Invoke-TetherplanePnpm --filter @tetherplane/model-client build
        if ($LASTEXITCODE -ne 0) { throw "model client build failed" }
        Invoke-TetherplanePnpm --filter @tetherplane/relay build
        if ($LASTEXITCODE -ne 0) { throw "relay build failed" }
    }
    finally {
        Pop-Location
    }
}

$tetherd = Join-Path $repo "target\release\tetherd.exe"
$tetherdw = Join-Path $repo "target\release\tetherdw.exe"
$compactDist = Join-Path $repo "adapters\compact-mcp\dist\stdio-server.js"
$modelWorkerDist = Join-Path $repo "adapters\model-client\dist\worker-main.js"
$relayDist = Join-Path $repo "relay\dist\cli.js"
foreach ($required in @($tetherd, $compactDist, $modelWorkerDist, $relayDist)) {
    if (-not (Test-Path -LiteralPath $required -PathType Leaf)) {
        throw "release artifact is missing: $required"
    }
}

if (Test-Path -LiteralPath $output) {
    Remove-Item -LiteralPath $output -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $output | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $output "bin"),(Join-Path $output "launch"),(Join-Path $output "adapters"),(Join-Path $output "protocol\schemas") | Out-Null

Copy-Item -LiteralPath $tetherd -Destination (Join-Path $output "bin\tetherd.exe") -Force
if (Test-Path -LiteralPath $tetherdw -PathType Leaf) {
    Copy-Item -LiteralPath $tetherdw -Destination (Join-Path $output "bin\tetherdw.exe") -Force
}

$deployStage = Join-Path $repo "target\windows-package-deploy"
$compactDeploy = Join-Path $deployStage "compact-mcp"
$modelClientDeploy = Join-Path $deployStage "model-client"
$relayDeploy = Join-Path $deployStage "relay"
Remove-Item -LiteralPath $deployStage -Recurse -Force -ErrorAction SilentlyContinue

Push-Location $repo
try {
    Invoke-TetherplanePnpm --config.node-linker=hoisted --filter @tetherplane/compact-mcp deploy --legacy --prod "target\windows-package-deploy\compact-mcp"
    if ($LASTEXITCODE -ne 0) { throw "Compact MCP production deploy failed" }
    Invoke-TetherplanePnpm --config.node-linker=hoisted --filter @tetherplane/model-client deploy --legacy --prod "target\windows-package-deploy\model-client"
    if ($LASTEXITCODE -ne 0) { throw "model client production deploy failed" }
    Invoke-TetherplanePnpm --config.node-linker=hoisted --filter @tetherplane/relay deploy --legacy --prod "target\windows-package-deploy\relay"
    if ($LASTEXITCODE -ne 0) { throw "relay production deploy failed" }
}
finally {
    Pop-Location
}

Copy-TetherplaneTreeClean -SourceDir $compactDeploy -DestinationDir (Join-Path $output "adapters\compact-mcp")
Copy-TetherplaneTreeClean -SourceDir $modelClientDeploy -DestinationDir (Join-Path $output "adapters\model-client")
Copy-TetherplaneTreeClean -SourceDir $relayDeploy -DestinationDir (Join-Path $output "relay")
Remove-Item -LiteralPath $deployStage -Recurse -Force -ErrorAction SilentlyContinue

Copy-Item -LiteralPath (Join-Path $repo "scripts\release-smoke.mjs") -Destination (Join-Path $output "adapters\compact-mcp\smoke-six-tools.mjs") -Force
Copy-Item -Path (Join-Path $repo "protocol\schemas\*.json") -Destination (Join-Path $output "protocol\schemas") -Force
Copy-Item -LiteralPath (Join-Path $repo "packaging\windows\Tetherplane.Lifecycle.psm1") -Destination (Join-Path $output "launch\Tetherplane.Lifecycle.psm1") -Force
Copy-Item -LiteralPath (Join-Path $repo "packaging\windows\tetherplane-mcp.ps1") -Destination (Join-Path $output "launch\tetherplane-mcp.ps1") -Force
Copy-Item -LiteralPath (Join-Path $repo "packaging\windows\tetherplane-agent.ps1") -Destination (Join-Path $output "launch\tetherplane-agent.ps1") -Force
Copy-Item -LiteralPath (Join-Path $repo "packaging\windows\tetherplane-connection-control.ps1") -Destination (Join-Path $output "launch\tetherplane-connection-control.ps1") -Force
Copy-Item -LiteralPath (Join-Path $repo "scripts\install-windows.ps1") -Destination (Join-Path $output "install-windows.ps1") -Force
Copy-Item -LiteralPath (Join-Path $repo "scripts\update-windows.ps1") -Destination (Join-Path $output "update-windows.ps1") -Force
Copy-Item -LiteralPath (Join-Path $repo "scripts\provision-update-trust.ps1") -Destination (Join-Path $output "launch\provision-update-trust.ps1") -Force
Copy-Item -LiteralPath (Join-Path $repo "scripts\install-model-worker-windows.ps1") -Destination (Join-Path $output "install-model-worker-windows.ps1") -Force
Copy-Item -LiteralPath (Join-Path $repo "scripts\uninstall-windows.ps1") -Destination (Join-Path $output "uninstall-windows.ps1") -Force

foreach ($doc in @("README.md","SECURITY.md","CONTRIBUTING.md","LICENSE-MIT","LICENSE-APACHE")) {
    $source = Join-Path $repo $doc
    if (Test-Path -LiteralPath $source -PathType Leaf) {
        Copy-Item -LiteralPath $source -Destination (Join-Path $output $doc) -Force
    }
}

Push-Location $repo
try {
    $commit = (git rev-parse HEAD).Trim()
}
finally {
    Pop-Location
}

$manifestResult = New-TetherplanePackageManifest -PackageRoot $output -Version "0.1.0" -SourceCommit $commit
$verify = Test-TetherplanePackageIntegrity -PackageRoot $output -ExpectedManifestSha256 $manifestResult.ManifestSha256
if (-not $verify.Valid) {
    throw ("packaged output failed integrity self-check: " + ($verify.Errors -join "; "))
}

Write-Output "MANIFEST_SHA256=$($manifestResult.ManifestSha256)"
Write-Output "ARTIFACT_COUNT=$($manifestResult.ArtifactCount)"
Write-Output "TETHERPLANE_WINDOWS_PACKAGE_OK $output"
