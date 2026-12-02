param(
    [Parameter(Mandatory=$true)][string]$InstallPrefix,
    [string]$Issuer="tetherplane-owner",
    [string]$PrivateKeyOutPath,
    [switch]$Force
)
$ErrorActionPreference="Stop"; Set-StrictMode -Version Latest
$install=[IO.Path]::GetFullPath($InstallPrefix)
$lifecycle=Join-Path $install "launch\Tetherplane.Lifecycle.psm1"
if(-not (Test-Path -LiteralPath $lifecycle -PathType Leaf)){ $lifecycle=Join-Path (Split-Path $PSScriptRoot -Parent) "packaging\windows\Tetherplane.Lifecycle.psm1" }
Import-Module $lifecycle -Force
$trustPath=Join-Path $install "config\update-trust.json"
if((Test-Path -LiteralPath $trustPath -PathType Leaf) -and -not $Force){ throw "trust store already exists at $trustPath (use -Force to rotate)" }
$kp=New-TetherplaneRsaKeyPair -KeySize 2048
$null=New-TetherplaneUpdateTrustStore -InstallPrefix $install -Issuer $Issuer -ModulusBase64 $kp.ModulusB64 -ExponentBase64 $kp.ExponentB64
if($PrivateKeyOutPath){
    $full=[IO.Path]::GetFullPath($PrivateKeyOutPath)
    $dir=Split-Path $full -Parent; if($dir -and -not (Test-Path -LiteralPath $dir)){ New-Item -ItemType Directory -Force -Path $dir | Out-Null }
    [IO.File]::WriteAllText($full,$kp.PrivateXml,[Text.Encoding]::UTF8)
    Write-Output "PRIVATE_KEY_WRITTEN $full — store offline outside agent authority; never deploy to device"
} else {
    Write-Warning "No -PrivateKeyOutPath — private key not persisted. Re-run with path to retain signing authority."
}
Write-Output "TRUST_PROVISIONED issuer=$Issuer trust=$trustPath algorithm=rsa-pkcs1-sha256"
