#Requires -Version 7.0
<#
.SYNOPSIS
Starts two WindowsAxon.App instances (LocalA, LocalB) on this computer, plus a local Hub in Central Server mode.

.DESCRIPTION
Each instance runs with --instance <name> and keeps its data in %LOCALAPPDATA%\WindowsAxon\instances\<name>.
Its settings.json is a copy of your settings with the mesh section replaced. API keys are copied to
session-only credentials named WindowsAxon-localmesh/..., so the test never changes your own credentials.
Run Stop-LocalMesh.ps1 to stop the processes and delete the test credentials.

.EXAMPLE
./Start-LocalMesh.ps1 -Mode CentralServer
#>
param(
    [Parameter(Mandatory)][ValidateSet('CentralServer', 'PeerToPeer')][string]$Mode,
    [string]$Configuration = 'Debug')

$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot 'LocalMesh.psm1') -Force

$state = Start-LocalMeshSession -Mode $Mode -Configuration $Configuration

foreach ($process in $state.Processes)
{
    Write-Host "Started $($process.Name) (PID $($process.Id))."
}

if ($Mode -eq 'CentralServer')
{
    Write-Host "Hub UI: $(Get-HubUiUrl)"
}
