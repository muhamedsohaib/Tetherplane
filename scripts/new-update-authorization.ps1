param(
    [Parameter(Mandatory=$true)][string]$PrivateKeyXmlPath,
    [Parameter(Mandatory=$true)][string]$Issuer,
    [Parameter(Mandatory=$true)][string]$DeviceId,
    [Parameter(Mandatory=$true)][string]$AccountId,
    [Parameter(Mandatory=$true)][string]$TargetVersion,
    [Parameter(Mandatory=$true)][string]$CurrentManifestSha256,
    [Parameter(Mandatory=$true)][string]$TargetManifestSha256,
    [Parameter(Mandatory=$true)][string]$ExpectedManifestSha256,
    [string]$OperationScope="update",
    [bool]$AllowDowngrade=$false,
    [string]$AuthorizationId=([guid]::NewGuid().ToString("N")),
    [int]$TtlMinutes=60,
    [string]$OutputPath
)
$ErrorActionPreference="Stop"; Set-StrictMode -Version Latest
if(-not (Test-Path -LiteralPath $PrivateKeyXmlPath -PathType Leaf)){ throw "signing private key not found at $PrivateKeyXmlPath - signing authority must be outside agent execution" }
$privXml=Get-Content -LiteralPath $PrivateKeyXmlPath -Raw
Import-Module (Join-Path (Split-Path $PSScriptRoot -Parent) "packaging\windows\Tetherplane.Lifecycle.psm1") -Force
$now=[DateTime]::UtcNow
$auth=[ordered]@{
    schema_version=2
    authorization_id=$AuthorizationId
    issuer=$Issuer
    device_id=$DeviceId
    account_id=$AccountId
    current_manifest_sha256=$CurrentManifestSha256.ToLowerInvariant()
    target_manifest_sha256=$TargetManifestSha256.ToLowerInvariant()
    expected_manifest_sha256=$ExpectedManifestSha256.ToLowerInvariant()
    target_version=$TargetVersion
    operation_scope=$OperationScope
    allow_downgrade=$AllowDowngrade
    issued_at_utc=$now.ToString("o")
    expires_at_utc=$now.AddMinutes($TtlMinutes).ToString("o")
}
$tmp=$auth | ConvertTo-Json -Depth 10 | ConvertFrom-Json
$canonical=Get-TetherplaneAuthorizationCanonicalJson -Authorization $tmp
$rsa=New-Object System.Security.Cryptography.RSACryptoServiceProvider
$rsa.PersistKeyInCsp=$false
try{
    $rsa.FromXmlString($privXml)
    $sig=[Convert]::ToBase64String($rsa.SignData([Text.Encoding]::UTF8.GetBytes($canonical), [Security.Cryptography.SHA256]::Create()))
} finally { $rsa.Dispose() }
$auth["signature"]=$sig
if($OutputPath){ Write-TetherplaneJsonAtomic -Path $OutputPath -Data $auth -Depth 10; Write-Output $OutputPath } else { $auth | ConvertTo-Json -Depth 10 }
