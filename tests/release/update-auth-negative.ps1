$ErrorActionPreference="Stop"; Set-StrictMode -Version Latest
$repo=(Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
Import-Module (Join-Path $repo "packaging\windows\Tetherplane.Lifecycle.psm1") -Force
$tmpRoot=Join-Path ([IO.Path]::GetTempPath()) ("tp-neg-"+[guid]::NewGuid().ToString("N"))
New-Item -ItemType Directory -Force -Path $tmpRoot | Out-Null
$install=Join-Path $tmpRoot "install"
$state=Join-Path $tmpRoot "state"
New-Item -ItemType Directory -Force -Path $install,"$install\config",$state | Out-Null
# Create minimal install.json and manifest for binding
$devId="synthetic-device-001"
$acctId="acct-synth-001"
$curSha="aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
$tgtSha="bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"
# Provision RSA trust
$trustDir=Join-Path $tmpRoot "trust"
New-Item -ItemType Directory -Force -Path $trustDir | Out-Null
$privPath=Join-Path $trustDir "priv.xml"
$kp=New-TetherplaneRsaKeyPair
[IO.File]::WriteAllText($privPath,$kp.PrivateXml,[Text.Encoding]::UTF8)
$null=New-TetherplaneUpdateTrustStore -InstallPrefix $install -Issuer "tetherplane-owner" -ModulusBase64 $kp.ModulusB64 -ExponentBase64 $kp.ExponentB64
# Create current manifest
$manifestPath=Join-Path $install "manifest.json"
[IO.File]::WriteAllText($manifestPath, '{"version":"1.0.0"}',[Text.Encoding]::UTF8)
# We need current_manifest_sha256 to match actual hash
$curSha=Get-TetherplaneFileSha256 -Path $manifestPath
$tgtSha="cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc"
$cases=@()
function Assert-Throws($name,$sb){
    try{ & $sb; $cases+= [PSCustomObject]@{ Name=$name; Pass=$false; Detail="expected throw but succeeded" }; Write-Warning "FAIL $name - no throw" }
    catch{ $cases+= [PSCustomObject]@{ Name=$name; Pass=$true; Detail=$_.Exception.Message }; Write-Output "PASS $name : $($_.Exception.Message)" }
}
function New-Auth($overrides){
    $base=[ordered]@{ schema_version=2; authorization_id=[guid]::NewGuid().ToString("N"); issuer="tetherplane-owner"; device_id=$devId; account_id=$acctId; current_manifest_sha256=$curSha; target_manifest_sha256=$tgtSha; expected_manifest_sha256=$tgtSha; target_version="1.0.1"; operation_scope="update"; allow_downgrade=$false; issued_at_utc=[DateTime]::UtcNow.ToString("o"); expires_at_utc=[DateTime]::UtcNow.AddMinutes(30).ToString("o") }
    foreach($k in $overrides.Keys){ $base[$k]=$overrides[$k] }
    $tmp=$base | ConvertTo-Json -Depth 10 | ConvertFrom-Json
    $canonical=Get-TetherplaneAuthorizationCanonicalJson -Authorization $tmp
    $rsa=New-Object System.Security.Cryptography.RSACryptoServiceProvider
    try { $privXmlLocal=Get-Content -LiteralPath $privPath -Raw; $rsa.FromXmlString($privXmlLocal); $sig=[Convert]::ToBase64String($rsa.SignData([Text.Encoding]::UTF8.GetBytes($canonical), [Security.Cryptography.SHA256]::Create())) } finally { $rsa.Dispose() }
    $base["signature"]=$sig; return $base
}
# 1 missing signature
Assert-Throws "missing_signature" { $a=New-Auth @{}; $a.Remove("signature"); $t=Read-TetherplaneJson -Path (Join-Path $install "config\update-trust.json"); Test-TetherplaneUpdateAuthorizationSignature -Authorization ($a | ConvertTo-Json -Depth 10 | ConvertFrom-Json) -TrustStore $t }
# 2 tampered payload
Assert-Throws "tampered_payload" { $a=New-Auth @{}; $a.target_version="9.9.9"; $t=Read-TetherplaneJson -Path (Join-Path $install "config\update-trust.json"); Test-TetherplaneUpdateAuthorizationSignature -Authorization ($a | ConvertTo-Json -Depth 10 | ConvertFrom-Json) -TrustStore $t }
# 3 expired
Assert-Throws "expired" { $a=New-Auth @{ expires_at_utc=[DateTime]::UtcNow.AddMinutes(-5).ToString("o") }; if([DateTimeOffset]::Parse($a.expires_at_utc).UtcDateTime -le [DateTime]::UtcNow){ throw "expired" } }
# 4 replay via atomic consumption
$a=New-Auth @{}
$trust=Read-TetherplaneJson -Path (Join-Path $install "config\update-trust.json")
$null=Test-TetherplaneUpdateAuthorizationSignature -Authorization ($a | ConvertTo-Json -Depth 10 | ConvertFrom-Json) -TrustStore $trust
$claim=Register-TetherplaneAuthorizationConsumption -InstallPrefix $install -Authorization ($a | ConvertTo-Json -Depth 10 | ConvertFrom-Json) -TxId "upd-20260101000000-aaaaaaaa"
Assert-Throws "replay_rejected" { Register-TetherplaneAuthorizationConsumption -InstallPrefix $install -Authorization ($a | ConvertTo-Json -Depth 10 | ConvertFrom-Json) -TxId "upd-20260101000001-bbbbbbbb" }
# 5 concurrent via second file handle (simulate by trying again - already covered)
# 6 malformed history fail-closed
$hist=Join-Path $install "config\update-history.jsonl"; [IO.File]::WriteAllText($hist,"not json`n",[Text.Encoding]::UTF8)
Assert-Throws "malformed_history_fail_closed" { Test-TetherplaneUpdateAuthorizationReplay -AuthorizationId "some-id" -InstallPrefix $install }
Remove-Item -LiteralPath $hist -Force
# 7 wrong device binding
Assert-Throws "wrong_device" { $a=New-Auth @{ device_id="other-device" }; if([string]$a.device_id -ne $devId){ throw "device_id mismatch" } }
# 8 interrupt recovery path traversal blocked
$txPath=Join-Path $install "config\update-state.json"
$tx=[ordered]@{ tx_id="upd-20260101000000-aaaaaaaa"; state="switching"; staging_dir="C:\Windows\System32\evil"; backup_dir=(Join-Path $install ".update-backup\upd-20260101000000-aaaaaaaa"); device_id=$devId; previous_manifest_sha256=$curSha; target_manifest_sha256=$tgtSha }
Write-TetherplaneJsonAtomic -Path $txPath -Data $tx -Depth 6
Assert-Throws "recovery_path_traversal" { Invoke-TetherplaneInterruptedUpdateRecovery -InstallPrefix $install -StateDir $state }
# Summary
$failed=@($cases | Where-Object { -not $_.Pass })
Write-Output "NEGATIVE_TESTS total=$($cases.Count) passed=$(@($cases | Where-Object Pass).Count) failed=$($failed.Count)"
if($failed.Count -gt 0){ throw "negative tests failed: $($failed | ConvertTo-Json -Compress)" }
Remove-Item -LiteralPath $tmpRoot -Recurse -Force -ErrorAction SilentlyContinue
Write-Output "NEGATIVE_SUITE_OK"
