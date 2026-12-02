param(
    [Parameter(Mandatory=$true)][string]$InstallPrefix,
    [Parameter(Mandatory=$true)][string]$PublicKeyPath,
    [switch]$Force
)
$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$install = [IO.Path]::GetFullPath($InstallPrefix)
$lifecycle = Join-Path $install "launch\Tetherplane.Lifecycle.psm1"
if (-not (Test-Path -LiteralPath $lifecycle -PathType Leaf)) {
    throw "installed lifecycle module is required"
}
Import-Module $lifecycle -Force

$config = Join-Path $install "config"
if (-not (Test-Path -LiteralPath (Join-Path $config "install.json") -PathType Leaf)) {
    throw "existing installation receipt is required"
}
Test-TetherplaneNoReparsePoint -Path $config
$trustPath = Join-Path $config "update-trust.json"
$legacyPath = Join-Path $config "update-trust-private.log"
if (Test-Path -LiteralPath (Join-Path $config "update.lock")) {
    throw "an update transaction is active; trust provisioning is blocked"
}
if (Test-Path -LiteralPath $trustPath) { Test-TetherplaneNoReparsePoint -Path $trustPath }
if (Test-Path -LiteralPath $legacyPath) {
    throw "legacy local signing key detected; an owner must remove the old key securely and authorize a new external signing key before provisioning"
}
if ((Test-Path -LiteralPath $trustPath) -and -not $Force) {
    throw "trust store already exists; explicit -Force is required for authorized rotation"
}
$keyPath = (Resolve-Path -LiteralPath $PublicKeyPath).Path
Test-TetherplaneNoReparsePoint -Path $keyPath
if ((Get-Item -LiteralPath $keyPath).Length -gt 32768) {
    throw "public key document exceeds size limit"
}
$key = Read-TetherplaneJson -Path $keyPath
$fields = @($key.PSObject.Properties.Name | Sort-Object)
$expected = @("algorithm", "exponent_base64", "issuer", "modulus_base64")
if (($fields -join ",") -ne ($expected -join ",")) {
    throw "expected public-only RSA key document"
}
if ($key.issuer -isnot [string] -or $key.issuer -notmatch '^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$' -or
    $key.algorithm -cne "rsa-pkcs1-sha256") {
    throw "invalid update trust issuer or algorithm"
}
$rsa = New-Object System.Security.Cryptography.RSACryptoServiceProvider
$rsa.PersistKeyInCsp = $false
try {
    $parameters = New-Object System.Security.Cryptography.RSAParameters
    $parameters.Modulus = [Convert]::FromBase64String([string]$key.modulus_base64)
    $parameters.Exponent = [Convert]::FromBase64String([string]$key.exponent_base64)
    $rsa.ImportParameters($parameters)
    if ($rsa.KeySize -lt 2048 -or -not $rsa.PublicOnly) {
        throw "a public-only RSA key of at least 2048 bits is required"
    }
    $public = $rsa.ExportParameters($false)
    $null = New-TetherplaneUpdateTrustStore -InstallPrefix $install -Issuer ([string]$key.issuer) -ModulusBase64 ([Convert]::ToBase64String($public.Modulus)) -ExponentBase64 ([Convert]::ToBase64String($public.Exponent))
}
finally {
    $rsa.Dispose()
}
Write-Output "UPDATE_PUBLIC_TRUST_PROVISIONED"
