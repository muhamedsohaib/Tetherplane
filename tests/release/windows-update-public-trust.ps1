$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest
$repo = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$module = Join-Path $repo "packaging\windows\Tetherplane.Lifecycle.psm1"
Import-Module $module -Force
$root = Join-Path ([IO.Path]::GetTempPath()) ("tp-public-trust-test-" + [guid]::NewGuid().ToString("N"))
$utf8 = New-Object Text.UTF8Encoding($false)
function Expect-Rejected([scriptblock]$Operation, [string]$Label) {
    $rejected = $false
    try { & $Operation | Out-Null } catch { $rejected = $true }
    if (-not $rejected) { throw "$Label unexpectedly accepted" }
    Write-Output ("PASS " + $Label)
}
try {
    $null = New-Item -ItemType Directory -Path $root
    $signer = Join-Path $root "external-test-signer"
    $install = Join-Path $root "managed-fixture"
    $config = Join-Path $install "config"
    $launch = Join-Path $install "launch"
    $null = New-Item -ItemType Directory -Path $config,$launch -Force
    Protect-TetherplanePrivatePath -Path $root -IsDirectory
    Copy-Item -LiteralPath $module -Destination (Join-Path $launch "Tetherplane.Lifecycle.psm1")
    [IO.File]::WriteAllText((Join-Path $config "install.json"), '{"device_id":"fixture-device"}', $utf8)
    $generator = Join-Path $repo "scripts\new-update-signing-key.ps1"
    $provision = Join-Path $repo "scripts\provision-update-trust.ps1"
    $sign = Join-Path $repo "scripts\new-update-authorization.ps1"
    if ($null -ne (Get-TetherplaneUpdateTrust -InstallPrefix $install)) {
        throw "new fixture unexpectedly has update trust"
    }
    Write-Output "PASS no default update trust"
    & $generator -OutputDirectory $signer -Issuer "fixture-owner"
    $public = Join-Path $signer "public-key.json"
    $private = Join-Path $signer "private-key.xml"
    $privateAcl = Test-TetherplaneDirectoryAcl -Path $private -Kind "SecretFile"
    if (-not $privateAcl.Valid) { throw "fixture signing key ACL failed" }
    & $provision -InstallPrefix $install -PublicKeyPath $public
    $trustPath = Join-Path $config "update-trust.json"
    $trust = Get-TetherplaneUpdateTrust -InstallPrefix $install
    $stored = [IO.File]::ReadAllText($trustPath)
    if ($stored -match '(?i)private|hmac|<D>|<P>|<Q>' -or (Test-Path -LiteralPath (Join-Path $config "update-trust-private.log"))) {
        throw "private signing material in managed fixture"
    }
    Write-Output "PASS public-only trust and private signer ACL"
    $before = (Get-FileHash -LiteralPath $trustPath).Hash
    Expect-Rejected { & $provision -InstallPrefix $install -PublicKeyPath $public } "unapproved trust replacement"
    $lock = Join-Path $config "update.lock"
    [IO.File]::WriteAllText($lock, "synthetic active transaction", $utf8)
    Expect-Rejected { & $provision -InstallPrefix $install -PublicKeyPath $public -Force } "active transaction blocks rotation"
    Remove-Item -LiteralPath $lock
    $bad = Join-Path $root "not-public-only.json"
    $obj = Read-TetherplaneJson -Path $public
    $obj | Add-Member -NotePropertyName "private_key" -NotePropertyValue "synthetic-rejection-marker"
    Write-TetherplaneJsonAtomic -Path $bad -Data $obj -Depth 3
    Expect-Rejected { & $provision -InstallPrefix $install -PublicKeyPath $bad -Force } "private field rejected"
    if ((Get-FileHash -LiteralPath $trustPath).Hash -ne $before) { throw "failed rotation changed trust" }
    $authPath = Join-Path $root "signed-update.json"
    & $sign -PrivateKeyXmlPath $private -Issuer "fixture-owner" -DeviceId "fixture-device" -AccountId "fixture-account" -TargetVersion "0.1.1" -CurrentManifestSha256 ("1" * 64) -TargetManifestSha256 ("2" * 64) -ExpectedManifestSha256 ("2" * 64) -OutputPath $authPath | Out-Null
    $auth = Read-TetherplaneJson -Path $authPath
    if (-not (Test-TetherplaneUpdateAuthorizationSignature -Authorization $auth -TrustStore $trust)) {
        throw "external signature rejected"
    }
    Write-Output "PASS externally signed authorization"
    $auth.device_id = "wrong-fixture-device"
    Expect-Rejected { Test-TetherplaneUpdateAuthorizationSignature -Authorization $auth -TrustStore $trust } "tampered signed authorization"
    $legacy = Join-Path $config "update-trust-private.log"
    [IO.File]::WriteAllText($legacy, "synthetic legacy file marker", $utf8)
    Expect-Rejected { Get-TetherplaneUpdateTrust -InstallPrefix $install } "legacy local key blocks updates"
    Expect-Rejected { & $provision -InstallPrefix $install -PublicKeyPath $public -Force } "legacy local key blocks rotation"
    if ((Get-FileHash -LiteralPath $trustPath).Hash -ne $before) { throw "legacy rejection changed trust" }
    Write-Output "WINDOWS_EXTERNAL_UPDATE_TRUST_OK"
}
finally {
    if (Test-Path -LiteralPath $root) { Remove-Item -LiteralPath $root -Recurse -Force }
}
