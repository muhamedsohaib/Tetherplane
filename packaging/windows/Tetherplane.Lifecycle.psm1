Set-StrictMode -Version Latest

$script:RequiredPackageArtifacts = @(
    "bin/tetherd.exe",
    "adapters/compact-mcp/dist/stdio-server.js",
    "adapters/model-client/dist/worker-main.js",
    "protocol/schemas/result.schema.json",
    "launch/tetherplane-mcp.ps1",
    "launch/tetherplane-agent.ps1",
    "launch/tetherplane-connection-control.ps1",
    "launch/Tetherplane.Lifecycle.psm1",
    "install-windows.ps1",
    "update-windows.ps1",
    "uninstall-windows.ps1"
)

$script:ExpectedDefaultTools = @("device", "files", "process", "browser", "desktop", "batch")

function Write-TetherplaneUtf8NoBom {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][string]$Content
    )

    $parent = Split-Path -Path $Path -Parent
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    [IO.File]::WriteAllText($Path, $Content, $utf8NoBom)
}

function Write-TetherplaneJsonAtomic {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)]$Data,
        [int]$Depth = 10
    )

    $fullPath = [IO.Path]::GetFullPath($Path)
    $parent = Split-Path -Path $fullPath -Parent
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    $json = ConvertTo-Json -InputObject $Data -Depth $Depth
    $utf8NoBom = New-Object System.Text.UTF8Encoding($false)
    $bytes = $utf8NoBom.GetBytes($json + [Environment]::NewLine)
    $temp = Join-Path $parent (".tmp." + [guid]::NewGuid().ToString("N") + ".json")

    try {
        $stream = [IO.File]::Open($temp, [IO.FileMode]::CreateNew, [IO.FileAccess]::Write, [IO.FileShare]::None)
        try {
            $stream.Write($bytes, 0, $bytes.Length)
            $stream.Flush($true)
        }
        finally {
            $stream.Dispose()
        }

        $delays = @(10, 20, 40, 80, 120)
        $moved = $false
        for ($attempt = 0; $attempt -le $delays.Count; $attempt++) {
            try {
                if (Test-Path -LiteralPath $fullPath -PathType Leaf) {
                    [IO.File]::Replace($temp, $fullPath, [NullString]::Value, $true)
                }
                else {
                    [IO.File]::Move($temp, $fullPath)
                }
                $moved = $true
                break
            }
            catch {
                if ($attempt -eq $delays.Count) {
                    throw
                }
                Start-Sleep -Milliseconds $delays[$attempt]
            }
        }
        if (-not $moved) {
            throw "failed to atomically replace $fullPath"
        }
    }
    finally {
        if (Test-Path -LiteralPath $temp -PathType Leaf) {
            Remove-Item -LiteralPath $temp -Force -ErrorAction SilentlyContinue
        }
    }
}

function Read-TetherplaneJson {
    param(
        [Parameter(Mandatory = $true)][string]$Path
    )

    if (-not (Test-Path -LiteralPath $Path -PathType Leaf)) {
        throw "JSON file does not exist: $Path"
    }
    $raw = [IO.File]::ReadAllText($Path, [Text.Encoding]::UTF8)
    if (-not $raw.Trim()) {
        throw "JSON file is empty: $Path"
    }
    return ($raw | ConvertFrom-Json)
}

function Get-TetherplaneFileSha256 {
    param(
        [Parameter(Mandatory = $true)][string]$Path
    )

    $sha256 = [System.Security.Cryptography.SHA256]::Create()
    $stream = [IO.File]::OpenRead($Path)
    try {
        $hashBytes = $sha256.ComputeHash($stream)
        return ([BitConverter]::ToString($hashBytes)).Replace("-", "").ToLowerInvariant()
    }
    finally {
        $stream.Dispose()
        $sha256.Dispose()
    }
}

function Compare-TetherplaneHashHex {
    param(
        [Parameter(Mandatory = $true)][string]$Left,
        [Parameter(Mandatory = $true)][string]$Right
    )

    $a = $Left.Trim().ToLowerInvariant()
    $b = $Right.Trim().ToLowerInvariant()
    if ($a.Length -ne 64 -or $b.Length -ne 64 -or ($a -notmatch "^[0-9a-f]{64}$") -or ($b -notmatch "^[0-9a-f]{64}$")) {
        return $false
    }
    $diff = 0
    for ($i = 0; $i -lt 64; $i++) {
        $diff = $diff -bor ([int][char]$a[$i] -bxor [int][char]$b[$i])
    }
    return ($diff -eq 0)
}

function Get-TetherplaneRelativePath {
    param(
        [Parameter(Mandatory = $true)][string]$RootPath,
        [Parameter(Mandatory = $true)][string]$ChildPath
    )

    $rootFull = [IO.Path]::GetFullPath($RootPath).TrimEnd('\', '/')
    $childFull = [IO.Path]::GetFullPath($ChildPath)
    $prefix = $rootFull + [IO.Path]::DirectorySeparatorChar
    if (-not $childFull.StartsWith($prefix, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "path '$childFull' is outside root '$rootFull'"
    }
    return $childFull.Substring($prefix.Length).Replace('\', '/')
}

function New-TetherplanePackageManifest {
    param(
        [Parameter(Mandatory = $true)][string]$PackageRoot,
        [Parameter(Mandatory = $true)][string]$Version,
        [Parameter(Mandatory = $true)][string]$SourceCommit,
        [int]$MinWindowsBuild = 10240,
        [int]$MinNodeMajor = 20
    )

    $root = [IO.Path]::GetFullPath($PackageRoot)
    if (-not (Test-Path -LiteralPath $root -PathType Container)) {
        throw "package directory does not exist: $root"
    }

    $files = @(
        Get-ChildItem -LiteralPath $root -Recurse -File -Force |
        Where-Object {
            $rel = Get-TetherplaneRelativePath -RootPath $root -ChildPath $_.FullName
            ($rel -ne "manifest.json") -and ($rel -ne "SHA256SUMS.txt")
        } |
        Sort-Object { Get-TetherplaneRelativePath -RootPath $root -ChildPath $_.FullName }
    )

    $artifacts = New-Object System.Collections.Generic.List[object]
    $seen = New-Object System.Collections.Generic.HashSet[string]([System.StringComparer]::OrdinalIgnoreCase)

    foreach ($file in $files) {
        $rel = Get-TetherplaneRelativePath -RootPath $root -ChildPath $file.FullName
        $sha = Get-TetherplaneFileSha256 -Path $file.FullName
        $null = $seen.Add($rel)
        $artifacts.Add([ordered]@{
            path = $rel
            sha256 = $sha
            size_bytes = [int64]$file.Length
        })
    }

    foreach ($req in $script:RequiredPackageArtifacts) {
        if (-not $seen.Contains($req)) {
            throw "cannot build manifest; required artifact missing from package: $req"
        }
    }

    $manifest = [ordered]@{
        manifest_version = 2
        name = "Tetherplane"
        version = $Version
        source_commit = $SourceCommit
        platform = "windows"
        architecture = "x64"
        min_windows_build = $MinWindowsBuild
        min_node_major = $MinNodeMajor
        protocol_version = "1.0"
        state_schema_version = 1
        node_runtime_required = $true
        default_mcp_tools = @($script:ExpectedDefaultTools)
        required_artifacts = @($script:RequiredPackageArtifacts)
        artifact_count = $artifacts.Count
        artifacts = @($artifacts.ToArray())
    }

    $manifestPath = Join-Path $root "manifest.json"
    Write-TetherplaneUtf8NoBom -Path $manifestPath -Content ((ConvertTo-Json -InputObject $manifest -Depth 10) + [Environment]::NewLine)
    $manifestSha = Get-TetherplaneFileSha256 -Path $manifestPath

    $sumLines = New-Object System.Collections.Generic.List[string]
    foreach ($entry in $artifacts) {
        $sumLines.Add("$($entry.sha256) *$($entry.path)")
    }
    $sumLines.Add("$manifestSha *manifest.json")
    Write-TetherplaneUtf8NoBom -Path (Join-Path $root "SHA256SUMS.txt") -Content (($sumLines -join "`n") + "`n")

    return [PSCustomObject]@{
        ManifestPath = $manifestPath
        ManifestSha256 = $manifestSha
        ArtifactCount = $artifacts.Count
    }
}

function Test-TetherplanePackageIntegrity {
    param(
        [Parameter(Mandatory = $true)][string]$PackageRoot,
        [string]$ExpectedManifestSha256,
        [switch]$RequireAuthenticode
    )

    $errors = New-Object System.Collections.Generic.List[string]
    $root = [IO.Path]::GetFullPath($PackageRoot)
    $manifestPath = Join-Path $root "manifest.json"
    $sumsPath = Join-Path $root "SHA256SUMS.txt"

    if (-not (Test-Path -LiteralPath $root -PathType Container)) {
        $errors.Add("package directory missing: $root")
        return [PSCustomObject]@{ Valid = $false; ManifestSha256 = $null; Manifest = $null; VerifiedCount = 0; Errors = @($errors.ToArray()) }
    }
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        $errors.Add("manifest.json is missing")
        return [PSCustomObject]@{ Valid = $false; ManifestSha256 = $null; Manifest = $null; VerifiedCount = 0; Errors = @($errors.ToArray()) }
    }

    $actualManifestSha = Get-TetherplaneFileSha256 -Path $manifestPath
    if ($ExpectedManifestSha256) {
        if (-not (Compare-TetherplaneHashHex -Left $actualManifestSha -Right $ExpectedManifestSha256)) {
            $errors.Add("manifest.json SHA-256 mismatch: expected $ExpectedManifestSha256 got $actualManifestSha")
        }
    }

    $manifest = $null
    try {
        $manifest = Read-TetherplaneJson -Path $manifestPath
    }
    catch {
        $errors.Add("manifest.json invalid JSON: $($_.Exception.Message)")
        return [PSCustomObject]@{ Valid = $false; ManifestSha256 = $actualManifestSha; Manifest = $null; VerifiedCount = 0; Errors = @($errors.ToArray()) }
    }

    if (-not ($manifest.PSObject.Properties.Name -contains "manifest_version") -or [int]$manifest.manifest_version -lt 2) {
        $errors.Add("manifest_version must be >= 2")
    }
    if ($manifest.platform -ne "windows" -or $manifest.architecture -ne "x64") {
        $errors.Add("manifest platform/architecture mismatch: $($manifest.platform)/$($manifest.architecture)")
    }
    $tools = @($manifest.default_mcp_tools)
    $expectedJoined = ($script:ExpectedDefaultTools | Sort-Object) -join ","
    $actualJoined = ($tools | Sort-Object) -join ","
    if ($expectedJoined -ne $actualJoined) {
        $errors.Add("manifest default_mcp_tools mismatch: $actualJoined")
    }

    if (-not ($manifest.PSObject.Properties.Name -contains "artifacts") -or @($manifest.artifacts).Count -eq 0) {
        $errors.Add("manifest.json is missing expected artifact hashes (artifacts)")
        return [PSCustomObject]@{ Valid = $false; ManifestSha256 = $actualManifestSha; Manifest = $manifest; VerifiedCount = 0; Errors = @($errors.ToArray()) }
    }

    $expectedMap = @{}
    foreach ($entry in @($manifest.artifacts)) {
        $rel = [string]$entry.path
        $sha = [string]$entry.sha256
        if (-not $rel -or $rel.Contains("..") -or [IO.Path]::IsPathRooted($rel)) {
            $errors.Add("invalid relative artifact path in manifest: $rel")
            continue
        }
        if ($sha -notmatch "^[0-9a-fA-F]{64}$") {
            $errors.Add("invalid SHA-256 hex digest for $rel")
            continue
        }
        if ($expectedMap.ContainsKey($rel)) {
            $errors.Add("duplicate artifact entry in manifest: $rel")
            continue
        }
        $expectedMap[$rel] = $entry
    }

    if ($manifest.PSObject.Properties.Name -contains "artifact_count") {
        if ([int]$manifest.artifact_count -ne $expectedMap.Count) {
            $errors.Add("artifact_count ($($manifest.artifact_count)) does not match artifacts entries ($($expectedMap.Count))")
        }
    }

    foreach ($req in $script:RequiredPackageArtifacts) {
        if (-not $expectedMap.ContainsKey($req)) {
            $errors.Add("missing expected artifact hash for required file: $req")
        }
    }

    $verifiedCount = 0
    foreach ($rel in $expectedMap.Keys) {
        $entry = $expectedMap[$rel]
        $full = Join-Path $root ($rel.Replace('/', '\'))
        if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
            $errors.Add("missing packaged artifact: $rel")
            continue
        }
        $info = Get-Item -LiteralPath $full
        if ($entry.PSObject.Properties.Name -contains "size_bytes") {
            if ([int64]$info.Length -ne [int64]$entry.size_bytes) {
                $errors.Add("size mismatch for ${rel}: expected $($entry.size_bytes) got $($info.Length)")
                continue
            }
        }
        $computed = Get-TetherplaneFileSha256 -Path $full
        if (-not (Compare-TetherplaneHashHex -Left $computed -Right ([string]$entry.sha256))) {
            $errors.Add("SHA-256 mismatch for ${rel}: expected $($entry.sha256) got $computed")
            continue
        }
        $verifiedCount++
    }

    # Fail closed on unexpected/unhashed payload files in the package directory.
    $diskFiles = @(Get-ChildItem -LiteralPath $root -Recurse -File -Force)
    foreach ($diskFile in $diskFiles) {
        $rel = Get-TetherplaneRelativePath -RootPath $root -ChildPath $diskFile.FullName
        if ($rel -eq "manifest.json" -or $rel -eq "SHA256SUMS.txt") {
            continue
        }
        if (-not $expectedMap.ContainsKey($rel)) {
            $errors.Add("unexpected unhashed artifact in package: $rel")
        }
    }

    if (-not (Test-Path -LiteralPath $sumsPath -PathType Leaf)) {
        $errors.Add("SHA256SUMS.txt is missing")
    }
    else {
        $sumLines = @(Get-Content -LiteralPath $sumsPath | Where-Object { $_.Trim() -ne "" })
        $sumMap = @{}
        foreach ($line in $sumLines) {
            if ($line -match "^([0-9a-fA-F]{64}) \*(.+)$") {
                $sumMap[$Matches[2]] = $Matches[1].ToLowerInvariant()
            }
            else {
                $errors.Add("malformed SHA256SUMS.txt line: $line")
            }
        }
        if (-not $sumMap.ContainsKey("manifest.json") -or -not (Compare-TetherplaneHashHex -Left $sumMap["manifest.json"] -Right $actualManifestSha)) {
            $errors.Add("SHA256SUMS.txt manifest.json digest mismatch")
        }
        foreach ($rel in $expectedMap.Keys) {
            if (-not $sumMap.ContainsKey($rel) -or -not (Compare-TetherplaneHashHex -Left $sumMap[$rel] -Right ([string]$expectedMap[$rel].sha256))) {
                $errors.Add("SHA256SUMS.txt mismatch or missing entry for $rel")
            }
        }
    }

    if ($RequireAuthenticode) {
        foreach ($rel in @("bin/tetherd.exe", "launch/tetherplane-agent.ps1", "launch/tetherplane-connection-control.ps1", "install-windows.ps1", "update-windows.ps1")) {
            $full = Join-Path $root ($rel.Replace('/', '\'))
            if (Test-Path -LiteralPath $full -PathType Leaf) {
                $sig = Get-AuthenticodeSignature -LiteralPath $full
                if ($sig.Status -ne [System.Management.Automation.SignatureStatus]::Valid) {
                    $errors.Add("Authenticode signature invalid for ${rel}: $($sig.Status)")
                }
            }
        }
    }

    return [PSCustomObject]@{
        Valid = ($errors.Count -eq 0)
        ManifestSha256 = $actualManifestSha
        Manifest = $manifest
        VerifiedCount = $verifiedCount
        Errors = @($errors.ToArray())
    }
}

function Test-TetherplaneInstalledIntegrity {
    param(
        [Parameter(Mandatory = $true)][string]$InstallPrefix,
        [bool]$IncludeRelay = $false
    )

    $errors = New-Object System.Collections.Generic.List[string]
    $root = [IO.Path]::GetFullPath($InstallPrefix)
    $manifestPath = Join-Path $root "manifest.json"
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        $errors.Add("installed manifest.json missing at $manifestPath")
        return [PSCustomObject]@{ Valid = $false; ManifestSha256 = $null; VerifiedCount = 0; Errors = @($errors.ToArray()) }
    }

    $manifestSha = Get-TetherplaneFileSha256 -Path $manifestPath
    $manifest = Read-TetherplaneJson -Path $manifestPath
    if (-not ($manifest.PSObject.Properties.Name -contains "artifacts") -or @($manifest.artifacts).Count -eq 0) {
        $errors.Add("installed manifest.json missing artifacts hash table")
        return [PSCustomObject]@{ Valid = $false; ManifestSha256 = $manifestSha; VerifiedCount = 0; Errors = @($errors.ToArray()) }
    }

    $verifiedCount = 0
    foreach ($entry in @($manifest.artifacts)) {
        $rel = [string]$entry.path
        if (-not $IncludeRelay -and ($rel -eq "relay" -or $rel.StartsWith("relay/"))) {
            continue
        }
        $full = Join-Path $root ($rel.Replace('/', '\'))
        if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
            $errors.Add("installed artifact missing: $rel")
            continue
        }
        $computed = Get-TetherplaneFileSha256 -Path $full
        if (-not (Compare-TetherplaneHashHex -Left $computed -Right ([string]$entry.sha256))) {
            $errors.Add("installed artifact hash mismatch for ${rel}: expected $($entry.sha256) got $computed")
            continue
        }
        $verifiedCount++
    }

    return [PSCustomObject]@{
        Valid = ($errors.Count -eq 0)
        ManifestSha256 = $manifestSha
        Manifest = $manifest
        VerifiedCount = $verifiedCount
        Errors = @($errors.ToArray())
    }
}

function Test-TetherplaneCriticalIntegrity {
    param(
        [Parameter(Mandatory = $true)][string]$InstallPrefix
    )

    $errors = New-Object System.Collections.Generic.List[string]
    $root = [IO.Path]::GetFullPath($InstallPrefix)
    $manifestPath = Join-Path $root "manifest.json"
    if (-not (Test-Path -LiteralPath $manifestPath -PathType Leaf)) {
        $errors.Add("installed manifest.json missing at $manifestPath")
        return [PSCustomObject]@{ Valid = $false; ManifestSha256 = $null; VerifiedCount = 0; Errors = @($errors.ToArray()) }
    }

    $manifestSha = Get-TetherplaneFileSha256 -Path $manifestPath
    $manifest = Read-TetherplaneJson -Path $manifestPath
    if (-not ($manifest.PSObject.Properties.Name -contains "artifacts") -or @($manifest.artifacts).Count -eq 0) {
        $errors.Add("installed manifest.json missing artifacts hash table")
        return [PSCustomObject]@{ Valid = $false; ManifestSha256 = $manifestSha; VerifiedCount = 0; Errors = @($errors.ToArray()) }
    }

    $criticalMap = @{}
    if ($manifest.PSObject.Properties.Name -contains "required_artifacts") {
        foreach ($req in @($manifest.required_artifacts)) {
            $criticalMap[[string]$req] = $true
        }
    }
    foreach ($entry in @($manifest.artifacts)) {
        $rel = [string]$entry.path
        if ($rel.StartsWith("bin/") -or $rel.StartsWith("launch/")) {
            $criticalMap[$rel] = $true
        }
    }

    $verifiedCount = 0
    foreach ($entry in @($manifest.artifacts)) {
        $rel = [string]$entry.path
        if (-not $criticalMap.ContainsKey($rel)) { continue }
        $full = Join-Path $root ($rel.Replace('/', '\'))
        if (-not (Test-Path -LiteralPath $full -PathType Leaf)) {
            $errors.Add("critical installed artifact missing: $rel")
            continue
        }
        $computed = Get-TetherplaneFileSha256 -Path $full
        if (-not (Compare-TetherplaneHashHex -Left $computed -Right ([string]$entry.sha256))) {
            $errors.Add("critical installed artifact hash mismatch for ${rel}: expected $($entry.sha256) got $computed")
            continue
        }
        $verifiedCount++
    }

    return [PSCustomObject]@{
        Valid = ($errors.Count -eq 0)
        ManifestSha256 = $manifestSha
        Manifest = $manifest
        VerifiedCount = $verifiedCount
        Errors = @($errors.ToArray())
    }
}

function Test-TetherplaneSidMatchesCurrentUser {
    param(
        [System.Security.Principal.IdentityReference]$IdentityRef
    )

    $current = [System.Security.Principal.WindowsIdentity]::GetCurrent()
    try {
        $sid = $IdentityRef.Translate([System.Security.Principal.SecurityIdentifier])
        if ($sid.Equals($current.User)) { return $true }
        foreach ($grp in $current.Groups) {
            if ($sid.Equals($grp)) { return $true }
        }
        return $false
    }
    catch {
        return $false
    }
}

function Get-TetherplaneSidString {
    param(
        [System.Security.Principal.IdentityReference]$IdentityRef
    )

    try {
        return $IdentityRef.Translate([System.Security.Principal.SecurityIdentifier]).Value
    }
    catch {
        return [string]$IdentityRef
    }
}

function Test-TetherplaneDirectoryAcl {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][ValidateSet("InstallPrefix", "StateDir", "SecretFile", "Directory")][string]$Kind,
        [switch]$Recursive
    )

    $issues = New-Object System.Collections.Generic.List[string]
    $full = [IO.Path]::GetFullPath($Path)
    if (-not (Test-Path -LiteralPath $full)) {
        $issues.Add("path does not exist for ACL check: $full")
        return [PSCustomObject]@{ Valid = $false; Issues = @($issues.ToArray()) }
    }

    $current = [System.Security.Principal.WindowsIdentity]::GetCurrent()
    $currentUserSid = $current.User.Value
    $systemSid = "S-1-5-18"
    $broadSids = @("S-1-1-0", "S-1-5-32-545", "S-1-5-11")
    $writeMask = [System.Security.AccessControl.FileSystemRights]::Write -bor
        [System.Security.AccessControl.FileSystemRights]::Modify -bor
        [System.Security.AccessControl.FileSystemRights]::FullControl -bor
        [System.Security.AccessControl.FileSystemRights]::Delete -bor
        [System.Security.AccessControl.FileSystemRights]::ChangePermissions -bor
        [System.Security.AccessControl.FileSystemRights]::TakeOwnership

    $currentUserSidObj = $current.User
    $currentGroupSids = @{}
    foreach ($grp in $current.Groups) {
        $currentGroupSids[$grp.Value] = $true
    }

    $checkSingleAcl = {
        param([string]$TargetPath, [bool]$IsChildOfInstall)

        $acl = Get-TetherplaneDaclObject -Path $TargetPath
        if (-not $acl.AreAccessRulesCanonical) {
            $issues.Add("non-canonical ACL detected on $TargetPath")
        }

        if ($IsChildOfInstall) {
            if ($acl.AreAccessRulesProtected) {
                $issues.Add("ACL inheritance mismatch (inheritance disabled) on $TargetPath")
            }
            $explicitRules = @($acl.GetAccessRules($true, $false, [System.Security.Principal.SecurityIdentifier]))
            if ($explicitRules.Count -gt 0) {
                $issues.Add("ACL inheritance mismatch ($($explicitRules.Count) explicit non-inherited ACE(s)) on $TargetPath")
            }
        }

        $currentHasRead = $false
        $currentHasWrite = $false
        $rules = $acl.GetAccessRules($true, $true, [System.Security.Principal.SecurityIdentifier])

        foreach ($ace in $rules) {
            $sidVal = $ace.IdentityReference.Value
            $matchesUser = ($sidVal -eq $currentUserSid) -or $currentGroupSids.ContainsKey($sidVal)

            if ($ace.AccessControlType -eq [System.Security.AccessControl.AccessControlType]::Deny) {
                if ($matchesUser -or ($sidVal -eq $systemSid)) {
                    $issues.Add("blocking Deny ACE ($sidVal $($ace.FileSystemRights)) on $TargetPath")
                }
                continue
            }

            if ($Kind -in @("StateDir", "SecretFile")) {
                if ($broadSids -contains $sidVal) {
                    $inheritNote = if ($ace.IsInherited) { "inherited from parent" } else { "explicit" }
                    $issues.Add("insecure broad principal $sidVal ($inheritNote) on private $Kind $TargetPath")
                }
            }
            elseif ($Kind -eq "InstallPrefix") {
                if (($broadSids -contains $sidVal) -and (($ace.FileSystemRights -band $writeMask) -ne 0)) {
                    $issues.Add("unsafe write/modify ACE for $sidVal on $TargetPath")
                }
            }

            if ($matchesUser) {
                if (($ace.FileSystemRights -band [System.Security.AccessControl.FileSystemRights]::Read) -ne 0) {
                    $currentHasRead = $true
                }
                if (($ace.FileSystemRights -band ([System.Security.AccessControl.FileSystemRights]::Write -bor [System.Security.AccessControl.FileSystemRights]::Modify -bor [System.Security.AccessControl.FileSystemRights]::FullControl)) -ne 0) {
                    $currentHasWrite = $true
                }
            }
        }

        if (-not $currentHasRead) {
            $issues.Add("current user lacks Read access on $TargetPath")
        }
        if (($Kind -in @("InstallPrefix", "StateDir", "Directory")) -and -not $currentHasWrite) {
            $issues.Add("current user lacks Write access on $TargetPath")
        }
    }

    & $checkSingleAcl $full $false

    if ($Recursive -and ($Kind -eq "InstallPrefix") -and (Test-Path -LiteralPath $full -PathType Container)) {
        $managedRoots = @("bin", "adapters", "protocol", "launch")
        foreach ($sub in $managedRoots) {
            $subPath = Join-Path $full $sub
            if (Test-Path -LiteralPath $subPath) {
                & $checkSingleAcl $subPath $true
                foreach ($child in @(Get-ChildItem -LiteralPath $subPath -Recurse -Force -ErrorAction SilentlyContinue)) {
                    & $checkSingleAcl $child.FullName $true
                }
            }
        }
        foreach ($rootFile in @(Get-ChildItem -LiteralPath $full -File -Force -ErrorAction SilentlyContinue)) {
            & $checkSingleAcl $rootFile.FullName $true
        }
    }

    return [PSCustomObject]@{
        Valid = ($issues.Count -eq 0)
        Issues = @($issues.ToArray())
    }
}

function Get-TetherplaneDaclObject {
    param(
        [Parameter(Mandatory = $true)][string]$Path
    )

    $item = Get-Item -LiteralPath $Path -Force
    $sections = [System.Security.AccessControl.AccessControlSections]::Access
    if ($item.PSObject.Methods["GetAccessControl"]) {
        return $item.GetAccessControl($sections)
    }
    return [System.IO.FileSystemAclExtensions]::GetAccessControl($item, $sections)
}

function Set-TetherplaneDaclObject {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [Parameter(Mandatory = $true)][System.Security.AccessControl.FileSystemSecurity]$AclObject
    )

    $item = Get-Item -LiteralPath $Path -Force
    if ($item.PSObject.Methods["SetAccessControl"]) {
        $item.SetAccessControl($AclObject)
        return
    }
    [System.IO.FileSystemAclExtensions]::SetAccessControl($item, $AclObject)
}

function Clear-TetherplaneExplicitAccessRules {
    param(
        [Parameter(Mandatory = $true)][System.Security.AccessControl.FileSystemSecurity]$AclObject
    )

    foreach ($rule in @($AclObject.GetAccessRules($true, $false, [System.Security.Principal.SecurityIdentifier]))) {
        $null = $AclObject.RemoveAccessRuleSpecific($rule)
    }
}

function Protect-TetherplanePrivatePath {
    param(
        [Parameter(Mandatory = $true)][string]$Path,
        [switch]$IsDirectory,
        [switch]$Recursive
    )

    $full = [IO.Path]::GetFullPath($Path)
    $currentUser = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
    $systemSid = New-Object System.Security.Principal.SecurityIdentifier("S-1-5-18")

    $sec = Get-TetherplaneDaclObject -Path $full
    $sec.SetAccessRuleProtection($true, $false)
    Clear-TetherplaneExplicitAccessRules -AclObject $sec

    if ($IsDirectory) {
        $inheritFlags = [System.Security.AccessControl.InheritanceFlags]::ContainerInherit -bor [System.Security.AccessControl.InheritanceFlags]::ObjectInherit
        $propFlags = [System.Security.AccessControl.PropagationFlags]::None
        $sec.SetAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($currentUser, [System.Security.AccessControl.FileSystemRights]::FullControl, $inheritFlags, $propFlags, [System.Security.AccessControl.AccessControlType]::Allow)))
        $sec.SetAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($systemSid, [System.Security.AccessControl.FileSystemRights]::FullControl, $inheritFlags, $propFlags, [System.Security.AccessControl.AccessControlType]::Allow)))
        Set-TetherplaneDaclObject -Path $full -AclObject $sec

        if ($Recursive) {
            foreach ($item in @(Get-ChildItem -LiteralPath $full -Recurse -Force -ErrorAction SilentlyContinue)) {
                $cSec = Get-TetherplaneDaclObject -Path $item.FullName
                $cSec.SetAccessRuleProtection($false, $false)
                Clear-TetherplaneExplicitAccessRules -AclObject $cSec
                Set-TetherplaneDaclObject -Path $item.FullName -AclObject $cSec
            }
        }
    }
    else {
        $sec.SetAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($currentUser, [System.Security.AccessControl.FileSystemRights]::FullControl, [System.Security.AccessControl.AccessControlType]::Allow)))
        $sec.SetAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($systemSid, [System.Security.AccessControl.FileSystemRights]::FullControl, [System.Security.AccessControl.AccessControlType]::Allow)))
        Set-TetherplaneDaclObject -Path $full -AclObject $sec
    }
}

function Repair-TetherplaneInstallAcl {
    param(
        [Parameter(Mandatory = $true)][string]$InstallPrefix
    )

    $full = [IO.Path]::GetFullPath($InstallPrefix)
    if (-not (Test-Path -LiteralPath $full -PathType Container)) {
        throw "install prefix does not exist: $full"
    }

    $rootCheck = Test-TetherplaneDirectoryAcl -Path $full -Kind "InstallPrefix"
    if (-not $rootCheck.Valid) {
        $currentUser = [System.Security.Principal.WindowsIdentity]::GetCurrent().User
        $systemSid = New-Object System.Security.Principal.SecurityIdentifier("S-1-5-18")
        $sec = Get-TetherplaneDaclObject -Path $full
        $sec.SetAccessRuleProtection($true, $false)
        Clear-TetherplaneExplicitAccessRules -AclObject $sec
        $inheritFlags = [System.Security.AccessControl.InheritanceFlags]::ContainerInherit -bor [System.Security.AccessControl.InheritanceFlags]::ObjectInherit
        $propFlags = [System.Security.AccessControl.PropagationFlags]::None
        $sec.SetAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($currentUser, [System.Security.AccessControl.FileSystemRights]::FullControl, $inheritFlags, $propFlags, [System.Security.AccessControl.AccessControlType]::Allow)))
        $sec.SetAccessRule((New-Object System.Security.AccessControl.FileSystemAccessRule($systemSid, [System.Security.AccessControl.FileSystemRights]::FullControl, $inheritFlags, $propFlags, [System.Security.AccessControl.AccessControlType]::Allow)))
        Set-TetherplaneDaclObject -Path $full -AclObject $sec
    }

    $resetChild = {
        param([IO.FileSystemInfo]$Item)
        $childSec = Get-TetherplaneDaclObject -Path $Item.FullName
        $childSec.SetAccessRuleProtection($false, $false)
        Clear-TetherplaneExplicitAccessRules -AclObject $childSec
        Set-TetherplaneDaclObject -Path $Item.FullName -AclObject $childSec
    }

    foreach ($sub in @("bin", "adapters", "protocol", "launch", "relay", "config")) {
        $subPath = Join-Path $full $sub
        if (Test-Path -LiteralPath $subPath) {
            & $resetChild (Get-Item -LiteralPath $subPath -Force)
            foreach ($child in @(Get-ChildItem -LiteralPath $subPath -Recurse -Force -ErrorAction SilentlyContinue)) {
                & $resetChild $child
            }
        }
    }
    foreach ($rootFile in @(Get-ChildItem -LiteralPath $full -File -Force -ErrorAction SilentlyContinue)) {
        & $resetChild $rootFile
    }
}

function Copy-TetherplaneTreeClean {
    param(
        [Parameter(Mandatory = $true)][string]$SourceDir,
        [Parameter(Mandatory = $true)][string]$DestinationDir
    )

    $src = [IO.Path]::GetFullPath($SourceDir)
    $dst = [IO.Path]::GetFullPath($DestinationDir)
    $null = [IO.Directory]::CreateDirectory($dst)

    $srcPrefixLen = $src.TrimEnd('\').Length
    foreach ($dir in [IO.Directory]::EnumerateDirectories($src, "*", [IO.SearchOption]::AllDirectories)) {
        $rel = $dir.Substring($srcPrefixLen).TrimStart('\')
        $null = [IO.Directory]::CreateDirectory((Join-Path $dst $rel))
    }
    foreach ($file in [IO.Directory]::EnumerateFiles($src, "*", [IO.SearchOption]::AllDirectories)) {
        $rel = $file.Substring($srcPrefixLen).TrimStart('\')
        $target = Join-Path $dst $rel
        [IO.File]::Copy($file, $target, $true)
    }
}

function Get-TetherplaneParsedAgentArgs {
    param(
        [Parameter(Mandatory = $true)][string]$ArgumentsFilePath
    )

    $rawArgs = Read-TetherplaneJson -Path $ArgumentsFilePath
    if (-not ($rawArgs -is [System.Array]) -or $rawArgs.Count -eq 0) {
        throw "agent arguments file must be a non-empty JSON string array: $ArgumentsFilePath"
    }

    $list = New-Object System.Collections.Generic.List[string]
    $deviceId = $null
    $stateDir = $null
    $credentialFile = $null
    $principalProfile = $null
    $bridgeTokenFile = $null
    $relayCaCert = $null
    $relayUrl = $null
    $allowedRoots = New-Object System.Collections.Generic.List[string]

    for ($i = 0; $i -lt $rawArgs.Count; $i++) {
        $val = $rawArgs[$i]
        if (-not ($val -is [string])) {
            throw "agent arguments file must contain strings only"
        }
        $arg = [string]$val
        if ($arg -in @("--arguments-file", "--validate-arguments-file", "--validate-config")) {
            throw "forbidden flag inside agent arguments file: $arg"
        }
        if ($arg -eq "--device-credential" -or $arg -eq "--api-key") {
            throw "raw credential flag $arg is prohibited in agent arguments file"
        }
        $list.Add($arg)
        switch ($arg) {
            "--device-id" { if ($i + 1 -lt $rawArgs.Count) { $deviceId = [string]$rawArgs[++$i]; $list.Add($deviceId) } }
            "--state-dir" { if ($i + 1 -lt $rawArgs.Count) { $stateDir = [string]$rawArgs[++$i]; $list.Add($stateDir) } }
            "--device-credential-file" { if ($i + 1 -lt $rawArgs.Count) { $credentialFile = [string]$rawArgs[++$i]; $list.Add($credentialFile) } }
            "--principal-profile" { if ($i + 1 -lt $rawArgs.Count) { $principalProfile = [string]$rawArgs[++$i]; $list.Add($principalProfile) } }
            "--browser-bridge-token-file" { if ($i + 1 -lt $rawArgs.Count) { $bridgeTokenFile = [string]$rawArgs[++$i]; $list.Add($bridgeTokenFile) } }
            "--relay-ca-cert" { if ($i + 1 -lt $rawArgs.Count) { $relayCaCert = [string]$rawArgs[++$i]; $list.Add($relayCaCert) } }
            "--relay-url" { if ($i + 1 -lt $rawArgs.Count) { $relayUrl = [string]$rawArgs[++$i]; $list.Add($relayUrl) } }
            "--allow" { if ($i + 1 -lt $rawArgs.Count) { $r = [string]$rawArgs[++$i]; $allowedRoots.Add($r); $list.Add($r) } }
        }
    }

    return [PSCustomObject]@{
        Arguments = @($list.ToArray())
        DeviceId = $deviceId
        StateDir = $stateDir
        CredentialFile = $credentialFile
        PrincipalProfile = $principalProfile
        BrowserBridgeTokenFile = $bridgeTokenFile
        RelayCaCert = $relayCaCert
        RelayUrl = $relayUrl
        AllowedRoots = @($allowedRoots.ToArray())
    }
}

function Test-TetherplaneCompatibility {
    param(
        [Parameter(Mandatory = $true)][string]$PackageRoot,
        $Manifest,
        [string]$AgentArgumentsFile,
        [string]$StateDir
    )

    $errors = New-Object System.Collections.Generic.List[string]
    if (-not [Environment]::Is64BitOperatingSystem) {
        $errors.Add("64-bit Windows OS is required")
    }
    $osVersion = [Environment]::OSVersion.Version
    $minBuild = if ($Manifest -and ($Manifest.PSObject.Properties.Name -contains "min_windows_build")) { [int]$Manifest.min_windows_build } else { 10240 }
    if ($osVersion.Build -lt $minBuild) {
        $errors.Add("Windows build $($osVersion.Build) is below required minimum $minBuild")
    }

    $nodeRequired = if ($Manifest -and ($Manifest.PSObject.Properties.Name -contains "node_runtime_required")) { [bool]$Manifest.node_runtime_required } else { $true }
    $minNodeMajor = if ($Manifest -and ($Manifest.PSObject.Properties.Name -contains "min_node_major")) { [int]$Manifest.min_node_major } else { 20 }
    if ($nodeRequired) {
        $nodeCmd = Get-Command node.exe -ErrorAction SilentlyContinue
        if (-not $nodeCmd) {
            $nodeCmd = Get-Command node -ErrorAction SilentlyContinue
        }
        if (-not $nodeCmd) {
            $errors.Add("Node.js runtime is required but not found on PATH")
        }
        else {
            $verRaw = (& $nodeCmd.Source -v 2>$null)
            if ($verRaw -match "^v(\d+)\.") {
                $major = [int]$Matches[1]
                if ($major -lt $minNodeMajor) {
                    $errors.Add("Node.js major version $major is below minimum required $minNodeMajor")
                }
            }
            else {
                $errors.Add("unable to parse Node.js version: $verRaw")
            }
        }
    }

    $parsedArgs = $null
    if ($AgentArgumentsFile) {
        try {
            $parsedArgs = Get-TetherplaneParsedAgentArgs -ArgumentsFilePath $AgentArgumentsFile
        }
        catch {
            $errors.Add("agent arguments validation failed: $($_.Exception.Message)")
        }
    }

    $effectiveState = if ($parsedArgs -and $parsedArgs.StateDir) { $parsedArgs.StateDir } else { $StateDir }
    if ($effectiveState -and (Test-Path -LiteralPath $effectiveState)) {
        $policyPath = Join-Path $effectiveState "policy\synchronized-policy.json"
        if (Test-Path -LiteralPath $policyPath -PathType Leaf) {
            try {
                $policyObj = Read-TetherplaneJson -Path $policyPath
                if ($parsedArgs -and $parsedArgs.DeviceId -and $policyObj.device_id -ne $parsedArgs.DeviceId) {
                    $errors.Add("persisted policy device_id '$($policyObj.device_id)' conflicts with configured device_id '$($parsedArgs.DeviceId)'")
                }
            }
            catch {
                $errors.Add("persisted synchronized-policy.json is corrupt: $($_.Exception.Message)")
            }
        }
    }

    if ($parsedArgs) {
        foreach ($secretPath in @($parsedArgs.CredentialFile, $parsedArgs.BrowserBridgeTokenFile)) {
            if ($secretPath) {
                if (-not (Test-Path -LiteralPath $secretPath -PathType Leaf)) {
                    $errors.Add("referenced secret file is missing: $secretPath")
                }
                else {
                    $secretAcl = Test-TetherplaneDirectoryAcl -Path $secretPath -Kind "SecretFile"
                    if (-not $secretAcl.Valid) {
                        foreach ($iss in $secretAcl.Issues) { $errors.Add($iss) }
                    }
                }
            }
        }
        if ($parsedArgs.PrincipalProfile -and -not (Test-Path -LiteralPath $parsedArgs.PrincipalProfile -PathType Leaf)) {
            $errors.Add("referenced principal profile is missing: $($parsedArgs.PrincipalProfile)")
        }

        # Native validation is deliberately side-effect-free: the CLI parses the
        # exact candidate's configuration and exits before locks or transport.
        if ($errors.Count -eq 0) {
            $candidateTetherd = Join-Path $PackageRoot "bin\tetherd.exe"
            if (-not (Test-Path -LiteralPath $candidateTetherd -PathType Leaf)) {
                $errors.Add("candidate tetherd.exe missing for compatibility validation")
            }
            else {
                $process = $null
                try {
                    $candidateManifest = $Manifest
                    if (-not $candidateManifest) {
                        $candidateManifest = Read-TetherplaneJson -Path (Join-Path $PackageRoot "manifest.json")
                    }
                    $entry = @($candidateManifest.artifacts | Where-Object { $_.path -ceq "bin/tetherd.exe" })
                    if ($entry.Count -ne 1 -or -not (Compare-TetherplaneHashHex -Left (Get-TetherplaneFileSha256 -Path $candidateTetherd) -Right ([string]$entry[0].sha256))) {
                        throw "candidate executable manifest verification failed"
                    }
                    $psi = New-Object System.Diagnostics.ProcessStartInfo
                    $psi.FileName = $candidateTetherd
                    $psi.Arguments = '--validate-arguments-file "' + [IO.Path]::GetFullPath($AgentArgumentsFile) + '"'
                    $psi.WorkingDirectory = [IO.Path]::GetFullPath($PackageRoot)
                    $psi.UseShellExecute = $false
                    $psi.CreateNoWindow = $true
                    $psi.RedirectStandardOutput = $true
                    $psi.RedirectStandardError = $true
                    $process = [System.Diagnostics.Process]::Start($psi)
                    $stdout = $process.StandardOutput.ReadToEndAsync()
                    $stderr = $process.StandardError.ReadToEndAsync()
                    if (-not $process.WaitForExit(15000)) {
                        try { $process.Kill() } catch {}
                        [void]$process.WaitForExit(2000)
                        $errors.Add("candidate executable compatibility check timed out")
                    }
                    elseif ($process.ExitCode -ne 0) {
                        $errors.Add("candidate executable rejected the configuration (exit $($process.ExitCode))")
                    }
                    elseif (-not $stdout.Wait(2000) -or -not $stderr.Wait(2000)) {
                        $errors.Add("candidate executable compatibility output did not close")
                    }
                    else {
                        $summary = $stdout.Result | ConvertFrom-Json
                        if (-not $summary -or $summary.valid -ne $true) {
                            $errors.Add("candidate executable did not attest valid configuration")
                        }
                    }
                }
                catch {
                    # Raw native diagnostics can contain sensitive argument paths.
                    $errors.Add("candidate executable configuration validation failed")
                }
                finally {
                    if ($process) {
                        if (-not $process.HasExited) {
                            try { $process.Kill() } catch {}
                        }
                        $process.Dispose()
                    }
                }
            }
        }
    }

    return [PSCustomObject]@{
        Valid = ($errors.Count -eq 0)
        ParsedArgs = $parsedArgs
        Errors = @($errors.ToArray())
    }
}

function Get-TetherplaneInstallLockKey {
    param(
        [Parameter(Mandatory = $true)][string]$InstallPrefix,
        [string]$StateDir
    )

    $norm = ([IO.Path]::GetFullPath($InstallPrefix).ToLowerInvariant() + "|" + $(if ($StateDir) { [IO.Path]::GetFullPath($StateDir).ToLowerInvariant() } else { "" }))
    $sha = [System.Security.Cryptography.SHA256]::Create()
    try {
        $bytes = [Text.Encoding]::UTF8.GetBytes($norm)
        $hex = ([BitConverter]::ToString($sha.ComputeHash($bytes))).Replace("-", "").ToLowerInvariant()
        return $hex.Substring(0, 16)
    }
    finally {
        $sha.Dispose()
    }
}

function Get-TetherplaneSupervisorMutexName {
    param(
        [Parameter(Mandatory = $true)][string]$InstallPrefix,
        [string]$StateDir
    )
    $key = Get-TetherplaneInstallLockKey -InstallPrefix $InstallPrefix -StateDir $StateDir
    return "Local\TetherplaneAgentSupervisor_$key"
}

function Get-TetherplaneAgentLockInfo {
    param(
        [string]$StateDir,
        [string]$InstanceLockPath
    )

    $metaCandidates = New-Object System.Collections.Generic.List[string]
    if ($StateDir) {
        $metaCandidates.Add((Join-Path ([IO.Path]::GetFullPath($StateDir)) "tetherd.instance.json"))
    }
    if ($InstanceLockPath) {
        $metaCandidates.Add(([IO.Path]::GetFullPath($InstanceLockPath) + ".json"))
    }

    foreach ($metaPath in $metaCandidates) {
        if (Test-Path -LiteralPath $metaPath -PathType Leaf) {
            try {
                $meta = Read-TetherplaneJson -Path $metaPath
                $pidInt = [int]$meta.pid
                $alive = $false
                $proc = Get-Process -Id $pidInt -ErrorAction SilentlyContinue
                if ($null -ne $proc) {
                    try {
                        $alive = (-not $proc.HasExited)
                    }
                    catch {
                        $alive = $true
                    }
                }
                return [PSCustomObject]@{
                    HasMetadata = $true
                    MetaPath = $metaPath
                    Pid = $pidInt
                    Alive = $alive
                    DeviceId = [string]$meta.device_id
                    Executable = [string]$meta.executable
                    LockPath = [string]$meta.lock_path
                }
            }
            catch {
                # Ignore partially written or corrupt metadata; OS lock remains authoritative.
            }
        }
    }

    return [PSCustomObject]@{
        HasMetadata = $false
        MetaPath = $null
        Pid = $null
        Alive = $false
        DeviceId = $null
        Executable = $null
        LockPath = $null
    }
}

function Get-TetherplaneOwnedProcesses {
    param(
        [Parameter(Mandatory = $true)][string]$InstallPrefix,
        [string]$StateDir,
        [string]$DeviceId
    )

    $installFull = [IO.Path]::GetFullPath($InstallPrefix)
    $tetherdExe = Join-Path $installFull "bin\tetherd.exe"
    $tetherdwExe = Join-Path $installFull "bin\tetherdw.exe"
    $supervisorPs1 = Join-Path $installFull "launch\tetherplane-agent.ps1"
    $stateFull = if ($StateDir) { [IO.Path]::GetFullPath($StateDir) } else { $null }

    $authoritativeAgents = New-Object System.Collections.Generic.List[object]
    $authoritativeSupervisors = New-Object System.Collections.Generic.List[object]
    $competingAgents = New-Object System.Collections.Generic.List[object]
    $competingSupervisors = New-Object System.Collections.Generic.List[object]

    $procs = @(Get-CimInstance Win32_Process -ErrorAction SilentlyContinue)
    foreach ($p in $procs) {
        $name = [string]$p.Name
        $exe = [string]$p.ExecutablePath
        $cmd = [string]$p.CommandLine

        $isTetherd = ($name -in @("tetherd.exe", "tetherdw.exe"))
        $isSupervisor = ($name -in @("powershell.exe", "pwsh.exe")) -and ($cmd.IndexOf("tetherplane-agent.ps1", [System.StringComparison]::OrdinalIgnoreCase) -ge 0)

        if ($isTetherd) {
            $matchesInstall = ($exe -and (($exe -ieq $tetherdExe) -or ($exe -ieq $tetherdwExe))) -or
                ($cmd.IndexOf($installFull, [System.StringComparison]::OrdinalIgnoreCase) -ge 0)
            $matchesState = $stateFull -and ($cmd.IndexOf($stateFull, [System.StringComparison]::OrdinalIgnoreCase) -ge 0)
            $matchesDevice = $DeviceId -and ($cmd -match ("--device-id\s+`"?$([regex]::Escape($DeviceId))`"?(\s|$)"))

            if ($matchesInstall) {
                $authoritativeAgents.Add($p)
            }
            elseif ($matchesState -or $matchesDevice) {
                $competingAgents.Add($p)
            }
        }
        elseif ($isSupervisor) {
            $matchesInstall = ($cmd.IndexOf($supervisorPs1, [System.StringComparison]::OrdinalIgnoreCase) -ge 0)
            $matchesState = $stateFull -and ($cmd.IndexOf($stateFull, [System.StringComparison]::OrdinalIgnoreCase) -ge 0)
            if ($matchesInstall) {
                $authoritativeSupervisors.Add($p)
            }
            elseif ($matchesState) {
                $competingSupervisors.Add($p)
            }
        }
    }

    return [PSCustomObject]@{
        AuthoritativeAgents = @($authoritativeAgents.ToArray())
        AuthoritativeSupervisors = @($authoritativeSupervisors.ToArray())
        CompetingAgents = @($competingAgents.ToArray())
        CompetingSupervisors = @($competingSupervisors.ToArray())
    }
}

function Get-TetherplaneShortcutTarget {
    param(
        [Parameter(Mandatory = $true)][string]$ShortcutPath
    )

    if (-not (Test-Path -LiteralPath $ShortcutPath -PathType Leaf)) {
        return $null
    }
    $shell = New-Object -ComObject WScript.Shell
    try {
        $lnk = $shell.CreateShortcut([IO.Path]::GetFullPath($ShortcutPath))
        try {
            return [PSCustomObject]@{
                Path = [IO.Path]::GetFullPath($ShortcutPath)
                TargetPath = [string]$lnk.TargetPath
                Arguments = [string]$lnk.Arguments
                WorkingDirectory = [string]$lnk.WorkingDirectory
                Description = [string]$lnk.Description
            }
        }
        finally {
            $null = [Runtime.InteropServices.Marshal]::ReleaseComObject($lnk)
        }
    }
    finally {
        $null = [Runtime.InteropServices.Marshal]::ReleaseComObject($shell)
    }
}

function Set-TetherplaneShortcutTarget {
    param(
        [Parameter(Mandatory = $true)][string]$ShortcutPath,
        [Parameter(Mandatory = $true)][string]$TargetPath,
        [Parameter(Mandatory = $true)][string]$Arguments,
        [Parameter(Mandatory = $true)][string]$WorkingDirectory,
        [string]$Description = "Tetherplane Connection Control"
    )

    $full = [IO.Path]::GetFullPath($ShortcutPath)
    $parent = Split-Path -Path $full -Parent
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    $shell = New-Object -ComObject WScript.Shell
    try {
        $lnk = $shell.CreateShortcut($full)
        try {
            $lnk.TargetPath = $TargetPath
            $lnk.Arguments = $Arguments
            $lnk.WorkingDirectory = $WorkingDirectory
            $lnk.Description = $Description
            $lnk.Save()
        }
        finally {
            $null = [Runtime.InteropServices.Marshal]::ReleaseComObject($lnk)
        }
    }
    finally {
        $null = [Runtime.InteropServices.Marshal]::ReleaseComObject($shell)
    }
}

function Get-TetherplaneExpectedConnectionControlShortcut {
    param(
        [Parameter(Mandatory = $true)][string]$InstallPrefix,
        [string]$Action = "ui"
    )

    $installFull = [IO.Path]::GetFullPath($InstallPrefix)
    $psExe = Join-Path $env:WINDIR "System32\WindowsPowerShell\v1.0\powershell.exe"
    $ccScript = Join-Path $installFull "launch\tetherplane-connection-control.ps1"
    $args = ('-NoProfile -ExecutionPolicy Bypass -File "' + $ccScript + '" -InstallPrefix "' + $installFull + '" -Action ' + $Action)
    return [PSCustomObject]@{
        TargetPath = $psExe
        Arguments = $args
        WorkingDirectory = $installFull
        ScriptPath = $ccScript
    }
}

function Test-TetherplaneShortcut {
    param(
        [Parameter(Mandatory = $true)][string]$ShortcutPath,
        [Parameter(Mandatory = $true)][string]$InstallPrefix,
        [string]$Action = "ui"
    )

    $expected = Get-TetherplaneExpectedConnectionControlShortcut -InstallPrefix $InstallPrefix -Action $Action
    $actual = Get-TetherplaneShortcutTarget -ShortcutPath $ShortcutPath
    if (-not $actual) {
        return [PSCustomObject]@{ Exists = $false; Valid = $false; Issues = @("shortcut missing: $ShortcutPath"); Actual = $null; Expected = $expected }
    }
    $issues = New-Object System.Collections.Generic.List[string]
    if ($actual.TargetPath -ine $expected.TargetPath) {
        $issues.Add("shortcut TargetPath mismatch: expected '$($expected.TargetPath)' got '$($actual.TargetPath)'")
    }
    if ($actual.Arguments -ne $expected.Arguments) {
        $issues.Add("shortcut Arguments mismatch: expected '$($expected.Arguments)' got '$($actual.Arguments)'")
    }
    if ($actual.WorkingDirectory -ine $expected.WorkingDirectory) {
        $issues.Add("shortcut WorkingDirectory mismatch: expected '$($expected.WorkingDirectory)' got '$($actual.WorkingDirectory)'")
    }
    return [PSCustomObject]@{
        Exists = $true
        Valid = ($issues.Count -eq 0)
        Issues = @($issues.ToArray())
        Actual = $actual
        Expected = $expected
    }
}

function Repair-TetherplaneShortcuts {
    param(
        [Parameter(Mandatory = $true)][string[]]$ShortcutPaths,
        [Parameter(Mandatory = $true)][string]$InstallPrefix,
        [string]$Action = "ui"
    )

    $expected = Get-TetherplaneExpectedConnectionControlShortcut -InstallPrefix $InstallPrefix -Action $Action
    foreach ($path in $ShortcutPaths) {
        Set-TetherplaneShortcutTarget `
            -ShortcutPath $path `
            -TargetPath $expected.TargetPath `
            -Arguments $expected.Arguments `
            -WorkingDirectory $expected.WorkingDirectory `
            -Description "Tetherplane Connection Control"
    }
}

function Test-CommandReferencesTetherplaneAgent {
    param(
        [string]$CommandText,
        [string]$TaskName
    )

    $text = [string]$CommandText
    $name = [string]$TaskName
    if ($text -match "tetherplane-model-worker|model-worker-supervisor|TetherplaneModelWorker|browser-extension-host|TetherplaneAuthenticatedBrowserHost") {
        return $false
    }
    if (($text -match "tetherd(?:w)?\.exe") -or ($text -match "tetherplane-agent\.ps1")) {
        return $true
    }
    if ($name -match "^Tetherplane\s*Agent") {
        return $true
    }
    return $false
}

function Get-TetherplaneLogonRegistrations {
    param(
        [string]$CanonicalTaskName = "Tetherplane Agent",
        [string]$InstallPrefix,
        [string]$TaskStorePath,
        [string]$RunRegistryPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run",
        [string]$StartupDir = ([Environment]::GetFolderPath("Startup"))
    )

    $expectedSupervisor = if ($InstallPrefix) { Join-Path ([IO.Path]::GetFullPath($InstallPrefix)) "launch\tetherplane-agent.ps1" } else { $null }
    $canonicalTasks = New-Object System.Collections.Generic.List[object]
    $redundantTasks = New-Object System.Collections.Generic.List[object]
    $redundantRunValues = New-Object System.Collections.Generic.List[object]
    $redundantStartupShortcuts = New-Object System.Collections.Generic.List[object]

    if ($TaskStorePath) {
        if (Test-Path -LiteralPath $TaskStorePath -PathType Leaf) {
            $store = Read-TetherplaneJson -Path $TaskStorePath
            foreach ($t in @($store.tasks)) {
                $tCmd = ("$($t.execute) $($t.arguments)").Trim()
                if (Test-CommandReferencesTetherplaneAgent -CommandText $tCmd -TaskName ([string]$t.name)) {
                    $entry = [PSCustomObject]@{
                        Kind = "MockTask"
                        Name = [string]$t.name
                        Execute = [string]$t.execute
                        Arguments = [string]$t.arguments
                        MatchesInstall = ($expectedSupervisor -and ($tCmd.IndexOf($expectedSupervisor, [System.StringComparison]::OrdinalIgnoreCase) -ge 0))
                    }
                    if ($entry.Name -eq $CanonicalTaskName -and $canonicalTasks.Count -eq 0) {
                        $canonicalTasks.Add($entry)
                    }
                    else {
                        $redundantTasks.Add($entry)
                    }
                }
            }
        }
    }
    else {
        foreach ($t in @(Get-ScheduledTask -ErrorAction SilentlyContinue)) {
            $firstExec = $null
            $firstArgs = $null
            $actionParts = New-Object System.Collections.Generic.List[string]
            foreach ($act in @($t.Actions)) {
                if ($null -eq $act) { continue }
                $hasExec = ($act.PSObject.Properties.Name -contains "Execute")
                $hasArgs = ($act.PSObject.Properties.Name -contains "Arguments")
                if ($hasExec) {
                    $ex = [string]$act.Execute
                    $ar = if ($hasArgs) { [string]$act.Arguments } else { "" }
                    if ($null -eq $firstExec) {
                        $firstExec = $ex
                        $firstArgs = $ar
                    }
                    $actionParts.Add("$ex $ar")
                }
            }
            $actionText = ($actionParts.ToArray() -join " ").Trim()
            if (Test-CommandReferencesTetherplaneAgent -CommandText $actionText -TaskName $t.TaskName) {
                $entry = [PSCustomObject]@{
                    Kind = "ScheduledTask"
                    Name = $t.TaskName
                    TaskPath = $t.TaskPath
                    Execute = $firstExec
                    Arguments = $firstArgs
                    MatchesInstall = ($expectedSupervisor -and ($actionText.IndexOf($expectedSupervisor, [System.StringComparison]::OrdinalIgnoreCase) -ge 0))
                }
                if ($t.TaskName -eq $CanonicalTaskName -and $t.TaskPath -eq "\" -and @($canonicalTasks).Count -eq 0) {
                    $canonicalTasks.Add($entry)
                }
                else {
                    $redundantTasks.Add($entry)
                }
            }
        }
    }

    if ($RunRegistryPath -and ($RunRegistryPath -like "*.json")) {
        if (Test-Path -LiteralPath $RunRegistryPath -PathType Leaf) {
            $runObj = Read-TetherplaneJson -Path $RunRegistryPath
            foreach ($prop in $runObj.PSObject.Properties) {
                if (Test-CommandReferencesTetherplaneAgent -CommandText ([string]$prop.Value) -TaskName $prop.Name) {
                    $redundantRunValues.Add([PSCustomObject]@{ Name = $prop.Name; Value = [string]$prop.Value; Store = $RunRegistryPath })
                }
            }
        }
    }
    elseif ($RunRegistryPath -and (Test-Path -LiteralPath $RunRegistryPath)) {
        $props = Get-ItemProperty -LiteralPath $RunRegistryPath -ErrorAction SilentlyContinue
        if ($props) {
            foreach ($prop in $props.PSObject.Properties) {
                if ($prop.Name -in @("PSPath", "PSParentPath", "PSChildName", "PSDrive", "PSProvider")) { continue }
                if (Test-CommandReferencesTetherplaneAgent -CommandText ([string]$prop.Value) -TaskName $prop.Name) {
                    $redundantRunValues.Add([PSCustomObject]@{ Name = $prop.Name; Value = [string]$prop.Value; Store = $RunRegistryPath })
                }
            }
        }
    }

    if ($StartupDir -and (Test-Path -LiteralPath $StartupDir -PathType Container)) {
        foreach ($item in @(Get-ChildItem -LiteralPath $StartupDir -File -Force -ErrorAction SilentlyContinue)) {
            $matchesAgent = $false
            if ($item.Extension -ieq ".lnk") {
                $target = Get-TetherplaneShortcutTarget -ShortcutPath $item.FullName
                if ($target -and (Test-CommandReferencesTetherplaneAgent -CommandText "$($target.TargetPath) $($target.Arguments)" -TaskName $item.BaseName)) {
                    $matchesAgent = $true
                }
            }
            elseif ($item.Extension -in @(".ps1", ".cmd", ".bat")) {
                $raw = Get-Content -LiteralPath $item.FullName -Raw -ErrorAction SilentlyContinue
                if ($raw -and (Test-CommandReferencesTetherplaneAgent -CommandText $raw -TaskName $item.BaseName)) {
                    $matchesAgent = $true
                }
            }
            if ($matchesAgent) {
                $redundantStartupShortcuts.Add($item.FullName)
            }
        }
    }

    $canonicalMismatch = (@($canonicalTasks | Where-Object { -not $_.MatchesInstall }).Count -gt 0)
    return [PSCustomObject]@{
        CanonicalTasks = @($canonicalTasks.ToArray())
        CanonicalMismatch = $canonicalMismatch
        RedundantTasks = @($redundantTasks.ToArray())
        RedundantRunValues = @($redundantRunValues.ToArray())
        RedundantStartupEntries = @($redundantStartupShortcuts.ToArray())
        HasRedundancy = (($redundantTasks.Count + $redundantRunValues.Count + $redundantStartupShortcuts.Count) -gt 0)
    }
}

function Sync-TetherplaneLogonRegistrations {
    param(
        [Parameter(Mandatory = $true)][string]$InstallPrefix,
        [string]$CanonicalTaskName = "Tetherplane Agent",
        [switch]$EnsureCanonicalTask,
        [string]$TaskStorePath,
        [string]$RunRegistryPath = "HKCU:\Software\Microsoft\Windows\CurrentVersion\Run",
        [string]$StartupDir = ([Environment]::GetFolderPath("Startup"))
    )

    $installFull = [IO.Path]::GetFullPath($InstallPrefix)
    $supervisorPath = Join-Path $installFull "launch\tetherplane-agent.ps1"
    $expectedArg = '-NoProfile -NonInteractive -WindowStyle Hidden -ExecutionPolicy Bypass -File "' + $supervisorPath + '"'

    $existing = Get-TetherplaneLogonRegistrations `
        -CanonicalTaskName $CanonicalTaskName `
        -InstallPrefix $installFull `
        -TaskStorePath $TaskStorePath `
        -RunRegistryPath $RunRegistryPath `
        -StartupDir $StartupDir

    $removedTasks = New-Object System.Collections.Generic.List[string]
    $removedRun = New-Object System.Collections.Generic.List[string]
    $removedStartup = New-Object System.Collections.Generic.List[string]

    if ($TaskStorePath) {
        $tasks = New-Object System.Collections.Generic.List[object]
        if (Test-Path -LiteralPath $TaskStorePath -PathType Leaf) {
            $store = Read-TetherplaneJson -Path $TaskStorePath
            foreach ($t in @($store.tasks)) {
                $tCmd = ("$($t.execute) $($t.arguments)").Trim()
                if (Test-CommandReferencesTetherplaneAgent -CommandText $tCmd -TaskName ([string]$t.name)) {
                    if ([string]$t.name -ne $CanonicalTaskName) {
                        $removedTasks.Add([string]$t.name)
                    }
                    continue
                }
                $tasks.Add($t)
            }
        }
        if ($EnsureCanonicalTask) {
            $tasks.Add([ordered]@{
                name = $CanonicalTaskName
                execute = "powershell.exe"
                arguments = $expectedArg
                trigger = "AtLogOn"
                run_level = "Limited"
            })
        }
        else {
            foreach ($c in $existing.CanonicalTasks) {
                $tasks.Add([ordered]@{
                    name = $CanonicalTaskName
                    execute = "powershell.exe"
                    arguments = $expectedArg
                    trigger = "AtLogOn"
                    run_level = "Limited"
                })
            }
        }
        Write-TetherplaneJsonAtomic -Path $TaskStorePath -Data ([ordered]@{ tasks = @($tasks.ToArray()) }) -Depth 6
    }
    else {
        foreach ($rt in $existing.RedundantTasks) {
            Stop-ScheduledTask -TaskName $rt.Name -TaskPath $rt.TaskPath -ErrorAction SilentlyContinue
            Unregister-ScheduledTask -TaskName $rt.Name -TaskPath $rt.TaskPath -Confirm:$false
            $removedTasks.Add("$($rt.TaskPath)$($rt.Name)")
        }
        $shouldSetCanonical = $EnsureCanonicalTask -or (@($existing.CanonicalTasks).Count -gt 0 -and $existing.CanonicalMismatch)
        if ($shouldSetCanonical) {
            $existingCanonical = Get-ScheduledTask -TaskName $CanonicalTaskName -ErrorAction SilentlyContinue
            if ($existingCanonical) {
                Stop-ScheduledTask -TaskName $CanonicalTaskName -ErrorAction SilentlyContinue
                Unregister-ScheduledTask -TaskName $CanonicalTaskName -Confirm:$false
            }
            $action = New-ScheduledTaskAction -Execute "powershell.exe" -Argument $expectedArg
            $trigger = New-ScheduledTaskTrigger -AtLogOn
            Register-ScheduledTask -TaskName $CanonicalTaskName -Action $action -Trigger $trigger -RunLevel Limited -Force | Out-Null
        }
    }

    if ($RunRegistryPath -and ($RunRegistryPath -like "*.json") -and (Test-Path -LiteralPath $RunRegistryPath -PathType Leaf)) {
        $runObj = Read-TetherplaneJson -Path $RunRegistryPath
        $kept = [ordered]@{}
        foreach ($prop in $runObj.PSObject.Properties) {
            if (Test-CommandReferencesTetherplaneAgent -CommandText ([string]$prop.Value) -TaskName $prop.Name) {
                $removedRun.Add($prop.Name)
            }
            else {
                $kept[$prop.Name] = $prop.Value
            }
        }
        Write-TetherplaneJsonAtomic -Path $RunRegistryPath -Data $kept -Depth 4
    }
    elseif ($RunRegistryPath -and (Test-Path -LiteralPath $RunRegistryPath)) {
        foreach ($rv in $existing.RedundantRunValues) {
            Remove-ItemProperty -LiteralPath $RunRegistryPath -Name $rv.Name -ErrorAction SilentlyContinue
            $removedRun.Add($rv.Name)
        }
    }

    foreach ($startupFile in $existing.RedundantStartupEntries) {
        Remove-Item -LiteralPath $startupFile -Force -ErrorAction SilentlyContinue
        $removedStartup.Add($startupFile)
    }

    return [PSCustomObject]@{
        RemovedTasks = @($removedTasks.ToArray())
        RemovedRunValues = @($removedRun.ToArray())
        RemovedStartupEntries = @($removedStartup.ToArray())
    }
}

function Add-TetherplaneHistoryEvent {
    param(
        [Parameter(Mandatory = $true)][string]$HistoryPath,
        [Parameter(Mandatory = $true)][object]$Event
    )

    $full = [IO.Path]::GetFullPath($HistoryPath)
    $parent = Split-Path -Path $full -Parent
    if ($parent -and -not (Test-Path -LiteralPath $parent)) {
        New-Item -ItemType Directory -Force -Path $parent | Out-Null
    }
    $line = ($Event | ConvertTo-Json -Depth 8 -Compress) + [Environment]::NewLine
    $enc = New-Object System.Text.UTF8Encoding($false)
    [IO.File]::AppendAllText($full, $line, $enc)
}

function Stop-TetherplaneAuthoritativeAgent {
    param(
        [Parameter(Mandatory = $true)][string]$InstallPrefix,
        [string]$StateDir,
        [string]$ScheduledTaskName = "Tetherplane Agent",
        [string]$TaskStorePath,
        [string]$DeviceId,
        [switch]$IncludeCompeting,
        [switch]$SkipStopTask,
        [int]$WaitSeconds = 10
    )

    $installFull = [IO.Path]::GetFullPath($InstallPrefix)
    if (-not $SkipStopTask -and -not $TaskStorePath -and $ScheduledTaskName) {
        Stop-ScheduledTask -TaskName $ScheduledTaskName -ErrorAction SilentlyContinue
    }

    $procs = Get-TetherplaneOwnedProcesses -InstallPrefix $installFull -StateDir $StateDir -DeviceId $DeviceId
    foreach ($sup in $procs.AuthoritativeSupervisors) {
        if ([int]$sup.ProcessId -eq $PID) { continue }
        Stop-Process -Id ([int]$sup.ProcessId) -Force -ErrorAction SilentlyContinue
    }
    foreach ($agent in $procs.AuthoritativeAgents) {
        Stop-Process -Id ([int]$agent.ProcessId) -Force -ErrorAction SilentlyContinue
    }
    if ($IncludeCompeting) {
        foreach ($sup in $procs.CompetingSupervisors) {
            if ([int]$sup.ProcessId -eq $PID) { continue }
            Stop-Process -Id ([int]$sup.ProcessId) -Force -ErrorAction SilentlyContinue
        }
        foreach ($agent in $procs.CompetingAgents) {
            Stop-Process -Id ([int]$agent.ProcessId) -Force -ErrorAction SilentlyContinue
        }
    }

    $deadline = [DateTime]::UtcNow.AddSeconds($WaitSeconds)
    while ([DateTime]::UtcNow -lt $deadline) {
        $remaining = Get-TetherplaneOwnedProcesses -InstallPrefix $installFull -StateDir $StateDir -DeviceId $DeviceId
        $supLeft = @($remaining.AuthoritativeSupervisors | Where-Object { [int]$_.ProcessId -ne $PID }).Count
        $compSupLeft = if ($IncludeCompeting) { @($remaining.CompetingSupervisors | Where-Object { [int]$_.ProcessId -ne $PID }).Count } else { 0 }
        $compAgentLeft = if ($IncludeCompeting) { @($remaining.CompetingAgents).Count } else { 0 }
        $lock = Get-TetherplaneAgentLockInfo -StateDir $StateDir -InstanceLockPath (Join-Path $installFull "config\agent.instance.lock")
        if ($supLeft -eq 0 -and @($remaining.AuthoritativeAgents).Count -eq 0 -and $compSupLeft -eq 0 -and $compAgentLeft -eq 0 -and (-not $lock.Alive)) {
            break
        }
        Start-Sleep -Milliseconds 150
    }
}

function Backup-TetherplaneInstallPayload {
    param(
        [Parameter(Mandatory = $true)][string]$InstallPrefix,
        [Parameter(Mandatory = $true)][string]$BackupDir
    )

    $installFull = [IO.Path]::GetFullPath($InstallPrefix)
    $backupFull = [IO.Path]::GetFullPath($BackupDir)
    New-Item -ItemType Directory -Force -Path $backupFull | Out-Null

    foreach ($sub in @("bin", "adapters", "protocol", "launch", "relay")) {
        $src = Join-Path $installFull $sub
        if (Test-Path -LiteralPath $src -PathType Container) {
            Copy-TetherplaneTreeClean -SourceDir $src -DestinationDir (Join-Path $backupFull $sub)
        }
    }
    foreach ($file in @("manifest.json", "SHA256SUMS.txt", "README.md", "SECURITY.md", "CONTRIBUTING.md", "LICENSE-MIT", "LICENSE-APACHE", "install-windows.ps1", "update-windows.ps1", "install-model-worker-windows.ps1", "uninstall-windows.ps1")) {
        $src = Join-Path $installFull $file
        if (Test-Path -LiteralPath $src -PathType Leaf) {
            Copy-Item -LiteralPath $src -Destination (Join-Path $backupFull $file) -Force
        }
    }
}

function Restore-TetherplaneInstallPayload {
    param(
        [Parameter(Mandatory = $true)][string]$InstallPrefix,
        [Parameter(Mandatory = $true)][string]$BackupDir
    )

    $installFull = [IO.Path]::GetFullPath($InstallPrefix)
    $backupFull = [IO.Path]::GetFullPath($BackupDir)
    if (-not (Test-Path -LiteralPath (Join-Path $backupFull "manifest.json") -PathType Leaf)) {
        throw "cannot restore backup: manifest.json missing in $backupFull"
    }

    foreach ($sub in @("bin", "adapters", "protocol", "launch", "relay")) {
        $dst = Join-Path $installFull $sub
        if (Test-Path -LiteralPath $dst) {
            Remove-Item -LiteralPath $dst -Recurse -Force
        }
        $src = Join-Path $backupFull $sub
        if (Test-Path -LiteralPath $src -PathType Container) {
            Copy-TetherplaneTreeClean -SourceDir $src -DestinationDir $dst
        }
    }
    foreach ($file in @("manifest.json", "SHA256SUMS.txt", "README.md", "SECURITY.md", "CONTRIBUTING.md", "LICENSE-MIT", "LICENSE-APACHE", "install-windows.ps1", "update-windows.ps1", "install-model-worker-windows.ps1", "uninstall-windows.ps1")) {
        $src = Join-Path $backupFull $file
        $dst = Join-Path $installFull $file
        if (Test-Path -LiteralPath $src -PathType Leaf) {
            Copy-Item -LiteralPath $src -Destination $dst -Force
        }
        elseif (Test-Path -LiteralPath $dst -PathType Leaf) {
            Remove-Item -LiteralPath $dst -Force
        }
    }

    Repair-TetherplaneInstallAcl -InstallPrefix $installFull
}

function Invoke-TetherplaneInterruptedUpdateRecovery {
    param(
        [Parameter(Mandatory = $true)][string]$InstallPrefix,
        [string]$StateDir,
        [string]$ScheduledTaskName = "Tetherplane Agent",
        [string]$TaskStorePath,
        [switch]$CalledFromSupervisor
    )

    $installFull = [IO.Path]::GetFullPath($InstallPrefix)
    $configDir = Join-Path $installFull "config"
    $txPath = Join-Path $configDir "update-state.json"
    $historyPath = Join-Path $configDir "update-history.jsonl"
    $journalMutex = Enter-TetherplaneUpdateJournalMutex -InstallPrefix $installFull
    try {
    $updateLock = Get-TetherplaneUpdateLockInfo -InstallPrefix $installFull
    if ($updateLock -and $updateLock.Alive) { return [PSCustomObject]@{Recovered=$false;Action="deferred_active_updater";UpdaterPid=$updateLock.Pid} }
    if (-not (Test-Path -LiteralPath $txPath -PathType Leaf)) {
        if ($updateLock) { throw "update recovery blocked: lock without transaction journal" }
        return [PSCustomObject]@{ Recovered = $false; Action = "none" }
    }

    $tx = Read-TetherplaneJson -Path $txPath
    $state = [string]$tx.state
    if ($state -in @("idle", "committed", "rolled_back")) {
        if ($updateLock) { return (Resolve-TetherplaneAbandonedTerminalLock -InstallPrefix $installFull -Journal $tx -Lock $updateLock) }
        return [PSCustomObject]@{ Recovered = $false; Action = "none"; State = $state }
    }

    if ($state -eq "verifying" -and ($tx.PSObject.Properties.Name -contains "updater_pid") -and $tx.updater_pid) {
        $updPid = [int]$tx.updater_pid
        if ($updPid -ne $PID) {
            $updProc = Get-CimInstance Win32_Process -Filter ("ProcessId = " + $updPid) -ErrorAction SilentlyContinue
            if ($updProc -and ([string]$updProc.CommandLine).IndexOf("update-windows.ps1", [System.StringComparison]::OrdinalIgnoreCase) -ge 0) {
                return [PSCustomObject]@{ Recovered = $false; Action = "deferred_active_updater"; State = $state; UpdaterPid = $updPid }
            }
        }
    }

    $txId = [string]$tx.tx_id
    if($txId -and $txId -ne "initial-install" -and $txId -notmatch "^upd-\d{14}-[a-f0-9]{8}$"){ throw "interrupted recovery blocked: invalid tx_id '$txId' (fail-closed)" }
    # Validate transaction ownership / device binding
    if($tx.PSObject.Properties.Name -contains "device_id" -and $tx.device_id){
        $curDevice=$null; $recPath=Join-Path $configDir "install.json"; if(Test-Path -LiteralPath $recPath -PathType Leaf){ try{ $r=Read-TetherplaneJson -Path $recPath; $curDevice=[string]$r.device_id }catch{} }
        if($curDevice -and [string]$tx.device_id -ne $curDevice){ throw "interrupted recovery blocked: transaction device_id '$($tx.device_id)' does not match installed '$curDevice'" }
    }
    $stagingDir = if ($tx.staging_dir) { [string]$tx.staging_dir } else { Join-Path $installFull (".update-staging\" + $txId) }
    $backupDir = if ($tx.backup_dir) { [string]$tx.backup_dir } else { Join-Path $installFull (".update-backup\" + $txId) }
    foreach($p in @($stagingDir,$backupDir)){ if($p){ $full=[IO.Path]::GetFullPath($p); if(-not (Test-TetherplanePathInsidePrefix -Candidate $full -Prefix $installFull)){ throw "interrupted recovery blocked: path escapes prefix" }; Test-TetherplaneNoReparsePoint -Path $full } }
    if($tx.PSObject.Properties.Name -contains "authorization_id" -and $tx.authorization_id){ $cPath=Join-Path $installFull "config\consumed-authorizations\$($tx.authorization_id).json"; if(-not (Test-Path -LiteralPath $cPath -PathType Leaf)){ throw "recovery blocked: no consumed authorization for this tx - forged journal" }; try{ $c=Read-TetherplaneJson -Path $cPath; if([string]$c.authorization_id -ne [string]$tx.authorization_id){ throw "authorization_id mismatch" }; if($tx.device_id -and [string]$c.device_id -ne [string]$tx.device_id){ throw "recovery device_id mismatch vs consumption record" }; if($tx.target_manifest_sha256 -and $c.target_manifest_sha256 -and [string]$c.target_manifest_sha256 -ne [string]$tx.target_manifest_sha256){ throw "target binding mismatch" }; if($c.PSObject.Properties.Name -contains "tx_id" -and [string]$c.tx_id -and [string]$c.tx_id -ne [string]$tx.tx_id){ throw "tx_id binding mismatch" } }catch{ if($_.Exception.Message -like "*mismatch*" -or $_.Exception.Message -like "*forged*"){ throw } throw "recovery blocked: consumption record unreadable for $($tx.authorization_id): $($_.Exception.Message)" } }
    # Only allow expected staging/backup prefixes
    if($stagingDir -and -not (Test-TetherplanePathInsidePrefix -Candidate $stagingDir -Prefix (Join-Path $installFull ".update-staging"))){ throw "interrupted recovery blocked: staging_dir outside .update-staging" }
    if($backupDir -and -not (Test-TetherplanePathInsidePrefix -Candidate $backupDir -Prefix (Join-Path $installFull ".update-backup"))){ throw "interrupted recovery blocked: backup_dir outside .update-backup" }
    $prevManifestSha = if ($tx.PSObject.Properties.Name -contains "previous_manifest_sha256") { [string]$tx.previous_manifest_sha256 } else { $null }
    $targetManifestSha = if ($tx.PSObject.Properties.Name -contains "target_manifest_sha256") { [string]$tx.target_manifest_sha256 } else { $null }

    $recoveryClaim = if ($updateLock) { Get-TetherplaneClaimForLock -InstallPrefix $installFull -Lock $updateLock } else { $null }
    if ($updateLock -and ($updateLock.TxId -ne $txId -or -not $recoveryClaim)) { throw "transaction lock/claim mismatch" }

    if ($state -in @("validating", "staged")) {
        $activeManifest = Get-TetherplaneFileSha256 -Path (Join-Path $installFull "manifest.json")
        if (-not $prevManifestSha -or -not (Compare-TetherplaneHashHex -Left $activeManifest -Right $prevManifestSha)) { throw "pre-switch recovery cannot prove unchanged manifest" }
        if ($stagingDir -and (Test-Path -LiteralPath $stagingDir)) {
            Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
        }
        $nextTx = [ordered]@{
            tx_id = $txId
            state = "idle"
            last_tx_status = "aborted_pre_switch"
            active_manifest_sha256 = $prevManifestSha
            previous_manifest_sha256 = $prevManifestSha
            target_manifest_sha256 = $targetManifestSha
            recovered_at_utc = [DateTime]::UtcNow.ToString("o")
        }
        Write-TetherplaneJsonAtomic -Path $txPath -Data $nextTx -Depth 6
        Add-TetherplaneHistoryEvent -HistoryPath $historyPath -Event ([ordered]@{
            ts_utc = $nextTx.recovered_at_utc
            tx_id = $txId
            event = "interrupted_update_recovered"
            action = "cleaned_staging"
            previous_state = $state
        })
        if ($recoveryClaim) { Complete-TetherplaneAuthorizationConsumption -ClaimPath $recoveryClaim.Path -Outcome "aborted_pre_switch" -Reason "interrupted_before_switch" }
        return [PSCustomObject]@{ Recovered = $true; Action = "cleaned_staging"; PreviousState = $state }
    }

    if ($state -in @("backup_ready", "switching", "verifying", "rolling_back")) {
        if (-not (Test-Path -LiteralPath (Join-Path $backupDir "manifest.json") -PathType Leaf)) {
            throw "interrupted update in state '$state' cannot recover: backup manifest missing at $backupDir"
        }
        if (-not $prevManifestSha -or -not (Compare-TetherplaneHashHex -Left $prevManifestSha -Right (Get-TetherplaneFileSha256 -Path (Join-Path $backupDir "manifest.json")))) { throw "interrupted update backup manifest binding mismatch" }
        Stop-TetherplaneAuthoritativeAgent -InstallPrefix $installFull -StateDir $StateDir -ScheduledTaskName $ScheduledTaskName -TaskStorePath $TaskStorePath -SkipStopTask:$CalledFromSupervisor
        Restore-TetherplaneInstallPayload -InstallPrefix $installFull -BackupDir $backupDir

        $includeRelay = $false
        $receiptPath = Join-Path $configDir "install.json"
        if (Test-Path -LiteralPath $receiptPath -PathType Leaf) {
            $receipt = Read-TetherplaneJson -Path $receiptPath
            if ($receipt.PSObject.Properties.Name -contains "include_relay") {
                $includeRelay = [bool]$receipt.include_relay
            }
        }

        $integrity = Test-TetherplaneInstalledIntegrity -InstallPrefix $installFull -IncludeRelay $includeRelay
        if (-not $integrity.Valid -or -not (Compare-TetherplaneHashHex -Left $prevManifestSha -Right $integrity.ManifestSha256)) {
            throw ("interrupted update rollback verification failed: " + ($integrity.Errors -join "; "))
        }
        $aclCheck = Test-TetherplaneDirectoryAcl -Path $installFull -Kind "InstallPrefix" -Recursive
        if (-not $aclCheck.Valid) {
            throw ("interrupted update rollback ACL verification failed: " + ($aclCheck.Issues -join "; "))
        }

        if ($stagingDir -and (Test-Path -LiteralPath $stagingDir)) {
            Remove-Item -LiteralPath $stagingDir -Recurse -Force -ErrorAction SilentlyContinue
        }

        $nextTx = [ordered]@{
            tx_id = $txId
            state = "rolled_back"
            last_tx_status = "recovered_interrupted_update"
            rollback_reason = "interrupted_during_$state"
            previous_manifest_sha256 = $prevManifestSha
            target_manifest_sha256 = $targetManifestSha
            restored_manifest_sha256 = $integrity.ManifestSha256
            active_manifest_sha256 = $integrity.ManifestSha256
            recovered_at_utc = [DateTime]::UtcNow.ToString("o")
        }
        Write-TetherplaneJsonAtomic -Path $txPath -Data $nextTx -Depth 6
        Add-TetherplaneHistoryEvent -HistoryPath $historyPath -Event ([ordered]@{
            ts_utc = $nextTx.recovered_at_utc
            tx_id = $txId
            event = "interrupted_update_recovered"
            action = "rolled_back_from_backup"
            previous_state = $state
            restored_manifest_sha256 = $integrity.ManifestSha256
        })
        if ($recoveryClaim) { Complete-TetherplaneAuthorizationConsumption -ClaimPath $recoveryClaim.Path -Outcome "rolled_back" -Reason "interrupted_switch" }
        return [PSCustomObject]@{
            Recovered = $true
            Action = "rolled_back_from_backup"
            PreviousState = $state
            RestoredManifestSha256 = $integrity.ManifestSha256
        }
    }

    throw "unknown update transaction state: $state"
    } finally { Exit-TetherplaneUpdateJournalMutex -Mutex $journalMutex }
}

function Get-TetherplaneUpdateTrust {
    param([Parameter(Mandatory=$true)][string]$InstallPrefix)
    $trustPath = Join-Path ([IO.Path]::GetFullPath($InstallPrefix)) "config\update-trust.json"
    if (Test-Path -LiteralPath (Join-Path (Split-Path -Parent $trustPath) "update-trust-private.log")) { throw "legacy local signing key detected; updates require owner-authorized external trust rotation" }
    if (-not (Test-Path -LiteralPath $trustPath -PathType Leaf)) { return $null }
    Test-TetherplaneNoReparsePoint -Path $trustPath
    try { $t=Read-TetherplaneJson -Path $trustPath; if($t.trusted_issuers){ foreach($k in @($t.trusted_issuers.PSObject.Properties)){ if($k.Value.PSObject.Properties.Name -contains "hmac_key_base64"){ throw "legacy HMAC trust store rejected - re-provision with RSA asymmetric trust (provision-update-trust.ps1)" } } } return $t } catch { throw "update trust store unreadable at $trustPath : $($_.Exception.Message)" }
}

function Get-TetherplaneAuthorizationCanonicalJson {
    param([Parameter(Mandatory=$true)]$Authorization)
    $exclude = @("signature")
    $ordered = [ordered]@{}
    foreach ($prop in @($Authorization.PSObject.Properties | Sort-Object Name)) {
        if ($prop.Name -in $exclude) { continue }
        $ordered[$prop.Name] = $prop.Value
    }
    return (ConvertTo-Json -InputObject $ordered -Depth 10 -Compress)
}

function Test-TetherplaneUpdateAuthorizationSignature {
    param([Parameter(Mandatory=$true)]$Authorization,[Parameter(Mandatory=$true)]$TrustStore)
    if (-not ($Authorization.PSObject.Properties.Name -contains "signature") -or -not $Authorization.signature) { throw "update authorization is missing required signature" }
    $issuer=[string]$Authorization.issuer
    if (-not $TrustStore.trusted_issuers -or -not ($TrustStore.trusted_issuers.PSObject.Properties.Name -contains $issuer)) { throw "update authorization issuer '$issuer' is not trusted" }
    $entry=$TrustStore.trusted_issuers.$issuer
    $algo=if($entry.PSObject.Properties.Name -contains "algorithm"){ [string]$entry.algorithm } else { "rsa-pkcs1-sha256" }
    if($algo -notin @("rsa-pkcs1-sha256","rsa-pss-sha256")){ throw "unsupported authorization algorithm '$algo' for issuer '$issuer' - expected rsa-pkcs1-sha256" }
    $modB64=$null; $expB64=$null
    if($entry.PSObject.Properties.Name -contains "modulus_base64"){ $modB64=[string]$entry.modulus_base64 }
    if($entry.PSObject.Properties.Name -contains "exponent_base64"){ $expB64=[string]$entry.exponent_base64 }
    if(-not $modB64 -or -not $expB64){
        if($entry.PSObject.Properties.Name -contains "public_key_xml_b64"){
            $xml=[Text.Encoding]::UTF8.GetString([Convert]::FromBase64String([string]$entry.public_key_xml_b64))
            $rsaTmp=New-Object System.Security.Cryptography.RSACryptoServiceProvider
            try{ $rsaTmp.FromXmlString($xml); $p=$rsaTmp.ExportParameters($false); $modB64=[Convert]::ToBase64String($p.Modulus); $expB64=[Convert]::ToBase64String($p.Exponent) } finally { $rsaTmp.Dispose() }
        } else { throw "trusted issuer '$issuer' has no RSA public key (modulus_base64/exponent_base64)" }
    }
    $rsa=New-Object System.Security.Cryptography.RSACryptoServiceProvider
    try{
        $rp=New-Object System.Security.Cryptography.RSAParameters
        $rp.Modulus=[Convert]::FromBase64String($modB64); $rp.Exponent=[Convert]::FromBase64String($expB64)
        $rsa.ImportParameters($rp)
        $canonical=Get-TetherplaneAuthorizationCanonicalJson -Authorization $Authorization
        $data=[Text.Encoding]::UTF8.GetBytes($canonical)
        $sig=[Convert]::FromBase64String([string]$Authorization.signature)
        $ok=$rsa.VerifyData($data, [Security.Cryptography.SHA256]::Create(), $sig)
        if(-not $ok){ throw "update authorization signature verification failed for issuer '$issuer'" }
    } catch { if($_.Exception.Message -like "*verification failed*"){ throw } throw "update authorization signature verification error for issuer '$issuer': $($_.Exception.Message)" } finally { $rsa.Dispose() }
    return $true
}
function Get-TetherplaneConsumedDir { param([Parameter(Mandatory=$true)][string]$InstallPrefix) return (Join-Path ([IO.Path]::GetFullPath($InstallPrefix)) "config\consumed-authorizations") }
function Test-TetherplanePathInsidePrefix { param([string]$Candidate,[string]$Prefix) $c=[IO.Path]::GetFullPath($Candidate); $p=[IO.Path]::GetFullPath($Prefix); return ($c -eq $p -or $c.StartsWith($p + [IO.Path]::DirectorySeparatorChar, [StringComparison]::OrdinalIgnoreCase)) }
function Test-TetherplaneNoReparsePoint { param([string]$Path) try { $item=Get-Item -LiteralPath $Path -Force -ErrorAction Stop; if($item.Attributes -band [IO.FileAttributes]::ReparsePoint){ throw "reparse point detected at $Path" } } catch { if($_.Exception.Message -like "*reparse*"){ throw } } }
function Enter-TetherplaneUpdateJournalMutex {
    param([string]$InstallPrefix)
    $key = Get-TetherplaneInstallLockKey -InstallPrefix $InstallPrefix
    $mutex = New-Object System.Threading.Mutex($false, "Global\TetherplaneUpdateJournal_$key")
    try {
        $acquired = $false
        try { $acquired = $mutex.WaitOne(10000) }
        catch [System.Threading.AbandonedMutexException] { $acquired = $true }
        if (-not $acquired) { throw "update journal busy; retry later" }
        return $mutex
    } catch { $mutex.Dispose(); throw }
}
function Exit-TetherplaneUpdateJournalMutex {
    param($Mutex)
    if ($Mutex) { try { $Mutex.ReleaseMutex() } finally { $Mutex.Dispose() } }
}
function Get-TetherplaneUpdateLockInfo {
    param([string]$InstallPrefix)
    $lp = Join-Path ([IO.Path]::GetFullPath($InstallPrefix)) "config\update.lock"
    if (-not (Test-Path -LiteralPath $lp -PathType Leaf)) { return $null }
    Test-TetherplaneNoReparsePoint -Path $lp
    $raw = [IO.File]::ReadAllText($lp)
    if ($raw -notmatch '^holder:([A-Za-z0-9_-]{16,64}) tx:(upd-\d{14}-[a-f0-9]{8}) pid:(\d+) created:(\S+)$') {
        throw "update recovery blocked: malformed update lock (fail-closed)"
    }
    $holder = $Matches[1]; $tx = $Matches[2]; $holderPid = [int]$Matches[3]
    $created = [DateTimeOffset]::Parse($Matches[4]).UtcDateTime
    if ($holderPid -le 0 -or $created -gt [DateTime]::UtcNow.AddSeconds(5)) { throw "invalid update lock owner or creation time" }
    # $PID is a read-only PowerShell automatic variable; never assign to it.
    $process = Get-Process -Id $holderPid -ErrorAction SilentlyContinue
    $alive = [bool]($process -and -not $process.HasExited)
    if ($alive) {
        try { if ($process.StartTime.ToUniversalTime() -gt $created.AddSeconds(2)) { $alive = $false } } catch {}
    }
    return [PSCustomObject]@{Path=$lp;Holder=$holder;Pid=$holderPid;TxId=$tx;Alive=$alive;LockCreateUtc=$created}
}
function Get-TetherplaneClaimForLock {
    param([string]$InstallPrefix,$Lock)
    $claimPath = Join-Path (Get-TetherplaneConsumedDir -InstallPrefix $InstallPrefix) ($Lock.Holder + ".json")
    if (-not (Test-Path -LiteralPath $claimPath -PathType Leaf)) { return $null }
    Test-TetherplaneNoReparsePoint -Path $claimPath
    $claim = Read-TetherplaneJson -Path $claimPath
    if ([string]$claim.authorization_id -ne $Lock.Holder -or [string]$claim.tx_id -ne $Lock.TxId -or [int]$claim.pid -ne $Lock.Pid) { throw "lock and consumed authorization do not match" }
    $receiptPath = Join-Path $InstallPrefix "config\install.json"
    if (Test-Path -LiteralPath $receiptPath -PathType Leaf) {
        $receipt = Read-TetherplaneJson -Path $receiptPath
        if (($receipt.PSObject.Properties.Name -contains "device_id") -and $receipt.device_id -and [string]$receipt.device_id -ne [string]$claim.device_id) { throw "update recovery blocked: claim targets another device" }
    }
    return [PSCustomObject]@{Path=$claimPath;Claim=$claim}
}
function Resolve-TetherplaneAbandonedTerminalLock {
    param([string]$InstallPrefix,$Journal,$Lock)
    if (-not $Lock -or $Lock.Alive) { throw "cannot reclaim a live or missing update lock" }
    $state = [string]$Journal.state
    $binding = Get-TetherplaneClaimForLock -InstallPrefix $InstallPrefix -Lock $Lock
    $manifest = Join-Path $InstallPrefix "manifest.json"
    $expected = $null
    if ($Journal.PSObject.Properties.Name -contains "active_manifest_sha256") { $expected = [string]$Journal.active_manifest_sha256 }
    if (-not $expected -and $Journal.PSObject.Properties.Name -contains "restored_manifest_sha256") { $expected = [string]$Journal.restored_manifest_sha256 }
    if (-not $expected -and $state -eq "idle" -and $Journal.PSObject.Properties.Name -contains "previous_manifest_sha256") { $expected = [string]$Journal.previous_manifest_sha256 }
    if (-not $expected -or $expected -notmatch '^[a-fA-F0-9]{64}$' -or -not (Test-Path -LiteralPath $manifest -PathType Leaf) -or -not (Compare-TetherplaneHashHex -Left $expected -Right (Get-TetherplaneFileSha256 -Path $manifest))) { throw "terminal journal cannot prove unchanged active manifest" }
    $outcome = "aborted_pre_switch"
    if ($binding) {
        $claim = $binding.Claim
        if ([string]$Journal.tx_id -eq $Lock.TxId -and $state -in @("committed","rolled_back")) {
            $outcome = $state
            $boundHash = if ($state -eq "committed") { [string]$claim.target_manifest_sha256 } elseif ($claim.PSObject.Properties.Name -contains "current_manifest_sha256") { [string]$claim.current_manifest_sha256 } else { $expected }
            if (-not (Compare-TetherplaneHashHex -Left $expected -Right $boundHash)) { throw "terminal claim manifest mismatch" }
        } elseif (($claim.PSObject.Properties.Name -contains "current_manifest_sha256") -and -not (Compare-TetherplaneHashHex -Left $expected -Right ([string]$claim.current_manifest_sha256))) { throw "pre-switch claim manifest mismatch" }
        if ($claim.status -eq "claimed") {
            Complete-TetherplaneAuthorizationConsumption -ClaimPath $binding.Path -Outcome $outcome -Reason "abandoned_updater"
        } elseif ([string]$claim.status -eq $outcome) {
            Remove-Item -LiteralPath $Lock.Path -Force -ErrorAction Stop
        } else { throw "claim terminal state conflicts with journal" }
    } else {
        Remove-Item -LiteralPath $Lock.Path -Force -ErrorAction Stop
        $outcome = "abandoned_before_claim"
    }
    return [PSCustomObject]@{Recovered=$true;Action=$outcome;State=$state;TxId=$Lock.TxId}
}
function Assert-TetherplaneTrustAnchorProtected { param([string]$InstallPrefix) $tp=Join-Path ([IO.Path]::GetFullPath($InstallPrefix)) "config\update-trust.json"; if(-not (Test-Path -LiteralPath $tp -PathType Leaf)){ return } }
function Register-TetherplaneAuthorizationConsumption {
    param([Parameter(Mandatory=$true)][string]$InstallPrefix,[Parameter(Mandatory=$true)]$Authorization,[string]$TxId)
    $installFull=[IO.Path]::GetFullPath($InstallPrefix)
    $journalMutex=Enter-TetherplaneUpdateJournalMutex -InstallPrefix $installFull
    try {
    if ($TxId -notmatch "^upd-\d{14}-[a-f0-9]{8}$") { throw "invalid update tx_id" }
    $authId=[string]$Authorization.authorization_id
    if(-not $authId -or $authId -notmatch "^[a-f0-9]{32}$|^[a-f0-9]{8}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{4}-[a-f0-9]{12}$|^[A-Za-z0-9_-]{16,64}$"){ throw "invalid authorization_id format: $authId" }
    $dir=Get-TetherplaneConsumedDir -InstallPrefix $installFull
    if(-not (Test-Path -LiteralPath $dir)){ New-Item -ItemType Directory -Force -Path $dir | Out-Null; Protect-TetherplanePrivatePath -Path $dir -IsDirectory }
    $claimPath=Join-Path $dir ($authId + ".json")
    # Scan history for malformed entries fail-closed
    $histPath=Join-Path $installFull "config\update-history.jsonl"
    if(Test-Path -LiteralPath $histPath -PathType Leaf){
        $raw=Get-Content -LiteralPath $histPath -Raw -ErrorAction SilentlyContinue
        if($raw -and $raw.Trim()){
            $lines=$raw -split "`n"
            foreach($line in $lines){ if(-not $line.Trim()){continue}; try{ $null=$line | ConvertFrom-Json } catch { throw "authorization consumption blocked: update-history.jsonl is corrupt (fail-closed)" } }
        }
    }
    $lockPath=Join-Path $installFull "config\update.lock"
    try { $lockFs=[IO.File]::Open($lockPath,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None); try{ $lw=New-Object IO.StreamWriter($lockFs,[Text.Encoding]::UTF8); $lw.Write("holder:$authId tx:$TxId pid:$PID created:$([DateTime]::UtcNow.ToString('o'))"); $lw.Flush(); $lockFs.Flush($true) } finally { $lockFs.Dispose() } } catch [IO.IOException] { throw "concurrent update in progress - single-update lock held at $lockPath" }
    $payload=[ordered]@{ current_manifest_sha256=[string]$Authorization.current_manifest_sha256; authorization_id=$authId; issuer=[string]$Authorization.issuer; device_id=[string]$Authorization.device_id; account_id=[string]$Authorization.account_id; status="claimed"; claimed_at_utc=[DateTime]::UtcNow.ToString("o"); tx_id=$TxId; pid=$PID; lock_create_utc=[DateTime]::UtcNow.ToString("o"); target_manifest_sha256=[string]$Authorization.target_manifest_sha256 }
    $json=ConvertTo-Json -InputObject $payload -Depth 6 -Compress
    try{
        $fs=[IO.File]::Open($claimPath,[IO.FileMode]::CreateNew,[IO.FileAccess]::Write,[IO.FileShare]::None)
        try{ $w=New-Object IO.StreamWriter($fs,[Text.Encoding]::UTF8); $w.Write($json); $w.Flush() } finally { $fs.Dispose() }
        Protect-TetherplanePrivatePath -Path $claimPath
    } catch [IO.IOException] { try{ Remove-Item -LiteralPath $lockPath -Force -ErrorAction SilentlyContinue } catch {}; throw "update authorization '$authId' has already been consumed (replay rejected)" }
    return $claimPath
    } finally { Exit-TetherplaneUpdateJournalMutex -Mutex $journalMutex }
}
function Complete-TetherplaneAuthorizationConsumption {
    param([Parameter(Mandatory=$true)][string]$ClaimPath,[Parameter(Mandatory=$true)][string]$Outcome,[string]$Reason)
    $full = [IO.Path]::GetFullPath($ClaimPath)
    $install = Split-Path (Split-Path (Split-Path $full -Parent) -Parent) -Parent
    $journalMutex = Enter-TetherplaneUpdateJournalMutex -InstallPrefix $install
    try {
        $lock = Get-TetherplaneUpdateLockInfo -InstallPrefix $install
        if (-not $lock) { throw "cannot finalize claim without its matching update lock" }
        if ($lock.Alive -and $lock.Pid -ne $PID) { throw "cannot finalize a live updater claim" }
        $binding = Get-TetherplaneClaimForLock -InstallPrefix $install -Lock $lock
        if (-not $binding -or [IO.Path]::GetFullPath($binding.Path) -ine $full) { throw "cannot finalize a different updater's claim" }
        $obj = $binding.Claim
        if ($obj.status -ne "claimed") { throw "consumption record not in claimed state" }
        if ($Outcome -notin @("committed","rolled_back","aborted_pre_switch")) { throw "invalid claim outcome" }
        $obj | Add-Member -NotePropertyName completed_at_utc -NotePropertyValue ([DateTime]::UtcNow.ToString("o")) -Force
        $obj.status=$Outcome
        if($Reason){ $obj | Add-Member -NotePropertyName reason -NotePropertyValue $Reason -Force }
        Write-TetherplaneJsonAtomic -Path $full -Data $obj -Depth 6
        Remove-Item -LiteralPath $lock.Path -Force -ErrorAction Stop
    } finally { Exit-TetherplaneUpdateJournalMutex -Mutex $journalMutex }
}
function Test-TetherplaneUpdateAuthorizationReplay {
    param([Parameter(Mandatory=$true)][string]$AuthorizationId,[Parameter(Mandatory=$true)][string]$InstallPrefix)
    if ($AuthorizationId -notmatch "^[A-Za-z0-9_-]{16,64}$") { throw "invalid authorization_id format" }
    $dir=Get-TetherplaneConsumedDir -InstallPrefix $InstallPrefix
    $p=Join-Path ([IO.Path]::GetFullPath($InstallPrefix)) ("config\consumed-authorizations\" + $AuthorizationId + ".json")
    if(Test-Path -LiteralPath $p -PathType Leaf){ throw "update authorization '$AuthorizationId' has already been consumed (replay rejected)" }
    # also check legacy history for already committed events
    $historyPath=Join-Path ([IO.Path]::GetFullPath($InstallPrefix)) "config\update-history.jsonl"
    if(Test-Path -LiteralPath $historyPath -PathType Leaf){
        foreach ($line in @(Get-Content -LiteralPath $historyPath -ErrorAction Stop)) {
            if (-not $line.Trim()) { continue }
            try { $ev = $line | ConvertFrom-Json } catch { throw "authorization replay check blocked: update-history.jsonl corrupt (fail-closed)" }
            if (-not $ev -or -not ($ev.PSObject.Properties.Name -contains "event") -or -not $ev.event) { throw "authorization replay check blocked: history event missing (fail-closed)" }
            if ($ev.event -in @("update_committed","update_rolled_back","update_consumed")) {
                if (-not ($ev.PSObject.Properties.Name -contains "authorization_id") -or [string]$ev.authorization_id -notmatch "^[A-Za-z0-9_-]{16,64}$") { throw "authorization replay check blocked: authorization event missing valid identity (fail-closed)" }
                if ([string]$ev.authorization_id -eq $AuthorizationId) { throw "update authorization '$AuthorizationId' has already been consumed (replay rejected)" }
            }
        }
    }
}
function New-TetherplaneUpdateTrustStore {
    param([Parameter(Mandatory=$true)][string]$InstallPrefix,[Parameter(Mandatory=$true)][string]$Issuer,[Parameter(Mandatory=$true)][string]$ModulusBase64,[Parameter(Mandatory=$true)][string]$ExponentBase64,[string]$Algorithm="rsa-pkcs1-sha256")
    $trustPath=Join-Path ([IO.Path]::GetFullPath($InstallPrefix)) "config\update-trust.json"
    $data=[ordered]@{ trusted_issuers=[ordered]@{} }
    $data.trusted_issuers[$Issuer]=[ordered]@{ algorithm=$Algorithm; modulus_base64=$ModulusBase64; exponent_base64=$ExponentBase64 }
    Write-TetherplaneJsonAtomic -Path $trustPath -Data $data -Depth 6
    Protect-TetherplanePrivatePath -Path $trustPath
    return $trustPath
}
function New-TetherplaneRsaKeyPair {
    param([int]$KeySize=2048)
    $rsa=New-Object System.Security.Cryptography.RSACryptoServiceProvider($KeySize)
    try{ $privXml=$rsa.ToXmlString($true); $parms=$rsa.ExportParameters($false); return [PSCustomObject]@{ PrivateXml=$privXml; ModulusB64=[Convert]::ToBase64String($parms.Modulus); ExponentB64=[Convert]::ToBase64String($parms.Exponent) } } finally { $rsa.Dispose() }
}

function Test-TetherplanePostUpdateFreshEvidence {
    param([string]$StateDir,[string]$DeviceId,[int]$CandidatePid,[int]$FreshWindowSeconds=15)
    if ($CandidatePid -le 0 -or -not $DeviceId -or $FreshWindowSeconds -le 0) { throw "invalid post-update evidence expectation" }
    $state = [IO.Path]::GetFullPath($StateDir)
    $policyPath = Join-Path $state "policy\synchronized-policy.json"
    $metaPath = Join-Path $state "tetherd.instance.json"
    $readyPath = Join-Path $state "relay-readiness.json"
    foreach ($p in @($policyPath,$metaPath,$readyPath)) {
        if (-not (Test-Path -LiteralPath $p -PathType Leaf)) { throw "post-update authenticated readiness evidence missing" }
        Test-TetherplaneNoReparsePoint -Path $p
    }
    $meta = Read-TetherplaneJson -Path $metaPath
    $ready = Read-TetherplaneJson -Path $readyPath
    $pol = Read-TetherplaneJson -Path $policyPath
    $proc = Get-Process -Id $CandidatePid -ErrorAction SilentlyContinue
    if (-not $proc -or $proc.HasExited -or [int]$meta.pid -ne $CandidatePid -or [int]$ready.pid -ne $CandidatePid) { throw "post-update instance PID mismatch or not live" }
    if ([string]$meta.device_id -ne $DeviceId -or [string]$ready.device_id -ne $DeviceId -or [string]$pol.device_id -ne $DeviceId) { throw "post-update device_id mismatch" }
    if (-not $meta.instance_id -or [string]$ready.instance_id -ne [string]$meta.instance_id -or [int64]$ready.instance_started_at_ms -ne [int64]$meta.started_at_unix_ms) { throw "post-update instance generation mismatch" }
    if (-not $meta.executable -or -not $proc.Path -or [IO.Path]::GetFullPath([string]$meta.executable) -ine [IO.Path]::GetFullPath([string]$proc.Path)) { throw "post-update executable identity mismatch" }
    $started = ([DateTimeOffset]($proc.StartTime.ToUniversalTime())).ToUnixTimeMilliseconds()
    if ([math]::Abs($started - [int64]$meta.started_at_unix_ms) -gt 5000) { throw "post-update process start identity mismatch" }
    $lockInfo = Get-TetherplaneAgentLockInfo -StateDir $state
    if (-not $lockInfo.Alive -or [int]$lockInfo.Pid -ne $CandidatePid) { throw "post-update instance lock mismatch" }
    if ([int]$ready.schema_version -ne 1 -or $ready.observation -ne "authenticated_policy_ack_and_matched_pong" -or -not ([string]$ready.generation).StartsWith("gen-$DeviceId-", [StringComparison]::Ordinal) -or [int64]$ready.policy_revision -lt 1 -or [int64]$ready.policy_revision -ne [int64]$pol.revision) { throw "post-update policy/connection observation mismatch" }
    if (-not (Compare-TetherplaneHashHex -Left ([string]$ready.policy_sha256) -Right (Get-TetherplaneFileSha256 -Path $policyPath))) { throw "post-update policy content mismatch" }
    $now = [DateTimeOffset]::UtcNow.ToUnixTimeMilliseconds()
    $observed = [int64]$ready.observed_at_ms
    if ($observed -lt [int64]$meta.started_at_unix_ms -or $observed -gt $now -or ($now - $observed) -gt ([math]::Min(15,$FreshWindowSeconds)*1000)) { throw "post-update authenticated readiness evidence stale or future-dated" }
    # Local observed authenticated exchange, not a remote workflow attestation.
    return $ready
}

Export-ModuleMember -Function @(
    "Write-TetherplaneUtf8NoBom",
    "Write-TetherplaneJsonAtomic",
    "Read-TetherplaneJson",
    "Add-TetherplaneHistoryEvent",
    "Get-TetherplaneFileSha256",
    "Compare-TetherplaneHashHex",
    "Get-TetherplaneRelativePath",
    "New-TetherplanePackageManifest",
    "Test-TetherplanePackageIntegrity",
    "Test-TetherplaneInstalledIntegrity",
    "Test-TetherplaneCriticalIntegrity",
    "Test-TetherplaneDirectoryAcl",
    "Protect-TetherplanePrivatePath",
    "Repair-TetherplaneInstallAcl",
    "Copy-TetherplaneTreeClean",
    "Get-TetherplaneParsedAgentArgs",
    "Test-TetherplaneCompatibility",
    "Get-TetherplaneInstallLockKey",
    "Get-TetherplaneSupervisorMutexName",
    "Get-TetherplaneAgentLockInfo",
    "Get-TetherplaneOwnedProcesses",
    "Get-TetherplaneShortcutTarget",
    "Set-TetherplaneShortcutTarget",
    "Get-TetherplaneExpectedConnectionControlShortcut",
    "Test-TetherplaneShortcut",
    "Repair-TetherplaneShortcuts",
    "Get-TetherplaneLogonRegistrations",
    "Sync-TetherplaneLogonRegistrations",
    "Stop-TetherplaneAuthoritativeAgent",
    "Backup-TetherplaneInstallPayload",
    "Restore-TetherplaneInstallPayload",
    "Invoke-TetherplaneInterruptedUpdateRecovery",
    "Get-TetherplaneUpdateTrust",
    "Get-TetherplaneAuthorizationCanonicalJson",
    "Test-TetherplaneUpdateAuthorizationSignature",
    "Test-TetherplaneUpdateAuthorizationReplay",
    "Register-TetherplaneAuthorizationConsumption",
    "Complete-TetherplaneAuthorizationConsumption",
    "Get-TetherplaneConsumedDir",
    "Test-TetherplanePathInsidePrefix",
    "New-TetherplaneUpdateTrustStore",
    "New-TetherplaneRsaKeyPair",
    "Test-TetherplanePostUpdateFreshEvidence",
    "Test-TetherplaneNoReparsePoint",
    "Assert-TetherplaneTrustAnchorProtected"
)
