using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;

namespace WindowsAxon.WindowsTools;

public sealed record CommandOutput(int ExitCode,
                                   string StandardOutput,
                                   string StandardError,
                                   bool OutputTruncated,
                                   bool ErrorTruncated);

internal static class WindowsCommand
{
    private const int DefaultMaxCaptureCharacters = 1024 * 1024;
    private static readonly TimeSpan DefaultPostExitCaptureGrace = TimeSpan.FromMilliseconds(250);
    private static readonly Lazy<Encoding> ConsoleOemEncoding = new(ResolveConsoleOemEncoding);

    public static Encoding GetConsoleOemEncoding() => ConsoleOemEncoding.Value;

    public static async Task<string> RunAsync(string executable,
                                              IEnumerable<string> arguments,
                                              CancellationToken cancellationToken,
                                              string? input = null,
                                              string? workingDirectory = null,
                                              bool isolate = false)
    {
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);

        if (!cancellationToken.CanBeCanceled)
        {
            timeout.CancelAfter(TimeSpan.FromSeconds(30));
        }

        cancellationToken = timeout.Token;
        var start = new ProcessStartInfo(executable)
        {
            UseShellExecute = false,
            CreateNoWindow = true,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            RedirectStandardInput = input is not null,
            StandardOutputEncoding = Encoding.UTF8,
            StandardErrorEncoding = Encoding.UTF8,
            WorkingDirectory = workingDirectory ?? Environment.CurrentDirectory,
        };

        foreach (var argument in arguments)
        {
            start.ArgumentList.Add(argument);
        }

        using var process = Process.Start(start) ?? throw new InvalidOperationException($"Could not start {executable}.");
        using var job = isolate ? ProcessJob.Attach(process) : null;
        using var registration = cancellationToken.Register(() => TerminateProcess(job, process));
        var output = CaptureAsync(process.StandardOutput, DefaultMaxCaptureCharacters, cancellationToken);
        var error = CaptureAsync(process.StandardError, DefaultMaxCaptureCharacters, cancellationToken);

        if (input is not null)
        {
            await process.StandardInput.WriteAsync(input.AsMemory(), cancellationToken);
            process.StandardInput.Close();
        }

        await process.WaitForExitAsync(cancellationToken);
        var (text, textCut) = await output;
        var (errors, errorsCut) = await error;

        if (textCut)
        {
            text += "\n(output truncated at 1 MB)";
        }

        if (errorsCut)
        {
            errors += "\n(output truncated at 1 MB)";
        }

        if (process.ExitCode != 0)
        {
            throw new InvalidOperationException($"{executable} exited with {process.ExitCode}: {errors} {text}");
        }

        cancellationToken.ThrowIfCancellationRequested();
        // A successful script may have launched an application that should outlive the script.
        job?.AllowChildProcessesToContinue();
        cancellationToken.ThrowIfCancellationRequested();

        return (text + (errors.Length > 0 ? "\n" + errors : "")).Trim();
    }

    public static async Task<CommandOutput> RunCommandAsync(string executable,
                                                            string arguments,
                                                            CancellationToken cancellationToken,
                                                            string? workingDirectory = null,
                                                            bool isolate = false,
                                                            Encoding? encoding = null,
                                                            int maxOutputCharacters = DefaultMaxCaptureCharacters,
                                                            TimeSpan? postExitCaptureGrace = null)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(executable);
        ArgumentNullException.ThrowIfNull(arguments);

        if (maxOutputCharacters <= 0)
        {
            throw new ArgumentOutOfRangeException(nameof(maxOutputCharacters), "Must be greater than zero.");
        }

        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);

        if (!cancellationToken.CanBeCanceled)
        {
            timeout.CancelAfter(TimeSpan.FromSeconds(120));
        }

        cancellationToken = timeout.Token;
        var effectiveEncoding = encoding ?? GetConsoleOemEncoding();
        var start = new ProcessStartInfo(executable)
        {
            UseShellExecute = false,
            CreateNoWindow = true,
            RedirectStandardOutput = true,
            RedirectStandardError = true,
            StandardOutputEncoding = effectiveEncoding,
            StandardErrorEncoding = effectiveEncoding,
            WorkingDirectory = workingDirectory ?? Environment.CurrentDirectory,
            Arguments = arguments,
        };

        using var process = Process.Start(start) ?? throw new InvalidOperationException($"Could not start {executable}.");
        using var job = isolate ? ProcessJob.Attach(process) : null;
        using var registration = cancellationToken.Register(() => TerminateProcess(job, process));
        var outputCapture = new StreamCapture(maxOutputCharacters);
        var errorCapture = new StreamCapture(maxOutputCharacters);
        var outputTask = outputCapture.ReadToEndAsync(process.StandardOutput, cancellationToken);
        var errorTask = errorCapture.ReadToEndAsync(process.StandardError, cancellationToken);

        try
        {
            await process.WaitForExitAsync(cancellationToken);
        }
        catch (OperationCanceledException)
        {
            TerminateProcess(job, process);

            try
            {
                process.WaitForExit(1000);
            }
            catch (Exception exception) when (exception is InvalidOperationException or Win32Exception)
            {
                // Keep the original cancellation outcome if the process handle is already closed.
            }

            throw;
        }

        var drainTask = Task.WhenAll(outputTask, errorTask);
        var grace = postExitCaptureGrace ?? DefaultPostExitCaptureGrace;
        var completed = await Task.WhenAny(drainTask, Task.Delay(grace, cancellationToken));

        if (completed == drainTask)
        {
            await drainTask;
        }
        else
        {
            // A detached child (for example from `start`) inherited the pipe handles; stop waiting so it can outlive cmd.exe.
            TryDisposeReader(process.StandardOutput);
            TryDisposeReader(process.StandardError);
        }

        cancellationToken.ThrowIfCancellationRequested();

        if (process.ExitCode == 0)
        {
            job?.AllowChildProcessesToContinue();
        }

        cancellationToken.ThrowIfCancellationRequested();

        var (stdout, stdoutTruncated) = outputCapture.Snapshot();
        var (stderr, stderrTruncated) = errorCapture.Snapshot();

        return new CommandOutput(process.ExitCode,
                                 stdout,
                                 stderr,
                                 stdoutTruncated,
                                 stderrTruncated);
    }

    private static void TryDisposeReader(StreamReader reader)
    {
        try
        {
            reader.Dispose();
        }
        catch (ObjectDisposedException)
        {
            // Already disposed.
        }
    }

    private sealed class StreamCapture(int maxCharacters)
    {
        private readonly object _gate = new();
        private readonly StringBuilder _buffer = new();
        private bool _truncated;

        public async Task ReadToEndAsync(StreamReader reader, CancellationToken token)
        {
            var chars = new char[4096];

            try
            {
                int count;

                while ((count = await reader.ReadAsync(chars.AsMemory(), token)) > 0)
                {
                    lock (_gate)
                    {
                        var remaining = maxCharacters - _buffer.Length;

                        if (remaining > 0)
                        {
                            _buffer.Append(chars, 0, Math.Min(count, remaining));
                        }

                        if (count > remaining)
                        {
                            _truncated = true;
                        }
                    }
                }
            }
            catch (Exception exception) when (exception is OperationCanceledException or ObjectDisposedException or IOException)
            {
                // The pipe was closed after exit grace expired or the command was canceled.
            }
        }

        public (string Text, bool Truncated) Snapshot()
        {
            lock (_gate)
            {
                return (_buffer.ToString(), _truncated);
            }
        }
    }

    private static void TerminateProcess(ProcessJob? job, Process process)
    {
        try
        {
            job?.Terminate();

            if (!process.HasExited)
            {
                process.Kill(entireProcessTree: true);
            }
        }
        catch (Exception exception) when (exception is InvalidOperationException or Win32Exception)
        {
            // The process may exit before cancellation reaches it; keep the original cancellation outcome.
        }
    }

    private static async Task<(string Text, bool Truncated)> CaptureAsync(StreamReader reader,
                                                                          int maxCharacters,
                                                                          CancellationToken token)
    {
        var result = new StringBuilder();
        var buffer = new char[4096];
        int count;
        var cut = false;

        while ((count = await reader.ReadAsync(buffer.AsMemory(), token)) > 0)
        {
            var remaining = maxCharacters - result.Length;

            if (remaining > 0)
            {
                result.Append(buffer, 0, Math.Min(count, remaining));
            }

            if (count > remaining)
            {
                cut = true;
            }
        }

        return (result.ToString(), cut);
    }

    private static Encoding ResolveConsoleOemEncoding()
    {
        Encoding.RegisterProvider(CodePagesEncodingProvider.Instance);
        var codePage = (int)GetOEMCP();

        if (codePage <= 0)
        {
            return Encoding.UTF8;
        }

        try
        {
            return Encoding.GetEncoding(codePage);
        }
        catch (Exception exception) when (exception is ArgumentException or NotSupportedException)
        {
            return Encoding.UTF8;
        }
    }

    [DllImport("kernel32.dll")]
    private static extern uint GetOEMCP();
}

internal sealed class ProcessJob : SafeHandleZeroOrMinusOneIsInvalid
{
    private const uint KillOnJobClose = 0x2000;
    private const uint JobMemoryLimit = 0x200;
    private const uint MaxJobMemory = 1024u * 1024u * 1024u;

    private ProcessJob() : base(true)
    {
    }

    public static ProcessJob Attach(Process process)
    {
        var job = CreateJobObject(nint.Zero, null);
        if (job.IsInvalid)
        {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }

        var limits = new Limits
        {
            Basic = new BasicLimits { Flags = KillOnJobClose | JobMemoryLimit },
            JobMemory = MaxJobMemory
        };
        if (!SetInformationJobObject(job, 9, ref limits, (uint)Marshal.SizeOf<Limits>())
            || !AssignProcessToJobObject(job,
                                         process.Handle))
        {
            var error = new Win32Exception(Marshal.GetLastWin32Error());
            job.Dispose();
            if (!process.HasExited)
            {
                process.Kill(true);
            }

            throw error;
        }
        return job;
    }

    protected override bool ReleaseHandle() => CloseHandle(handle);

    public void AllowChildProcessesToContinue()
    {
        var limits = new Limits
        {
            Basic = new BasicLimits { Flags = JobMemoryLimit },
            JobMemory = MaxJobMemory
        };
        if (!SetInformationJobObject(this, 9, ref limits, (uint)Marshal.SizeOf<Limits>()))
        {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
    }

    public void Terminate()
    {
        if (!TerminateJobObject(this, 1))
        {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct BasicLimits
    {
        public long ProcessTime;
        public long JobTime;
        public uint Flags;
        public nuint MinWorkingSet;
        public nuint MaxWorkingSet;
        public uint ActiveProcesses;
        public nuint Affinity;
        public uint Priority;
        public uint Scheduling;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct IoCounters
    {
        public ulong ReadOperations;
        public ulong WriteOperations;
        public ulong OtherOperations;
        public ulong ReadBytes;
        public ulong WriteBytes;
        public ulong OtherBytes;
    }

    [StructLayout(LayoutKind.Sequential)]
    private struct Limits
    {
        public BasicLimits Basic;
        public IoCounters Io;
        public nuint ProcessMemory;
        public nuint JobMemory;
        public nuint PeakProcessMemory;
        public nuint PeakJobMemory;
    }

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    private static extern ProcessJob CreateJobObject(nint attributes, string? name);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool SetInformationJobObject(ProcessJob job, int infoClass, ref Limits limits, uint size);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern bool AssignProcessToJobObject(ProcessJob job, nint process);

    [DllImport("kernel32.dll")]
    private static extern bool CloseHandle(nint handle);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool TerminateJobObject(ProcessJob job, uint exitCode);
}
