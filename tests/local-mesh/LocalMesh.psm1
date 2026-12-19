#Requires -Version 7.0
# Shared helpers for running a local Hub and several WindowsAxon.App instances on one computer.
Set-StrictMode -Version Latest

$script:RepoRoot = (Resolve-Path (Join-Path $PSScriptRoot '..\..')).Path
$script:CredentialPrefix = 'WindowsAxon-localmesh/'
$script:StateFolder = Join-Path ([IO.Path]::GetTempPath()) 'WindowsAxon-localmesh'
$script:StateFile = Join-Path $script:StateFolder 'state.json'
$script:InstanceRoot = Join-Path $env:LOCALAPPDATA 'WindowsAxon\instances'
$script:HubPort = 5250
# The Hub serves its web UI on a separate port; every request to that port goes to the UI.
$script:HubUiPort = 5251
$script:HubUrl = "ws://127.0.0.1:$($script:HubPort)/ws"

Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.Runtime.InteropServices;

public static class LocalMeshCredentials
{
    private const uint Generic = 1;
    private const uint PersistSession = 1;

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct Credential
    {
        public uint Flags;
        public uint Type;
        public string TargetName;
        public string Comment;
        public long LastWritten;
        public uint BlobSize;
        public IntPtr Blob;
        public uint Persist;
        public uint AttributeCount;
        public IntPtr Attributes;
        public string TargetAlias;
        public string UserName;
    }

    [DllImport("advapi32.dll", EntryPoint = "CredReadW", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool CredRead(string target, uint type, uint flags, out IntPtr credential);

    [DllImport("advapi32.dll", EntryPoint = "CredWriteW", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool CredWrite(ref Credential credential, uint flags);

    [DllImport("advapi32.dll", EntryPoint = "CredDeleteW", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern bool CredDelete(string target, uint type, uint flags);

    [DllImport("advapi32.dll")]
    private static extern void CredFree(IntPtr buffer);

    // Copies the secret without returning it to the caller.
    public static void Copy(string source, string target)
    {
        IntPtr pointer;
        if (!CredRead(source, Generic, 0, out pointer))
        {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "Credential not found: " + source);
        }

        try
        {
            var credential = Marshal.PtrToStructure<Credential>(pointer);
            WriteBlob(target, credential.Blob, credential.BlobSize);
        }
        finally
        {
            CredFree(pointer);
        }
    }

    // Same encoding as WindowsSecretStore: UTF-16 without a terminator.
    public static void Write(string target, string secret)
    {
        var blob = Marshal.StringToCoTaskMemUni(secret);
        try
        {
            WriteBlob(target, blob, (uint)secret.Length * 2);
        }
        finally
        {
            Marshal.ZeroFreeCoTaskMemUnicode(blob);
        }
    }

    public static void Delete(string target)
    {
        if (!CredDelete(target, Generic, 0) && Marshal.GetLastWin32Error() != 1168)
        {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "Could not delete credential: " + target);
        }
    }

    private static void WriteBlob(string target, IntPtr blob, uint size)
    {
        var credential = new Credential
        {
            Type = Generic,
            TargetName = target,
            BlobSize = size,
            Blob = blob,
            Persist = PersistSession,
            UserName = "WindowsAxon",
        };
        if (!CredWrite(ref credential, 0))
        {
            throw new Win32Exception(Marshal.GetLastWin32Error(), "Could not write credential: " + target);
        }
    }
}
'@

function Get-LocalMeshPath
{
    param([ValidateSet('App', 'Hub')][string]$Project, [string]$Configuration = 'Debug')

    $path = if ($Project -eq 'App')
    {
        Join-Path $script:RepoRoot "src\WindowsAxon.App\bin\$Configuration\net10.0-windows10.0.26100.0\win-x64\WindowsAxon.App.exe"
    }
    else
    {
        Join-Path $script:RepoRoot "src\WindowsAxon.Hub\bin\$Configuration\net10.0\WindowsAxon.Hub.exe"
    }

    if (-not (Test-Path $path))
    {
        throw "$path not found. Build the solution first."
    }

    return $path
}

function New-RandomSecret
{
    return [Convert]::ToBase64String([Security.Cryptography.RandomNumberGenerator]::GetBytes(32))
}

function Write-InstanceSettings
{
    param(
        [Parameter(Mandatory)][string]$Instance,
        [Parameter(Mandatory)][ValidateSet('CentralServer', 'PeerToPeer')][string]$Mode,
        [Parameter(Mandatory)][hashtable]$Template,
        [Parameter(Mandatory)][string]$TokenRef,
        [Parameter(Mandatory)][string]$PairKeyRef)

    $settings = $Template | ConvertTo-Json -Depth 32 | ConvertFrom-Json -AsHashtable
    $settings.Models.Chat.Mesh = [ordered]@{
        Mode     = $Mode
        HubUrl   = $script:HubUrl
        NodeName = $Instance
        Token    = $TokenRef
        PairKey  = $PairKeyRef
    }

    $folder = Join-Path $script:InstanceRoot $Instance
    New-Item -ItemType Directory -Force $folder | Out-Null
    $settings | ConvertTo-Json -Depth 32 | Set-Content (Join-Path $folder 'settings.json') -Encoding utf8NoBOM
}

function Start-LocalMeshSession
{
    param(
        [Parameter(Mandatory)][ValidateSet('CentralServer', 'PeerToPeer')][string]$Mode,
        [string[]]$Instances = @('LocalA', 'LocalB'),
        [string]$Configuration = 'Debug')

    if (Test-Path $script:StateFile)
    {
        throw "A local mesh session is already running. Run Stop-LocalMesh.ps1 first."
    }

    $appExe = Get-LocalMeshPath App $Configuration
    $hubExe = Get-LocalMeshPath Hub $Configuration
    $userSettingsPath = Join-Path $env:LOCALAPPDATA 'WindowsAxon\settings.json'

    if (-not (Test-Path $userSettingsPath))
    {
        throw "$userSettingsPath not found. Configure a model in WindowsAxon.App first."
    }

    New-Item -ItemType Directory -Force $script:StateFolder | Out-Null
    $credentials = [Collections.Generic.List[string]]::new()
    $state = [ordered]@{ Mode = $Mode; Instances = $Instances; Processes = @(); Credentials = $credentials }

    try
    {
        # The test instances must never share credential names with the user's settings:
        # the app deletes a replaced WindowsAxon/... credential.
        $template = Get-Content $userSettingsPath -Raw | ConvertFrom-Json -AsHashtable
        foreach ($name in @($template.Models.Endpoints.Keys))
        {
            $endpoint = $template.Models.Endpoints[$name]

            if ($endpoint.ApiKey -is [string] -and $endpoint.ApiKey.StartsWith('credential:'))
            {
                $target = "$($script:CredentialPrefix)endpoint/$name"
                [LocalMeshCredentials]::Copy($endpoint.ApiKey.Substring('credential:'.Length), $target)
                $credentials.Add($target)
                $endpoint.ApiKey = "credential:$target"
            }
        }

        # MCP servers are not part of this test; an empty list also stops the app from adding defaults.
        $template.Models.Chat.McpServers = @()

        $token = New-RandomSecret
        $tokenTarget = "$($script:CredentialPrefix)hub-token"
        $pairKeyTarget = "$($script:CredentialPrefix)pair-key"
        [LocalMeshCredentials]::Write($tokenTarget, $token)
        $credentials.Add($tokenTarget)
        [LocalMeshCredentials]::Write($pairKeyTarget, (New-RandomSecret))
        $credentials.Add($pairKeyTarget)

        foreach ($instance in $Instances)
        {
            Write-InstanceSettings -Instance $instance `
                                   -Mode $Mode `
                                   -Template $template `
                                   -TokenRef "credential:$tokenTarget" `
                                   -PairKeyRef "credential:$pairKeyTarget"
        }

        $processes = @()

        if ($Mode -eq 'CentralServer')
        {
            $hubFolder = Join-Path $script:StateFolder 'hub'
            $hubArgs = @(
                "--urls=http://127.0.0.1:$($script:HubPort);http://127.0.0.1:$($script:HubUiPort)",
                "--Hub:UiPort=$($script:HubUiPort)",
                "--Hub:KnownNodesPath=$(Join-Path $hubFolder 'known-nodes.json')",
                "--Hub:Logs:Path=$(Join-Path $hubFolder 'node-logs')",
                "--Hub:Files:Path=$(Join-Path $hubFolder 'hub-files')")

            # The child process inherits the token; it never appears on a command line.
            $env:WINDOWSAXON_HUB_TOKEN = $token
            try
            {
                $hub = Start-Process $hubExe -ArgumentList $hubArgs -WorkingDirectory (Split-Path $hubExe) -PassThru -WindowStyle Minimized
            }
            finally
            {
                Remove-Item Env:WINDOWSAXON_HUB_TOKEN
            }

            $processes += [ordered]@{ Name = 'Hub'; Id = $hub.Id }
            $state.Processes = $processes
            Wait-HubHealthy
        }

        foreach ($instance in $Instances)
        {
            $app = Start-Process $appExe -ArgumentList @('--instance', $instance) -PassThru
            $processes += [ordered]@{ Name = $instance; Id = $app.Id }
            $state.Processes = $processes
        }
    }
    catch
    {
        # Stop what already started and delete the test credentials.
        $state | ConvertTo-Json -Depth 5 | Set-Content $script:StateFile -Encoding utf8NoBOM
        Stop-LocalMeshSession
        throw
    }

    $state | ConvertTo-Json -Depth 5 | Set-Content $script:StateFile -Encoding utf8NoBOM

    return $state
}

function Wait-HubHealthy
{
    $deadline = (Get-Date).AddSeconds(30)

    while ((Get-Date) -lt $deadline)
    {
        try
        {
            Invoke-RestMethod "http://127.0.0.1:$($script:HubPort)/health" -TimeoutSec 2 | Out-Null

            return
        }
        catch
        {
            Start-Sleep -Milliseconds 500
        }
    }

    throw "The Hub did not answer /health within 30 seconds."
}

function Stop-LocalMeshSession
{
    param([switch]$RemoveInstanceData)

    if (-not (Test-Path $script:StateFile))
    {
        Write-Host 'No local mesh session is running.'

        return
    }

    $state = Get-Content $script:StateFile -Raw | ConvertFrom-Json

    foreach ($process in @($state.Processes))
    {
        Stop-Process -Id $process.Id -Force -ErrorAction SilentlyContinue
        Write-Host "Stopped $($process.Name) (PID $($process.Id))."
    }

    foreach ($credential in @($state.Credentials))
    {
        [LocalMeshCredentials]::Delete($credential)
    }

    Write-Host "Deleted $(@($state.Credentials).Count) test credentials."

    if ($RemoveInstanceData)
    {
        foreach ($instance in @($state.Instances))
        {
            Remove-Item (Join-Path $script:InstanceRoot $instance) -Recurse -Force -ErrorAction SilentlyContinue
        }

        Remove-Item (Join-Path $script:StateFolder 'hub') -Recurse -Force -ErrorAction SilentlyContinue
    }

    Remove-Item $script:StateFile
}

function Get-LocalMeshState
{
    if (-not (Test-Path $script:StateFile))
    {
        throw 'No local mesh session is running. Run Start-LocalMesh.ps1 first.'
    }

    return Get-Content $script:StateFile -Raw | ConvertFrom-Json
}

function Get-InstanceFolder
{
    param([Parameter(Mandatory)][string]$Instance)

    return Join-Path $script:InstanceRoot $Instance
}

function Get-HubUiUrl
{
    return "http://127.0.0.1:$($script:HubUiPort)/"
}

function Get-LocalMeshStateFolder
{
    return $script:StateFolder
}

Export-ModuleMember -Function Start-LocalMeshSession, Stop-LocalMeshSession, Get-LocalMeshState, Get-InstanceFolder, Get-LocalMeshStateFolder, Get-HubUiUrl
