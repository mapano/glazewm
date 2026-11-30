$ErrorActionPreference = 'Stop'
$root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$cli = 'C:\Program Files\glzr.io\GlazeWM\cli\glazewm.exe'
function Query([string]$name) {
  $response = (& $cli query $name | ConvertFrom-Json)
  if (-not $response.success) { throw $response.error }
  return $response.data
}
$desktop = (Query 'game-desktop').gameDesktop
if ($desktop.suspended -or $desktop.windows.Count) { throw 'Run only after gaming has finished.' }
if ((Query 'paused')) { throw 'WM is paused.' }
$directory = Join-Path $root ('out/admission-fixture-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $directory | Out-Null
# Existing Code workspace rule is used; live configuration is never edited.
$exe = Join-Path $directory 'Code.exe'
& 'C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe' /nologo /target:winexe /reference:System.Windows.Forms.dll /reference:System.Drawing.dll ("/out:$exe") (Join-Path $PSScriptRoot 'DelayedAdmissionFixture.cs')
if ($LASTEXITCODE) { throw 'Fixture compilation failed.' }
$before = (Query 'windows').windows
$process = $null
$result = [ordered]@{ started = [DateTime]::UtcNow.ToString('o'); passed = $false }
try {
  $process = Start-Process $exe -ArgumentList ('"' + $directory + '"') -PassThru -WindowStyle Hidden
  $deadline = [DateTime]::UtcNow.AddSeconds(10)
  while (-not (Test-Path (Join-Path $directory 'handle.txt'))) {
    if ([DateTime]::UtcNow -gt $deadline) { throw 'No fixture HWND.' }
    Start-Sleep -Milliseconds 100
  }
  $handle = [long](Get-Content (Join-Path $directory 'handle.txt'))
  if (@((Query 'windows').windows | Where-Object handle -eq $handle).Count) { throw 'Tool window was admitted prematurely.' }
  $result.initiallyExcluded = $true
  Set-Content (Join-Path $directory 'command.txt') 'admit'
  $deadline = [DateTime]::UtcNow.AddSeconds(12)
  do {
    Start-Sleep -Milliseconds 200
    $window = @((Query 'windows').windows | Where-Object handle -eq $handle)
  } while (-not $window.Count -and [DateTime]::UtcNow -lt $deadline)
  if ($window.Count -ne 1) { throw 'Eligible window was not recovered by cleanup.' }
  if ([long](Get-Content (Join-Path $directory 'eligible.txt')) -ne $handle) { throw 'Fixture recreated its HWND.' }
  $result.handle = $handle
  $result.sameWindowRecovered = $true
  function Contains-Handle($node, $target) {
    if ($node.handle -eq $target) { return $true }
    foreach ($child in $node.children) { if (Contains-Handle $child $target) { return $true } }
    return $false
  }
  $workspace = @((Query 'workspaces').workspaces | Where-Object { Contains-Handle $_ $handle })
  if ($workspace.Count -ne 1 -or $workspace[0].name -ne '2') { throw 'Code workspace assignment was not applied.' }
  $result.workspace = $workspace[0].name
  $result.passed = $true
} finally {
  Set-Content (Join-Path $directory 'command.txt') 'close'
  if ($process) { [void]$process.WaitForExit(5000) }
  $result.finished = [DateTime]::UtcNow.ToString('o')
  $result | ConvertTo-Json | Set-Content (Join-Path $directory 'result.json')
  Write-Output (Join-Path $directory 'result.json')
}
if (@($before | Where-Object handle -notin (Query 'windows').windows.handle).Count) { throw 'An existing application left the WM model during verification.' }
Get-Content (Join-Path $directory 'result.json')
