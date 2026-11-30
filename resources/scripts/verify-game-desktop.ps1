param(
  [string]$CliPath = 'C:\Program Files\glzr.io\GlazeWM\cli\glazewm.exe'
)
$ErrorActionPreference = 'Stop'
$root = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$directory = Join-Path $root ('out/Games/native-desktop-test-' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $directory -Force | Out-Null
$executable = Join-Path $directory 'GameDesktopFixture.exe'
$source = Join-Path $PSScriptRoot 'GameDesktopFixture.cs'
& 'C:\Windows\Microsoft.NET\Framework64\v4.0.30319\csc.exe' /nologo /target:winexe /reference:System.Windows.Forms.dll /reference:System.Drawing.dll "/out:$executable" $source
if ($LASTEXITCODE -ne 0) { throw 'Fixture compilation failed.' }

function Query([string]$name) {
  $response = (& $CliPath query $name | ConvertFrom-Json)
  if (-not $response.success) { throw $response.error }
  return $response.data
}
function Wait-For([scriptblock]$check, [string]$description) {
  $deadline = [DateTime]::UtcNow.AddSeconds(15)
  do {
    if (& $check) { return }
    Start-Sleep -Milliseconds 200
  } while ([DateTime]::UtcNow -lt $deadline)
  throw "Timeout: $description"
}
function Toggle {
  $response = (& $CliPath command wm-toggle-game-desktop | ConvertFrom-Json)
  if (-not $response.success) { throw $response.error }
}
$initial = (Query 'game-desktop').gameDesktop
if (-not $initial.enabled -or $initial.suspended) { throw 'Start this verification on the work desktop with game isolation enabled.' }
if ($initial.windows.Count -gt 0) { throw 'Close real games before running the isolated fixture verification.' }
$layoutPath = Join-Path $env:USERPROFILE '.glzr/glazewm/config.layout.json'
$layoutHash = (Get-FileHash -LiteralPath $layoutPath).Hash
$results = [ordered]@{ startedUtc = [DateTime]::UtcNow.ToString('o'); initial = $initial }
$fixture = $null
try {
  $fixture = Start-Process -FilePath $executable -ArgumentList @(('"' + $directory + '"')) -WindowStyle Hidden -PassThru
  Wait-For { Test-Path (Join-Path $directory 'handle.txt') } 'test window creation'
  $script:fixtureHandle = [long](Get-Content (Join-Path $directory 'handle.txt'))
  Wait-For { @( (Query 'windows').windows | Where-Object handle -eq $script:fixtureHandle ).Count -eq 1 } 'windowed fixture is managed'
  if (@((Query 'game-desktop').gameDesktop.windows | Where-Object { $_ -eq $script:fixtureHandle }).Count -ne 0) { throw 'Windowed application was routed.' }
  $results.windowedManaged = $true
  Set-Content (Join-Path $directory 'command.txt') 'fullscreen'
  Wait-For { $state = (Query 'game-desktop').gameDesktop; $state.suspended -and $state.windows -contains $script:fixtureHandle } 'fullscreen transfer and follow'
  $routed = (Query 'game-desktop').gameDesktop
  $results.routed = $routed
  if (@((Query 'windows').windows | Where-Object handle -eq $script:fixtureHandle).Count -ne 0) { throw 'Fullscreen game remains in GlazeWM model.' }
  $blocked = (& $CliPath command wm-redraw | ConvertFrom-Json)
  if ($blocked.success) { throw 'GlazeWM command was allowed on the game desktop.' }
  $results.glazeCommandsBlocked = $true
  Toggle
  Wait-For { -not (Query 'game-desktop').gameDesktop.suspended } 'return to work'
  if ((Query 'game-desktop').gameDesktop.returnDesktopId -ne $initial.returnDesktopId) { throw 'Wrong return desktop.' }
  $results.returnedToOriginalDesktop = $true
  Toggle
  Wait-For { (Query 'game-desktop').gameDesktop.suspended } 'return to game'
  if ((Query 'game-desktop').gameDesktop.desktopId -ne $routed.desktopId) { throw 'Toggle created another games desktop.' }
  $results.reusedSameGamesDesktop = $true
  Set-Content (Join-Path $directory 'command.txt') 'close'
  Wait-For { $state = (Query 'game-desktop').gameDesktop; -not $state.suspended -and $state.windows.Count -eq 0 } 'automatic work return after closing last game'
  if ((Get-FileHash -LiteralPath $layoutPath).Hash -ne $layoutHash) { throw 'Layout history file changed.' }
  $results.layoutMemoryRemainsDisabled = $true
  $results.success = $true
} finally {
  Set-Content (Join-Path $directory 'command.txt') 'close'
  if ($fixture -and -not $fixture.HasExited) {
    if (-not $fixture.WaitForExit(3000)) { $fixture.Kill() }
  }
  if ((Query 'game-desktop').gameDesktop.suspended) { Toggle }
  $results.finishedUtc = [DateTime]::UtcNow.ToString('o')
  $results | ConvertTo-Json -Depth 8 | Set-Content (Join-Path $directory 'result.json') -Encoding utf8
  Write-Output (Join-Path $directory 'result.json')
}
