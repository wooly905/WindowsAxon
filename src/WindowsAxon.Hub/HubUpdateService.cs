using System.Diagnostics;
using System.Runtime.InteropServices;
using Microsoft.Extensions.Hosting.WindowsServices;
using WindowsAxon.Updates;

namespace WindowsAxon.Hub;

/// <summary>
/// Installs a new Hub release while no message is relayed, then stops the host.
/// Program.cs calls <see cref="Restart"/> after the host stops so the new version can bind the same ports.
/// </summary>
public sealed class HubUpdateService(MeshHubRouter router,
                                     IHostApplicationLifetime lifetime,
                                     IConfiguration configuration,
                                     ILogger<HubUpdateService> logger,
                                     HubFileStore? files = null) : BackgroundService
{
    private static readonly TimeSpan StartDelay = TimeSpan.FromSeconds(30);
    private static readonly TimeSpan CheckInterval = TimeSpan.FromHours(1);
    private static readonly TimeSpan IdlePoll = TimeSpan.FromSeconds(2);
    private static readonly HttpClient Http = new() { Timeout = TimeSpan.FromMinutes(10) };

    public const string StatusOn = "on";
    public const string StatusOff = "off";
    public const string StatusDisabledByWrapper = "disabledByWrapper";

    /// <summary>True after a new version replaced the executable and the host must start it.</summary>
    public static bool RestartRequested { get; private set; }

    private readonly (string Status, string Reason) _state = Decide(configuration.GetValue("Hub:AutoUpdate", true),
                                                                    Environment.ProcessPath is { } executable
                                                                        && UpdateInstaller.IsSingleFile(executable)
                                                                        && UpdateInstaller.IsAppHostFor(executable, "WindowsAxon.Hub"),
                                                                    WindowsServiceHelpers.IsWindowsService(),
                                                                    FindServiceWrapper);

    /// <summary><see cref="StatusOn"/>, <see cref="StatusOff"/>, or <see cref="StatusDisabledByWrapper"/>.</summary>
    public string Status => _state.Status;

    /// <summary>Why automatic updates are in <see cref="Status"/>, for the dashboard and logs.</summary>
    public string Reason => _state.Reason;

    internal static (string Status, string Reason) Decide(bool enabled,
                                                          bool isPublishedExecutable,
                                                          bool isWindowsService,
                                                          Func<(string Process, string Service)?> findWrapper)
    {
        if (!enabled)
        {
            return (StatusOff, "Hub:AutoUpdate is false.");
        }

        if (!isPublishedExecutable)
        {
            return (StatusOff, "This Hub is not the published single-file executable.");
        }

        // A wrapper restarts the Hub when it exits, and the console restart starts one more Hub on the same ports.
        if (!isWindowsService && findWrapper() is var (process, service))
        {
            return (StatusDisabledByWrapper,
                    $"The Hub runs under the service wrapper {process} (service '{service}'). "
                    + "An automatic update would start a second Hub on the same ports. "
                    + "Install the Hub as a Windows service with sc.exe create to turn automatic updates on.");
        }

        return (StatusOn, "The Hub checks for a new release every hour.");
    }

    protected override async Task ExecuteAsync(CancellationToken stoppingToken)
    {
        if (Status != StatusOn)
        {
            if (Status == StatusDisabledByWrapper)
            {
                logger.LogWarning("Automatic updates are off. {Reason}", Reason);
            }
            else
            {
                logger.LogInformation("Automatic updates are off. {Reason}", Reason);
            }

            return;
        }

        var executable = Environment.ProcessPath!;

        try
        {
            await Task.Delay(StartDelay, stoppingToken);
            while (!await TryUpdateAsync(executable, stoppingToken))
            {
                await Task.Delay(CheckInterval, stoppingToken);
            }
        }
        catch (OperationCanceledException) when (stoppingToken.IsCancellationRequested)
        {
        }
    }

    private async Task<bool> TryUpdateAsync(string executable, CancellationToken cancellationToken)
    {
        // The previous executable stays locked until the old process exits, so retry the cleanup on every check.
        UpdateInstaller.CleanupOld(executable);
        try
        {
            var current = typeof(HubUpdateService).Assembly.GetName().Version ?? new Version(0, 0, 0);
            var latest = await new UpdateChecker(Http, UpdateChecker.HubExeName).GetLatestAsync(cancellationToken);
            if (latest is null || !UpdateChecker.ShouldPrompt(current, latest, null))
            {
                return false;
            }

            logger.LogInformation("Downloading WindowsAxon.Hub {Version}.", latest.Version);
            var downloaded = await new UpdateInstaller(Http).DownloadAsync(latest,
                                                                           Path.Combine(Path.GetTempPath(),
                                                                                        "WindowsAxon.Hub-update"),
                                                                           cancellationToken);
            while (!router.IsIdle || files is { IsIdle: false })
            {
                await Task.Delay(IdlePoll, cancellationToken);
            }

            UpdateInstaller.Replace(executable, downloaded);
            logger.LogWarning("Installed WindowsAxon.Hub {Version}. The Hub restarts now.", latest.Version);
            RestartRequested = true;
            lifetime.StopApplication();

            return true;
        }
        catch (Exception ex) when (!cancellationToken.IsCancellationRequested)
        {
            logger.LogError(ex, "Automatic update failed. The Hub tries again in {Interval}.", CheckInterval);

            return false;
        }
    }

    /// <summary>Starts the new version: the same service when the Hub runs as a Windows service, else a new process.</summary>
    public static void Restart(string[] args)
    {
        if (!WindowsServiceHelpers.IsWindowsService())
        {
            UpdateInstaller.Launch(Environment.ProcessPath!, args)?.Dispose();

            return;
        }

        // The service control manager cannot start a service that is still running,
        // so a helper process waits until this process exits and then starts the service.
        var name = (GetServiceName(Environment.ProcessId)
                    ?? throw new InvalidOperationException($"No Windows service runs in process {Environment.ProcessId}."))
            .Replace("'", "''");
        var script = $"Wait-Process -Id {Environment.ProcessId} -ErrorAction SilentlyContinue; Start-Service -Name '{name}'";
        UpdateInstaller.Launch("powershell.exe", ["-NoProfile", "-NonInteractive", "-Command", script])?.Dispose();
    }

    /// <summary>Returns the parent process and its service name when a Windows service started this process.</summary>
    private static (string Process, string Service)? FindServiceWrapper()
    {
        try
        {
            using var current = Process.GetCurrentProcess();
            var info = new ProcessBasicInformation();
            if (NtQueryInformationProcess(current.Handle, 0, ref info, Marshal.SizeOf(info), out _) != 0)
            {
                return null;
            }

            using var parent = Process.GetProcessById((int)info.InheritedFromUniqueProcessId);

            // A parent that started later reuses the ID of the real parent, which has exited.
            if (parent.StartTime > current.StartTime || GetServiceName(parent.Id) is not { } service)
            {
                return null;
            }

            return ($"{parent.ProcessName}.exe", service);
        }
        catch (Exception ex) when (ex is ArgumentException or InvalidOperationException
                                       or System.ComponentModel.Win32Exception)
        {
            return null;
        }
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct ProcessBasicInformation
    {
        public nint ExitStatus;
        public nint PebBaseAddress;
        public nint AffinityMask;
        public nint BasePriority;
        public nint UniqueProcessId;
        public nint InheritedFromUniqueProcessId;
    }

    [DllImport("ntdll.dll")]
    private static extern int NtQueryInformationProcess(nint processHandle,
                                                        int processInformationClass,
                                                        ref ProcessBasicInformation processInformation,
                                                        int processInformationLength,
                                                        out int returnLength);

    /// <summary>Reads the service name of a process from "tasklist /svc" CSV output, or null when none runs in it.</summary>
    private static string? GetServiceName(int processId)
    {
        var start = new ProcessStartInfo("tasklist.exe")
        {
            UseShellExecute = false,
            RedirectStandardOutput = true,
            CreateNoWindow = true,
        };
        foreach (var argument in new[] { "/svc", "/fo", "csv", "/nh", "/fi", $"PID eq {processId}" })
        {
            start.ArgumentList.Add(argument);
        }

        using var process = Process.Start(start)!;
        var output = process.StandardOutput.ReadToEnd();
        process.WaitForExit();

        return ParseServiceName(output);
    }

    internal static string? ParseServiceName(string tasklistCsv)
    {
        var fields = tasklistCsv.Trim().Split("\",\"");

        if (fields.Length != 3)
        {
            return null;
        }

        var name = fields[2].TrimEnd('"');

        return name is "" or "N/A" || name.Contains(',') ? null : name;
    }
}
