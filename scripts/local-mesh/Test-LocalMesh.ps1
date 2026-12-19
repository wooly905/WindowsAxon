#Requires -Version 7.0
<#
.SYNOPSIS
End-to-end test of two real WindowsAxon.App instances in Central Server or Peer-to-Peer mode.

.DESCRIPTION
Starts LocalA and LocalB with Start-LocalMesh.ps1 (and a local Hub in Central Server mode). It types prompts
into each app with UI Automation, then checks each instance's chat history log and the received files:
  1. LocalA asks LocalB a question; LocalB asks LocalA a question.
  2. LocalA sends a file to LocalB; LocalB sends a file to LocalA. SHA-256 must match.
The model in your settings answers the prompts, so the model endpoint must be reachable.

.EXAMPLE
./Test-LocalMesh.ps1 -Mode CentralServer
./Test-LocalMesh.ps1 -Mode PeerToPeer -KeepRunning
#>
param(
    [Parameter(Mandatory)][ValidateSet('CentralServer', 'PeerToPeer')][string]$Mode,
    [string]$Configuration = 'Debug',
    [int]$StepTimeoutSeconds = 300,
    [switch]$KeepRunning)

$ErrorActionPreference = 'Stop'
Import-Module (Join-Path $PSScriptRoot 'LocalMesh.psm1') -Force
Add-Type -AssemblyName UIAutomationClient, UIAutomationTypes

$Auto = [System.Windows.Automation.AutomationElement]
$Scope = [System.Windows.Automation.TreeScope]

function Get-AppWindow
{
    param([int]$ProcessId)

    $condition = [System.Windows.Automation.PropertyCondition]::new($Auto::ProcessIdProperty, $ProcessId)

    return $Auto::RootElement.FindFirst($Scope::Children, $condition)
}

function Find-ByName
{
    param($Root, [string]$Name)

    $condition = [System.Windows.Automation.PropertyCondition]::new($Auto::NameProperty, $Name)

    return $Root.FindFirst($Scope::Descendants, $condition)
}

function Wait-Until
{
    param([scriptblock]$Condition, [int]$TimeoutSeconds, [string]$What)

    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)

    while ((Get-Date) -lt $deadline)
    {
        $value = & $Condition

        if ($value)
        {
            return $value
        }

        Start-Sleep -Milliseconds 500
    }

    throw "Timed out after $TimeoutSeconds s: $What"
}

function Send-Prompt
{
    param([int]$ProcessId, [string]$Text)

    $window = Get-AppWindow $ProcessId
    $commandBox = Wait-Until { $box = Find-ByName $window 'Command text'; if ($box -and $box.Current.IsEnabled) { $box } } 60 'command box is enabled'
    $commandBox.GetCurrentPattern([System.Windows.Automation.ValuePattern]::Pattern).SetValue($Text)
    $send = Wait-Until { Find-ByName $window 'Send' } 10 'Send button'
    $send.GetCurrentPattern([System.Windows.Automation.InvokePattern]::Pattern).Invoke()
}

function Get-ChatEntries
{
    param([string]$Instance, [datetimeoffset]$Since)

    $logs = Join-Path (Get-InstanceFolder $Instance) 'logs'

    if (-not (Test-Path $logs))
    {
        return @()
    }

    return @(Get-ChildItem $logs -Filter 'chat-*.jsonl' |
        Get-Content |
        Where-Object { $_ } |
        ForEach-Object { $_ | ConvertFrom-Json } |
        Where-Object { [datetimeoffset]$_.time -ge $Since })
}

function Wait-ChatEntry
{
    param([string]$Instance, [datetimeoffset]$Since, [scriptblock]$Match, [string]$What)

    return Wait-Until { Get-ChatEntries $Instance $Since | Where-Object $Match | Select-Object -First 1 } $StepTimeoutSeconds $What
}

$results = [Collections.Generic.List[object]]::new()

function Add-Result
{
    param([string]$Test, [bool]$Passed, [string]$Detail)

    $results.Add([pscustomobject]@{ Mode = $Mode; Test = $Test; Result = $(if ($Passed) { 'PASS' } else { 'FAIL' }); Detail = $Detail })
}

function Test-Message
{
    param([string]$From, [string]$To, [int]$FromPid)

    $test = "$From asks $To"

    try
    {
        $marker = "PONG-$([Guid]::NewGuid().ToString('N').Substring(0, 8))"
        $since = [datetimeoffset]::Now
        Send-Prompt $FromPid "@$To Reply with exactly this text and nothing else: $marker"

        $outgoing = Wait-ChatEntry $From $since { $_.direction -eq 'outgoing' -and $_.peerNode -eq $To } "$From outgoing entry"
        $incoming = Wait-ChatEntry $To $since { $_.direction -eq 'incoming' -and $_.peerNode -eq $From -and $_.prompt -like "*$marker*" } "$To incoming entry"
        $passed = $outgoing.status -eq 'answered' -and $outgoing.response -like "*$marker*" -and $incoming.status -eq 'answered'
        Add-Result $test $passed "sender status=$($outgoing.status), receiver status=$($incoming.status), reply contains marker=$($outgoing.response -like "*$marker*")"
    }
    catch
    {
        Add-Result $test $false $_.Exception.Message
    }
}

function Test-FileTransfer
{
    param([string]$From, [string]$To, [int]$FromPid)

    $test = "$From sends file to $To"

    try
    {
        $stateFolder = Get-LocalMeshStateFolder
        $source = Join-Path $stateFolder "files\from-$From-$([Guid]::NewGuid().ToString('N').Substring(0, 8)).bin"
        $destination = Join-Path $stateFolder "received\$To"
        New-Item -ItemType Directory -Force (Split-Path $source), $destination | Out-Null
        [IO.File]::WriteAllBytes($source, [Security.Cryptography.RandomNumberGenerator]::GetBytes(512KB))
        $fileName = Split-Path $source -Leaf

        $since = [datetimeoffset]::Now
        Send-Prompt $FromPid "Use the mesh_send_file tool to send the file '$source' to the computer $To with destinationPath '$destination'. Do nothing else."

        $received = Wait-ChatEntry $To $since { $_.direction -eq 'incoming' -and $_.prompt -like "File transfer: $fileName*" } "$To file transfer entry"
        Wait-ChatEntry $From $since { $_.direction -eq 'local' -and $_.prompt -like "*$fileName*" } "$From finishes its run" | Out-Null

        $saved = Join-Path $destination $fileName
        $hashMatches = (Test-Path $saved) -and (Get-FileHash $saved).Hash -eq (Get-FileHash $source).Hash
        Add-Result $test ($received.status -eq 'answered' -and $hashMatches) "receiver status=$($received.status), SHA-256 matches=$hashMatches"
    }
    catch
    {
        Add-Result $test $false $_.Exception.Message
    }
}

$state = Start-LocalMeshSession -Mode $Mode -Configuration $Configuration

try
{
    $pids = @{}

    foreach ($process in $state.Processes)
    {
        $pids[$process.Name] = $process.Id
    }

    foreach ($pair in @(@('LocalA', 'LocalB'), @('LocalB', 'LocalA')))
    {
        $self, $peer = $pair
        Wait-Until { Get-AppWindow $pids[$self] } 60 "$self window" | Out-Null
        Wait-Until { Find-ByName (Get-AppWindow $pids[$self]) $peer } 90 "$self sees $peer online" | Out-Null
        Write-Host "$self sees $peer."
    }

    Test-Message 'LocalA' 'LocalB' $pids['LocalA']
    Test-Message 'LocalB' 'LocalA' $pids['LocalB']
    Test-FileTransfer 'LocalA' 'LocalB' $pids['LocalA']
    Test-FileTransfer 'LocalB' 'LocalA' $pids['LocalB']
}
catch
{
    Add-Result 'Setup' $false $_.Exception.Message
}
finally
{
    if (-not $KeepRunning)
    {
        Stop-LocalMeshSession
    }
}

$results | Format-Table -AutoSize -Wrap

if ($results | Where-Object Result -eq 'FAIL')
{
    exit 1
}
