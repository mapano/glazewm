param(
  [Parameter(Mandatory)][string]$CliPath,
  [switch]$IsolatedSession,
  [switch]$PrepareOnly
)

& (Join-Path $PSScriptRoot 'verify-wm-session.ps1') -Scenario DelayedAdmission @PSBoundParameters
