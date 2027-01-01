param(
    [Parameter(Mandatory=$true)][string]$OutputDirectory,
    [string]$Issuer = "tetherplane-owner"
)
# Run this on a separate trusted signing computer, outside managed-agent authority.
# The private key must never be transferred to an agent installation.
$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest
if ($Issuer -notmatch '^[A-Za-z0-9][A-Za-z0-9._:-]{0,127}$') {
    throw "invalid issuer"
}
Import-Module (Join-Path (Split-Path $PSScriptRoot -Parent) "packaging\windows\Tetherplane.Lifecycle.psm1") -Force
$root = [IO.Path]::GetFullPath($OutputDirectory)
if (Test-Path -LiteralPath $root) { throw "use a fresh signing directory" }
$null = New-Item -ItemType Directory -Path $root
Test-TetherplaneNoReparsePoint -Path $root
Protect-TetherplanePrivatePath -Path $root -IsDirectory
$privatePath = Join-Path $root "private-key.xml"
$publicPath = Join-Path $root "public-key.json"
$rsa = New-Object System.Security.Cryptography.RSACryptoServiceProvider(3072)
$rsa.PersistKeyInCsp = $false
try {
    $utf8 = New-Object Text.UTF8Encoding($false)
    $privateBytes = $utf8.GetBytes($rsa.ToXmlString($true))
    $stream = [IO.File]::Open($privatePath, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
    try {
        $stream.Write($privateBytes, 0, $privateBytes.Length)
        $stream.Flush($true)
    }
    finally {
        $stream.Dispose()
        [Array]::Clear($privateBytes, 0, $privateBytes.Length)
    }
    Protect-TetherplanePrivatePath -Path $privatePath
    $public = $rsa.ExportParameters($false)
    $key = [ordered]@{
        issuer = $Issuer
        algorithm = "rsa-pkcs1-sha256"
        modulus_base64 = [Convert]::ToBase64String($public.Modulus)
        exponent_base64 = [Convert]::ToBase64String($public.Exponent)
    }
    Write-TetherplaneJsonAtomic -Path $publicPath -Data $key -Depth 3
}
finally {
    $rsa.Dispose()
}
Write-Output "SIGNING_KEY_CREATED: transfer only public-key.json to the managed device"
