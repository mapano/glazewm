param(
  [Parameter(Mandatory)][ValidatePattern('^\d+\.\d+\.\d+$')][string]$VersionNumber,
  [Parameter(Mandatory)][string]$WixPath,
  [Parameter(Mandatory)][string]$UiExtensionPath,
  [string]$Revision = 'HEAD',
  [string]$WorkRoot = [IO.Path]::GetTempPath()
)

$ErrorActionPreference = 'Stop'
$repo = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot '../..')).Path
$wix = (Resolve-Path -LiteralPath $WixPath).Path
$uiExtension = (Resolve-Path -LiteralPath $UiExtensionPath).Path
$version = [version]$VersionNumber
if ($version.Major -gt 255 -or $version.Minor -gt 255 -or $version.Build -gt 65535) {
  throw 'MSI version components must be in the ranges 0–255, 0–255 and 0–65535.'
}
$commit = & git -C $repo rev-parse --verify --end-of-options "$Revision^{commit}"
if ($LASTEXITCODE -ne 0) { throw 'Unable to resolve source revision.' }

$out = (New-Item -ItemType Directory -Force -Path (Join-Path $repo 'out')).FullName
$destination = Join-Path $out "GlazeWM-$VersionNumber-preview-x64.msi"
if (Test-Path -LiteralPath $destination) { throw "Installer already exists at $destination" }
$workParent = (Resolve-Path -LiteralPath $WorkRoot).Path
# WiX 4's cabinet builder requires paths it can encode.
if ($workParent -match '[^\u0020-\u007E]') { throw 'Pass an ASCII-only build directory as -WorkRoot for WiX 4.' }
$runId = [guid]::NewGuid().ToString('N').Substring(0, 10)
$logs = (New-Item -ItemType Directory -Path (Join-Path $out "msi-$VersionNumber-x64-$runId")).FullName
$work = (New-Item -ItemType Directory -Path (Join-Path $workParent "glazewm-msi-work-$runId")).FullName
$oldVersion = $env:VERSION_NUMBER
$oldRevision = $env:WM_SOURCE_REVISION

function Invoke-Logged {
  param([string]$Executable, [string[]]$Arguments, [string]$Log)
  & $Executable @Arguments *> $Log
  if ($LASTEXITCODE -ne 0) {
    Get-Content -LiteralPath $Log -Tail 30 | Write-Host
    throw "$Executable exited with code $LASTEXITCODE. See $Log"
  }
}

function Get-PeMachine {
  param([string]$File)
  $reader = [IO.BinaryReader]::new([IO.File]::OpenRead($File))
  try {
    if ($reader.ReadUInt16() -ne 0x5a4d) { throw "Missing MZ header in $File" }
    $reader.BaseStream.Position = 0x3c
    $reader.BaseStream.Position = $reader.ReadUInt32()
    if ($reader.ReadUInt32() -ne 0x00004550) { throw "Missing PE header in $File" }
    return $reader.ReadUInt16()
  } finally { $reader.Dispose() }
}

try {
  $archive = Join-Path $work 'source.zip'
  $source = Join-Path $work 'source'
  Invoke-Logged git @('-C', $repo, 'archive', '--format=zip', "--output=$archive", $commit) (Join-Path $logs 'source.log')
  Expand-Archive -LiteralPath $archive -DestinationPath $source
  $target = Join-Path $work 'target'
  $installer = Join-Path $work 'package.msi'
  $intermediate = (New-Item -ItemType Directory -Path (Join-Path $work 'wix')).FullName
  $expanded = Join-Path $work 'extracted'
  $manifest = Join-Path $work 'package.wxs'
  $env:VERSION_NUMBER = $VersionNumber
  $env:WM_SOURCE_REVISION = $commit.Substring(0, 12)

  Push-Location -LiteralPath $source
  try {
    Invoke-Logged cargo @('build', '--locked', '--offline', '--release', '--target', 'x86_64-pc-windows-msvc', '--target-dir', $target, '-p', 'wm', '-p', 'wm-cli', '-p', 'wm-watcher') (Join-Path $logs 'cargo.log')
    $payload = (New-Item -ItemType Directory -Force -Path 'out/x64').FullName
    $files = [ordered]@{
      Custom_RootExe = 'glazewm.exe'
      Custom_CliExe = 'glazewm-cli.exe'
      Custom_RootWatcherExe = 'glazewm-watcher.exe'
    }
    foreach ($name in $files.Values) {
      Copy-Item -LiteralPath (Join-Path $target "x86_64-pc-windows-msvc/release/$name") -Destination $payload
    }
    Invoke-Logged $wix @('build', '-arch', 'x64', '-ext', $uiExtension, '-out', $installer, '-intermediateFolder', $intermediate, 'resources/wix/standalone.wxs', 'resources/wix/standalone-ui.wxs', '-d', "VERSION_NUMBER=$VersionNumber", '-d', 'EXE_DIR=out/x64') (Join-Path $logs 'wix-build.log')
    Invoke-Logged $wix @('msi', 'decompile', '-x', $expanded, '-out', $manifest, '-intermediateFolder', $intermediate, $installer) (Join-Path $logs 'wix-verify.log')

    [xml]$xml = Get-Content -Raw -LiteralPath $manifest
    $package = $xml.DocumentElement.SelectSingleNode('*[local-name()="Package"]')
    if ($package.Version -ne $VersionNumber -or $package.UpgradeCode -ne '{EF0F849B-D90D-4647-BB26-730C6FCE5F9E}') {
      throw 'MSI version or upgrade identifier does not match the release.'
    }
    $hashes = [ordered]@{}
    foreach ($entry in $files.GetEnumerator()) {
      $exe = Join-Path $payload $entry.Value
      $embedded = Join-Path $expanded "File/$($entry.Key)"
      $hash = (Get-FileHash -LiteralPath $exe -Algorithm SHA256).Hash
      if ((Get-FileHash -LiteralPath $embedded -Algorithm SHA256).Hash -ne $hash) { throw "MSI payload differs for $($entry.Value)" }
      if ((Get-PeMachine $embedded) -ne 0x8664) { throw "MSI payload is not x64 for $($entry.Value)" }
      if ((Get-Item -LiteralPath $exe).VersionInfo.FileVersion -ne "$VersionNumber.0") { throw "Version mismatch for $($entry.Value)" }
      if ($entry.Key -ne 'Custom_RootWatcherExe') {
        $versionLog = Join-Path $logs "$($entry.Value)-version.log"
        $process = Start-Process -FilePath $exe -ArgumentList '--version' -WindowStyle Hidden -Wait -PassThru `
          -RedirectStandardOutput $versionLog -RedirectStandardError "$versionLog.stderr"
        $reportedVersion = Get-Content -LiteralPath $versionLog -Raw
        if ($process.ExitCode -ne 0 -or ([string]$reportedVersion).Trim() -ne "glazewm $VersionNumber") {
          throw "Unexpected --version result for $exe. See $versionLog"
        }
      }
      $hashes[$entry.Value] = $hash
    }
    [ordered]@{
      revision = $commit
      version = $VersionNumber
      productCode = $package.ProductCode
      upgradeCode = $package.UpgradeCode
      architecture = 'x64'
      installerSha256 = (Get-FileHash -LiteralPath $installer -Algorithm SHA256).Hash
      payloadSha256 = $hashes
    } | ConvertTo-Json -Depth 4 | Set-Content -LiteralPath (Join-Path $logs 'verification.json') -Encoding UTF8
    Move-Item -LiteralPath $installer -Destination $destination
  } finally { Pop-Location }
  Write-Output "Verified installer: $destination"
  Write-Output "Build and verification logs: $logs"
} finally {
  $env:VERSION_NUMBER = $oldVersion
  $env:WM_SOURCE_REVISION = $oldRevision
  $resolved = (Resolve-Path -LiteralPath $work).Path
  if ($resolved -ne (Join-Path $workParent "glazewm-msi-work-$runId")) { throw "Unexpected cleanup path: $resolved" }
  Remove-Item -LiteralPath $resolved -Recurse -Force
}
