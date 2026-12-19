#Requires -Version 7.0
<#
.SYNOPSIS
Stops the processes that Start-LocalMesh.ps1 started and deletes the test credentials.

.PARAMETER RemoveInstanceData
Also deletes the instance folders under %LOCALAPPDATA%\WindowsAxon\instances and the local Hub data.
Without it, the logs stay for inspection.
#>
param([switch]$RemoveInstanceData)

$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot 'LocalMesh.psm1') -Force

Stop-LocalMeshSession -RemoveInstanceData:$RemoveInstanceData
