param([Parameter(Mandatory=$true)][string]$OutputRoot)
$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest
$repo = (Resolve-Path (Join-Path $PSScriptRoot "..\..")).Path
$module = Join-Path $repo "packaging\windows\Tetherplane.Lifecycle.psm1"
Import-Module $module -Force
if (Test-Path -LiteralPath $OutputRoot) { throw "test output must be new" }
New-Item -ItemType Directory -Path $OutputRoot | Out-Null
$root = (Resolve-Path -LiteralPath $OutputRoot).Path
$script:results = @()
$utf8 = New-Object Text.UTF8Encoding($false)
function Check([bool]$Value,[string]$Message) { if (-not $Value) { throw $Message } }
function Record([string]$Name,[scriptblock]$Action) {
    try { & $Action; $script:results += @{name=$Name;status="PASS"}; Write-Output "PASS $Name" }
    catch { $script:results += @{name=$Name;status="FAIL";error=$_.Exception.Message}; Write-Output "FAIL $Name : $($_.Exception.Message)" }
    Write-TetherplaneJsonAtomic -Path (Join-Path $root "results.json") -Data @{classification="ISOLATED_UPDATE_JOURNAL_RECOVERY";tests=$script:results} -Depth 7
}
function New-Lab([string]$Name) {
    $p=Join-Path $root $Name
    $install=Join-Path $p "install"
    $config=Join-Path $install "config"
    $state=Join-Path $p "state"
    New-Item -ItemType Directory -Path $p,$install,$config,$state | Out-Null
    $manifest=Join-Path $install "manifest.json"
    [IO.File]::WriteAllText($manifest,'{"version":"1.0.0","fixture":true}',$utf8)
    $sha=Get-TetherplaneFileSha256 -Path $manifest
    $tx="upd-"+[DateTime]::UtcNow.ToString("yyyyMMddHHmmss")+"-"+[guid]::NewGuid().ToString("N").Substring(0,8)
    $id=[guid]::NewGuid().ToString("N")
    $dev="LAB-"+[guid]::NewGuid().ToString("N")
    Write-TetherplaneJsonAtomic -Path (Join-Path $config "install.json") -Data @{device_id=$dev;package_manifest_sha256=$sha} -Depth 4
    $journal=Join-Path $config "update-state.json"
    Write-TetherplaneJsonAtomic -Path $journal -Data @{state="idle";tx_id="initial-install";active_manifest_sha256=$sha;active_version="1.0.0"} -Depth 4
    $auth=@{authorization_id=$id;device_id=$dev;issuer="fixture";account_id="fixture-account";current_manifest_sha256=$sha;target_manifest_sha256=("b"*64)}
    $authPath=Join-Path $p "authorization.json"
    Write-TetherplaneJsonAtomic -Path $authPath -Data $auth -Depth 4
    return [pscustomobject]@{root=$p;install=$install;state=$state;config=$config;manifest=$manifest;sha=$sha;tx=$tx;id=$id;device=$dev;auth=$authPath;journal=$journal;lock=(Join-Path $config "update.lock");claim=(Join-Path $config "consumed-authorizations\$id.json")}
}
$holderScript = Join-Path $root "claim-holder.ps1"
[IO.File]::WriteAllText($holderScript,@'
param([string]$Module,[string]$Install,[string]$AuthPath,[string]$Tx,[string]$Ready,[switch]$LockOnly)
$ErrorActionPreference="Stop"
Import-Module $Module -Force
$a=Read-TetherplaneJson -Path $AuthPath
if($LockOnly){
    [IO.File]::WriteAllText((Join-Path $Install "config\update.lock"),"holder:$($a.authorization_id) tx:$Tx pid:$PID created:$([DateTime]::UtcNow.ToString('o'))")
}else{
    $null=Register-TetherplaneAuthorizationConsumption -InstallPrefix $Install -Authorization $a -TxId $Tx
}
[IO.File]::WriteAllText($Ready,[string]$PID)
Start-Sleep -Seconds 60
'@,$utf8)
function Start-Holder($Lab,[switch]$LockOnly) {
    $ready=Join-Path $Lab.root "ready.txt"
    $args=@("-NoProfile","-NonInteractive","-File",$holderScript,"-Module",$module,"-Install",$Lab.install,"-AuthPath",$Lab.auth,"-Tx",$Lab.tx,"-Ready",$ready)
    if($LockOnly){$args+= "-LockOnly"}
    $quoted=($args|ForEach-Object{'"'+$_+'"'}) -join " "
    $p=Start-Process -FilePath "powershell.exe" -ArgumentList $quoted -NoNewWindow -PassThru -RedirectStandardOutput (Join-Path $Lab.root "holder.log") -RedirectStandardError (Join-Path $Lab.root "holder.err")
    $deadline=[DateTime]::UtcNow.AddSeconds(20)
    while(-not(Test-Path -LiteralPath $ready)){
        if($p.HasExited){throw "holder exited: $([IO.File]::ReadAllText((Join-Path $Lab.root 'holder.err')))"}
        if([DateTime]::UtcNow -gt $deadline){Stop-Process -Id $p.Id -Force -ErrorAction SilentlyContinue;throw "holder startup timed out"}
        Start-Sleep -Milliseconds 100
    }
    Check ([int][IO.File]::ReadAllText($ready) -eq $p.Id) "holder PID mismatch"
    return $p
}
function Stop-Holder($Proc) {
    if($Proc -and -not $Proc.HasExited){Stop-Process -Id $Proc.Id -Force; if(-not $Proc.WaitForExit(5000)){throw "holder failed to exit"}}
}
function Recover($Lab) { Invoke-TetherplaneInterruptedUpdateRecovery -InstallPrefix $Lab.install -StateDir $Lab.state -TaskStorePath (Join-Path $Lab.root "tasks.json") }
function Expect-Error([scriptblock]$Action,[string]$Pattern) {
    $caught=$null
    try { & $Action | Out-Null } catch { $caught=$_.Exception.Message }
    Check ([bool]($caught -and $caught -match $Pattern)) "expected rejection '$Pattern'; actual '$caught'"
}
Record "live_claim_is_never_reclaimed_and_dead_idle_claim_stays_consumed" {
    $l=New-Lab "dead-idle";$p=Start-Holder $l
    try {
        $r=Recover $l
        Check ($r.Action -eq "deferred_active_updater" -and $r.UpdaterPid -eq $p.Id) "live owner not deferred"
        Expect-Error { Complete-TetherplaneAuthorizationConsumption -ClaimPath $l.claim -Outcome "aborted_pre_switch" } "live updater"
        Check ((Test-Path -LiteralPath $l.lock) -and (Read-TetherplaneJson -Path $l.claim).status -eq "claimed") "live claim changed"
    } finally { Stop-Holder $p }
    $r=Recover $l
    Check ($r.Action -eq "aborted_pre_switch") "wrong recovery action"
    Check (-not(Test-Path -LiteralPath $l.lock)) "stale lock remains"
    Check ((Read-TetherplaneJson -Path $l.claim).status -eq "aborted_pre_switch") "claim not terminal"
    Expect-Error { Test-TetherplaneUpdateAuthorizationReplay -AuthorizationId $l.id -InstallPrefix $l.install } "consumed"
    Check ((Get-TetherplaneFileSha256 -Path $l.manifest) -eq $l.sha) "manifest changed"
    Check ((Recover $l).Action -eq "none") "recovery not idempotent"
    $a=Read-TetherplaneJson -Path $l.auth
    $a.authorization_id=[guid]::NewGuid().ToString("N")
    $tx="upd-"+[DateTime]::UtcNow.ToString("yyyyMMddHHmmss")+"-"+[guid]::NewGuid().ToString("N").Substring(0,8)
    $c=Register-TetherplaneAuthorizationConsumption -InstallPrefix $l.install -Authorization $a -TxId $tx
    Complete-TetherplaneAuthorizationConsumption -ClaimPath $c -Outcome "aborted_pre_switch"
    Check (-not(Test-Path -LiteralPath $l.lock)) "new claim cannot proceed"
}
Record "crash_before_claim_releases_only_abandoned_lock" {
    $l=New-Lab "lock-only";$p=Start-Holder $l -LockOnly
    try { Check ((Recover $l).Action -eq "deferred_active_updater") "live lock-only owner reclaimed" } finally { Stop-Holder $p }
    Check ((Recover $l).Action -eq "abandoned_before_claim") "lock-only recovery action"
    Check (-not(Test-Path -LiteralPath $l.lock)) "lock remains"
    Check (-not(Test-Path -LiteralPath $l.claim)) "fabricated a claim"
    Check ((Get-TetherplaneFileSha256 -Path $l.manifest) -eq $l.sha) "manifest changed"
}
Record "malformed_lock_fails_closed" {
    $l=New-Lab "malformed";[IO.File]::WriteAllText($l.lock,"partial",$utf8)
    Expect-Error { Recover $l } "malformed update lock"
    Check ([IO.File]::ReadAllText($l.lock) -eq "partial") "malformed lock was removed"
}
Record "mismatched_manifest_blocks_recovery" {
    $l=New-Lab "manifest-mismatch";$p=Start-Holder $l;Stop-Holder $p
    [IO.File]::AppendAllText($l.manifest," ",$utf8)
    Expect-Error { Recover $l } "unchanged active manifest"
    Check ((Test-Path -LiteralPath $l.lock) -and (Read-TetherplaneJson -Path $l.claim).status -eq "claimed") "mismatch mutated claim"
}
Record "mismatched_claim_cannot_release_lock" {
    $l=New-Lab "claim-mismatch";$p=Start-Holder $l;Stop-Holder $p
    $c=Read-TetherplaneJson -Path $l.claim;$c.tx_id="upd-20260101000000-abcdef01"
    Write-TetherplaneJsonAtomic -Path $l.claim -Data $c -Depth 6
    Expect-Error { Recover $l } "do not match"
    Check (Test-Path -LiteralPath $l.lock) "mismatched claim unlocked"
}
Record "pre_switch_staging_recovery_preserves_manifest_and_finalizes_claim" {
    $l=New-Lab "staged";$p=Start-Holder $l
    $staging=Join-Path $l.install (".update-staging\"+$l.tx);$backup=Join-Path $l.install (".update-backup\"+$l.tx)
    New-Item -ItemType Directory -Path $staging -Force|Out-Null
    [IO.File]::WriteAllText((Join-Path $staging "fixture.txt"),"fixture",$utf8)
    Write-TetherplaneJsonAtomic -Path $l.journal -Data @{state="staged";tx_id=$l.tx;authorization_id=$l.id;device_id=$l.device;updater_pid=$p.Id;previous_manifest_sha256=$l.sha;target_manifest_sha256=("b"*64);staging_dir=$staging;backup_dir=$backup} -Depth 6
    try { Check ((Recover $l).Action -eq "deferred_active_updater") "active staged transaction reclaimed" } finally { Stop-Holder $p }
    Check ((Recover $l).Action -eq "cleaned_staging") "staged recovery failed"
    Check (-not(Test-Path -LiteralPath $staging)) "staging was not removed"
    Check (-not(Test-Path -LiteralPath $l.lock)) "lock remains"
    Check ((Read-TetherplaneJson -Path $l.claim).status -eq "aborted_pre_switch") "staged claim not finalized"
    Check ((Get-TetherplaneFileSha256 -Path $l.manifest) -eq $l.sha) "active manifest changed"
}
Record "terminal_commit_crash_finalizes_matching_consumed_claim" {
    $l=New-Lab "terminal-commit";$p=Start-Holder $l;Stop-Holder $p
    $c=Read-TetherplaneJson -Path $l.claim;$c.target_manifest_sha256=$l.sha
    Write-TetherplaneJsonAtomic -Path $l.claim -Data $c -Depth 6
    Write-TetherplaneJsonAtomic -Path $l.journal -Data @{state="committed";tx_id=$l.tx;active_manifest_sha256=$l.sha} -Depth 4
    Check ((Recover $l).Action -eq "committed") "commit recovery failed"
    Check ((Read-TetherplaneJson -Path $l.claim).status -eq "committed") "commit claim not finalized"
    Check (-not(Test-Path -LiteralPath $l.lock)) "commit lock remains"
}
Record "valid_recovery_history_does_not_block_fresh_authorization" {
    $l=New-Lab "history-recovery"
    $history=Join-Path $l.config "update-history.jsonl"
    Add-TetherplaneHistoryEvent -HistoryPath $history -Event @{event="interrupted_update_recovered";tx_id=$l.tx;action="rolled_back_from_backup"}
    Test-TetherplaneUpdateAuthorizationReplay -AuthorizationId $l.id -InstallPrefix $l.install
    $other=[guid]::NewGuid().ToString("N")
    Add-TetherplaneHistoryEvent -HistoryPath $history -Event @{event="update_committed";authorization_id=$other;tx_id=$l.tx}
    Expect-Error { Test-TetherplaneUpdateAuthorizationReplay -AuthorizationId $other -InstallPrefix $l.install } "consumed"
    Test-TetherplaneUpdateAuthorizationReplay -AuthorizationId $l.id -InstallPrefix $l.install
}
Record "authorization_history_missing_identity_fails_closed" {
    $l=New-Lab "history-malformed"
    Add-TetherplaneHistoryEvent -HistoryPath (Join-Path $l.config "update-history.jsonl") -Event @{event="update_committed";tx_id=$l.tx}
    Expect-Error { Test-TetherplaneUpdateAuthorizationReplay -AuthorizationId $l.id -InstallPrefix $l.install } "missing valid identity"
}
$pass=@($script:results|Where-Object{$_.status -eq "PASS"}).Count
$fail=@($script:results|Where-Object{$_.status -eq "FAIL"}).Count
Write-Output "UPDATE_JOURNAL_RECOVERY_TESTS passed=$pass failed=$fail"
if($fail){exit 1}
