param(
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$repo = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$packageScript = Join-Path $repo "scripts\package-windows.ps1"

if (-not $SkipBuild) {
    Push-Location $repo
    try {
        & cargo build --release -p tetherd
        if ($LASTEXITCODE -ne 0) { throw "release tetherd build failed" }
    } finally {
        Pop-Location
    }
}

$root = Join-Path ([IO.Path]::GetTempPath()) ("tp-pkg-integrity-" + [guid]::NewGuid().ToString("N"))
$stage = Join-Path $root "package"

try {
    New-Item -ItemType Directory -Force -Path $root | Out-Null
    & powershell.exe -NoProfile -NonInteractive -ExecutionPolicy Bypass -File $packageScript -OutputPath $stage -SkipBuild
    if ($LASTEXITCODE -ne 0) {
        throw "package-windows.ps1 failed with exit code $LASTEXITCODE"
    }

    $manifestPath = Join-Path $stage "manifest.json"
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        throw "manifest.json missing"
    }
    $manifest = Get-Content -LiteralPath $manifestPath -Raw | ConvertFrom-Json

    if (-not ($manifest.PSObject.Properties.Name -contains "manifest_version") -or [int]$manifest.manifest_version -lt 2) {
        throw "manifest.json missing manifest_version >= 2"
    }
    if (-not ($manifest.PSObject.Properties.Name -contains "artifacts") -or @($manifest.artifacts).Count -eq 0) {
        throw "manifest.json is missing expected artifact hashes (artifacts list)"
    }
    if (-not ($manifest.PSObject.Properties.Name -contains "required_artifacts") -or @($manifest.required_artifacts).Count -eq 0) {
        throw "manifest.json is missing required_artifacts"
    }

    $sumsPath = Join-Path $stage "SHA256SUMS.txt"
    if (-not (Test-Path -LiteralPath $sumsPath -PathType Leaf)) {
        throw "SHA256SUMS.txt missing from packaged output"
    }

    $shaMap = @{}
    foreach ($entry in @($manifest.artifacts)) {
        if (-not $entry.path -or -not ($entry.sha256 -match "^[0-9a-f]{64}$")) {
            throw "invalid artifact hash entry in manifest.json: $($entry | ConvertTo-Json -Compress)"
        }
        $shaMap[[string]$entry.path] = $entry
        $artifactFile = Join-Path $stage ([string]$entry.path).Replace('/', '\')
        if (-not (Test-Path -LiteralPath $artifactFile -PathType Leaf)) {
            throw "hashed artifact missing on disk: $($entry.path)"
        }
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $artifactFile).Hash.ToLowerInvariant()
        if ($actual -ne $entry.sha256.ToLowerInvariant()) {
            throw "hash mismatch for $($entry.path): expected $($entry.sha256) got $actual"
        }
    }

    foreach ($req in @(
        "bin/tetherd.exe",
        "adapters/compact-mcp/dist/stdio-server.js",
        "protocol/schemas/result.schema.json",
        "launch/tetherplane-mcp.ps1",
        "launch/tetherplane-agent.ps1",
        "launch/tetherplane-connection-control.ps1",
        "launch/Tetherplane.Lifecycle.psm1",
        "install-windows.ps1",
        "update-windows.ps1",
        "uninstall-windows.ps1"
    )) {
        if (-not $shaMap.ContainsKey($req)) {
            throw "required artifact not hashed in manifest.json: $req"
        }
    }

    Write-Output "PACKAGE_INTEGRITY_TEST_PASS count=$($shaMap.Count)"
}
finally {
    Remove-Item -LiteralPath $root -Recurse -Force -ErrorAction SilentlyContinue
}
