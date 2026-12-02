param(
    [string]$TetherdPath = (Join-Path (Split-Path (Split-Path $PSScriptRoot -Parent) -Parent) "target\release\tetherd.exe"),
    [string]$ExpectedBinarySha256
)
$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest
$repo = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
Import-Module (Join-Path $repo "packaging\windows\Tetherplane.Lifecycle.psm1") -Force
$source = (Resolve-Path -LiteralPath $TetherdPath).Path
$sha = (Get-FileHash -LiteralPath $source).Hash
if ($ExpectedBinarySha256 -and $sha -ne $ExpectedBinarySha256) { throw "Fixture executable hash mismatch" }
$root = Join-Path ([IO.Path]::GetTempPath()) ("tp-native-validation-" + [guid]::NewGuid().ToString("N"))
$utf8 = New-Object Text.UTF8Encoding($false)
try {
    $bin = Join-Path $root "bin"
    $state = Join-Path $root "state-not-created"
    $allow = Join-Path $root "allowed"
    New-Item -ItemType Directory -Path $bin,$allow -Force | Out-Null
    $exe = Join-Path $bin "tetherd.exe"
    Copy-Item -LiteralPath $source -Destination $exe
    $manifest = [pscustomobject]@{
        node_runtime_required = $false
        min_windows_build = 10240
        artifacts = @([pscustomobject]@{ path = "bin/tetherd.exe"; sha256 = $sha; size_bytes = (Get-Item -LiteralPath $exe).Length })
    }
    $manifestPath = Join-Path $root "manifest.json"
    [IO.File]::WriteAllText($manifestPath, ($manifest | ConvertTo-Json -Depth 5), $utf8)
    $argsPath = Join-Path $root "args.json"
    function Set-Args([string[]]$Values) {
        [IO.File]::WriteAllText($argsPath, (ConvertTo-Json -InputObject $Values -Compress), $utf8)
    }
    function Verify([bool]$Expected, [string]$Label) {
        $before = (Get-FileHash -LiteralPath $argsPath).Hash
        $result = Test-TetherplaneCompatibility -PackageRoot $root -AgentArgumentsFile $argsPath -StateDir $state
        if ($result.Valid -ne $Expected) { throw "$Label unexpected compatibility result: $($result.Errors -join '; ')" }
        if ((Get-FileHash -LiteralPath $argsPath).Hash -ne $before) { throw "$Label modified input arguments" }
        if (Test-Path -LiteralPath $state) { throw "$Label created live state" }
        Write-Output ("PASS " + $Label)
    }
    Set-Args @("--stdio-rpc","--allow",$allow,"--state-dir",$state)
    Verify $true "valid native configuration"
    Set-Args @("--stdio-rpc","--allow",$allow,"--state-dir",$state,"--invalid-fixture-option")
    Verify $false "unknown option rejected by executable"
    Set-Args @("--stdio-rpc","--allow",$allow,"--state-dir",$state)
    $wrong = $manifest | ConvertTo-Json -Depth 5 | ConvertFrom-Json
    $wrong.artifacts[0].sha256 = "0" * 64
    [IO.File]::WriteAllText($manifestPath, ($wrong | ConvertTo-Json -Depth 5), $utf8)
    Verify $false "unverified candidate hash rejected"
    Remove-Item -LiteralPath $manifestPath
    Verify $false "missing candidate manifest rejected"
    if ((Get-FileHash -LiteralPath $source).Hash -ne $sha) { throw "Source executable was modified" }
    Write-Output "WINDOWS_NATIVE_CONFIG_VALIDATION_OK"
}
finally {
    if (Test-Path -LiteralPath $root) { Remove-Item -LiteralPath $root -Recurse -Force }
}
