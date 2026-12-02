param(
  [Parameter(Mandatory=$true)][string]$OutputDirectory
)
$ErrorActionPreference = 'Stop'
$root = Split-Path $PSScriptRoot -Parent
$node = (Get-Command node.exe -ErrorAction Stop).Source
$ext = Join-Path $root 'extension\browser'
$bridge = Join-Path $root 'browser\bridge'
$hostSource = Join-Path $root 'packaging\browser-host\host.mjs'
$manifestPath = Join-Path $ext 'manifest.json'
$manifest = [IO.File]::ReadAllText($manifestPath) | ConvertFrom-Json
$expectedAssets = @('manifest.json','pair.html','dist/background.js','dist/pair.js','icons/icon16.png','icons/icon48.png','icons/icon128.png')
$referenced = @($manifest.background.service_worker,$manifest.action.default_popup,'dist/pair.js') + @($manifest.icons.PSObject.Properties.Value) + @($manifest.action.default_icon.PSObject.Properties.Value)
if (@($referenced | Where-Object { $_ -notin $expectedAssets }).Count -gt 0) { throw 'Unexpected manifest asset' }
foreach ($size in @(16,48,128)) {
  if ($manifest.icons."$size" -ne "icons/icon$size.png" -or $manifest.action.default_icon."$size" -ne "icons/icon$size.png") { throw 'Manifest must use the verified PNG assets' }
}
$extFiles = [ordered]@{}
foreach ($asset in $expectedAssets) {
  $source = Join-Path $ext $asset
  if (-not (Test-Path -LiteralPath $source -PathType Leaf)) { throw "Missing extension asset: $asset" }
  $extFiles[$asset] = $source
}
Add-Type -AssemblyName System.Drawing
foreach ($size in @(16,48,128)) {
  $image = [Drawing.Image]::FromFile($extFiles["icons/icon$size.png"])
  try {
    if ($image.Width -ne $size -or $image.Height -ne $size -or $image.RawFormat.Guid -ne [Drawing.Imaging.ImageFormat]::Png.Guid) { throw "Invalid PNG icon: $size" }
  } finally { $image.Dispose() }
}
$hostFiles = [ordered]@{'host.mjs'=$hostSource}
$dist = Join-Path $bridge 'dist'
foreach ($name in @('rpc-server.js','extension-session.js','extension-backend.js','pairing.js')) {
  if (-not (Test-Path -LiteralPath (Join-Path $dist $name) -PathType Leaf)) { throw "Browser host build incomplete: $name" }
}
foreach ($file in @(Get-ChildItem -LiteralPath $dist -File | Sort-Object Name)) {
  if ($file.Name -match '\.(js|d\.ts)$') { $hostFiles['dist/'+$file.Name] = $file.FullName }
}
$wsManifest = Join-Path $bridge 'node_modules\ws\package.json'
if (-not (Test-Path -LiteralPath $wsManifest -PathType Leaf)) { throw 'Pinned ws dependency not installed' }
$wsRoot = Split-Path $wsManifest -Parent
$wsPackage = [IO.File]::ReadAllText($wsManifest) | ConvertFrom-Json
if ($wsPackage.name -ne 'ws' -or $wsPackage.version -ne '8.21.3') { throw 'Unexpected ws package version' }
foreach ($name in @('package.json','LICENSE','index.js','wrapper.mjs','browser.js')) {
  $source = Join-Path $wsRoot $name
  if (-not (Test-Path -LiteralPath $source -PathType Leaf)) { throw "Missing ws runtime asset: $name" }
  $hostFiles['node_modules/ws/'+$name] = $source
}
foreach ($file in @(Get-ChildItem -LiteralPath (Join-Path $wsRoot 'lib') -File -Filter '*.js' | Sort-Object Name)) {
  $hostFiles['node_modules/ws/lib/'+$file.Name] = $file.FullName
}
if (Test-Path -LiteralPath $OutputDirectory) {
  if (@(Get-ChildItem -LiteralPath $OutputDirectory -Force).Count -gt 0) { throw 'Output directory must be empty' }
} else { New-Item -ItemType Directory -Path $OutputDirectory | Out-Null }
$OutputDirectory = (Resolve-Path -LiteralPath $OutputDirectory).Path
Add-Type -AssemblyName System.IO.Compression
Add-Type -AssemblyName System.IO.Compression.FileSystem
$packageJson = '{"name":"@tetherplane/browser-host","version":"0.1.0","private":true,"type":"module","dependencies":{"ws":"8.21.3"}}'
$packageFile = Join-Path $OutputDirectory 'browser-host-package.json'
[IO.File]::WriteAllText($packageFile,$packageJson,(New-Object Text.UTF8Encoding($false)))
$hostFiles['package.json'] = $packageFile
function New-VerifiedArchive([string]$name,$files) {
  $target = Join-Path $OutputDirectory $name
  $stream = [IO.File]::Open($target,[IO.FileMode]::CreateNew)
  try {
    $archive = New-Object IO.Compression.ZipArchive($stream,[IO.Compression.ZipArchiveMode]::Create,$false)
    try {
      foreach ($rel in @($files.Keys | Sort-Object)) {
        $entry = $archive.CreateEntry($rel,[IO.Compression.CompressionLevel]::Optimal)
        $entry.LastWriteTime = [DateTimeOffset]::Parse('2000-01-01T00:00:00Z')
        $inputStream = [IO.File]::OpenRead($files[$rel])
        try {
          $destination = $entry.Open()
          try { $inputStream.CopyTo($destination) } finally { $destination.Dispose() }
        } finally { $inputStream.Dispose() }
      }
    } finally { $archive.Dispose() }
  } finally { $stream.Dispose() }
  $archive = [IO.Compression.ZipFile]::OpenRead($target)
  try {
    if ($archive.Entries.Count -ne $files.Count) { throw 'Archive entry count mismatch' }
    $verified = @(foreach ($entry in $archive.Entries) {
      if (-not $files.Contains($entry.FullName)) { throw "Unexpected archive entry: $($entry.FullName)" }
      $input = $entry.Open()
      try { $hash = [BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($input)).Replace('-','') } finally { $input.Dispose() }
      if ($hash -ne (Get-FileHash -LiteralPath $files[$entry.FullName] -Algorithm SHA256).Hash) { throw "Archive entry hash mismatch: $($entry.FullName)" }
      [pscustomobject]@{ path=$entry.FullName; sha256=$hash; bytes=$entry.Length }
    })
  } finally { $archive.Dispose() }
  [pscustomobject]@{name=$name;path=$target;sha256=(Get-FileHash -LiteralPath $target -Algorithm SHA256).Hash;entries=$verified}
}
$archives = @(New-VerifiedArchive 'extension-host.zip' $extFiles; New-VerifiedArchive 'browser-host.zip' $hostFiles)
$result = [ordered]@{classification='VERIFIED_ARCHIVE_CONTENTS_NOT_INSTALLED';wsVersion=$wsPackage.version;archives=$archives}
[IO.File]::WriteAllText((Join-Path $OutputDirectory 'browser-package-manifest.json'),($result | ConvertTo-Json -Depth 6),(New-Object Text.UTF8Encoding($false)))
$result | ConvertTo-Json -Depth 6 -Compress
