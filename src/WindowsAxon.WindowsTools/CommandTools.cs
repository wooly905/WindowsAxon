using System.Text;
using System.Text.RegularExpressions;
using Microsoft.Extensions.AI;
using WindowsAxon.Agent.Approval;
using WindowsAxon.Agent.Tools;

namespace WindowsAxon.WindowsTools;

public sealed record InteractiveCommandResult(CommandOutput Output, string WorkingDirectory);

public sealed partial class CommandTools(TerminalBuffer? terminalBuffer = null) : IApprovalRule
{
    public const int DefaultTimeoutSeconds = 120;
    public const int DefaultMaxStreamCharacters = 8_000;

    public static string DefaultTerminalDirectory
    {
        get
        {
            var profile = Environment.GetFolderPath(Environment.SpecialFolder.UserProfile);

            return !string.IsNullOrWhiteSpace(profile) && Directory.Exists(profile)
                ? profile
                : Environment.CurrentDirectory;
        }
    }

    private readonly TerminalBuffer _terminalBuffer = terminalBuffer ?? new TerminalBuffer();

    internal int MaxStreamCharacters { get; init; } = DefaultMaxStreamCharacters;

    internal Encoding? OutputEncoding { get; init; }

    internal Action CheckPowerShellPolicy { get; init; } = ScriptTools.CheckPowerShellPolicy;

    internal static bool InvokesPowerShell(string command) =>
        !string.IsNullOrWhiteSpace(command) && PowerShellInvocationRegex().IsMatch(command);

    [Tool("command_run",
          "scripts",
          "Run a single Windows command or command-line utility through cmd.exe without opening a terminal window. Returns exit code, stdout, and stderr. Timeout is 120 seconds. Use this for a single command or utility; use script_create and script_run for multi-step logic. Does not run elevated and has no automatic undo.",
          RiskLevel.Danger,
          policyDriven: true,
          timeoutSeconds: DefaultTimeoutSeconds)]
    public async Task<string> RunAsync(string command,
                                       CancellationToken cancellationToken,
                                       string? workingDirectory = null)
    {
        var (normalizedCommand, resolvedDirectory) = NormalizeInputs(command, workingDirectory);

        if (InvokesPowerShell(normalizedCommand))
        {
            CheckPowerShellPolicy();
        }

        try
        {
            var result = await ExecuteCoreAsync(_terminalBuffer,
                                                normalizedCommand,
                                                resolvedDirectory,
                                                "Axon",
                                                cancellationToken,
                                                OutputEncoding,
                                                MaxStreamCharacters);

            return FormatToolOutput(result, MaxStreamCharacters);
        }
        catch (OperationCanceledException)
        {
            _terminalBuffer.AppendStatus($"[Axon] {resolvedDirectory}> {normalizedCommand}\n[stopped or timed out]");
            throw;
        }
    }

    [Tool("terminal_read",
          "utilities",
          "Read recent commands and output from the built-in WindowsAxon terminal panel. Use this to inspect commands that the user or WindowsAxon ran in the terminal.",
          RiskLevel.Read,
          policyDriven: true,
          alwaysInclude: true)]
    public string ReadTerminal(int? lines = null)
    {
        var text = _terminalBuffer.Read(lines);

        return string.IsNullOrEmpty(text) ? "The terminal buffer is empty." : text;
    }

    /// <summary>Runs a command entered directly by the user in the built-in terminal UI without an approval card.</summary>
    public static async Task<InteractiveCommandResult> ExecuteInteractiveAsync(TerminalBuffer buffer,
                                                                               string command,
                                                                               CancellationToken cancellationToken,
                                                                               string? workingDirectory = null,
                                                                               int timeoutSeconds = DefaultTimeoutSeconds)
    {
        ArgumentNullException.ThrowIfNull(buffer);

        var effectiveDirectory = string.IsNullOrWhiteSpace(workingDirectory)
            ? DefaultTerminalDirectory
            : workingDirectory;
        var (normalizedCommand, resolvedDirectory) = NormalizeInputs(command, effectiveDirectory);

        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        timeout.CancelAfter(TimeSpan.FromSeconds(timeoutSeconds));
        var cwdFile = Path.Combine(Path.GetTempPath(), $"windowsaxon-cwd-{Guid.NewGuid():N}.tmp");

        try
        {
            var wrappedArguments =
                $"/d /s /c \"{normalizedCommand}& call set __WA_EC__=^%ERRORLEVEL^%& cd>\"{cwdFile}\"& call cmd /d /c exit ^%__WA_EC__^%\"";
            var result = await WindowsCommand.RunCommandAsync("cmd.exe",
                                                              wrappedArguments,
                                                              timeout.Token,
                                                              resolvedDirectory,
                                                              isolate: true,
                                                              encoding: null,
                                                              maxOutputCharacters: DefaultMaxStreamCharacters);
            buffer.AppendCommand("User", normalizedCommand, resolvedDirectory, result);

            var updatedDirectory = ReadUpdatedWorkingDirectory(cwdFile, resolvedDirectory);

            return new InteractiveCommandResult(result, updatedDirectory);
        }
        catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
        {
            buffer.AppendStatus($"[User] {resolvedDirectory}> {normalizedCommand}\n[timed out after {timeoutSeconds}s]");
            throw new TimeoutException($"Command timed out after {timeoutSeconds} seconds.");
        }
        catch (OperationCanceledException)
        {
            buffer.AppendStatus($"[User] {resolvedDirectory}> {normalizedCommand}\n[stopped]");
            throw;
        }
        finally
        {
            TryDeleteFile(cwdFile);
        }
    }

    private static string ReadUpdatedWorkingDirectory(string cwdFile, string fallbackDirectory)
    {
        if (!File.Exists(cwdFile))
        {
            return fallbackDirectory;
        }

        try
        {
            var candidate = File.ReadAllText(cwdFile, WindowsCommand.GetConsoleOemEncoding()).Trim();

            return !string.IsNullOrWhiteSpace(candidate) && Directory.Exists(candidate)
                ? Path.GetFullPath(candidate)
                : fallbackDirectory;
        }
        catch (IOException)
        {
            return fallbackDirectory;
        }
    }

    private static void TryDeleteFile(string path)
    {
        try
        {
            if (File.Exists(path))
            {
                File.Delete(path);
            }
        }
        catch (IOException)
        {
            // Temp file cleanup is best-effort.
        }
    }

    public bool AppliesTo(string toolName) => toolName == "command_run";

    public ApprovalDecision Decide(FunctionCallContent call)
    {
        var command = GetStringArgument(call, "command") ?? "(missing command)";
        var workingDirectory = GetStringArgument(call, "workingDirectory") ?? Environment.CurrentDirectory;

        return new ApprovalDecision(ApprovalOutcome.Ask,
                                    false,
                                    $"Run Windows command via cmd.exe. No undo.\nCommand: {command}\nWorking directory: {workingDirectory}");
    }

    private static async Task<CommandOutput> ExecuteCoreAsync(TerminalBuffer buffer,
                                                              string command,
                                                              string workingDirectory,
                                                              string source,
                                                              CancellationToken cancellationToken,
                                                              Encoding? encoding,
                                                              int maxStreamCharacters)
    {
        var result = await WindowsCommand.RunCommandAsync("cmd.exe",
                                                          $"/d /s /c \"{command}\"",
                                                          cancellationToken,
                                                          workingDirectory,
                                                          isolate: true,
                                                          encoding: encoding,
                                                          maxOutputCharacters: maxStreamCharacters);
        buffer.AppendCommand(source, command, workingDirectory, result);

        return result;
    }

    private static (string Command, string WorkingDirectory) NormalizeInputs(string command, string? workingDirectory)
    {
        if (string.IsNullOrWhiteSpace(command))
        {
            throw new ArgumentException("Command must not be empty.", nameof(command));
        }

        var normalized = command.Trim();

        if (normalized.IndexOfAny(['\0', '\r', '\n']) >= 0)
        {
            throw new ArgumentException("Command must be a single line. Use script_create for multi-line scripts.",
                                        nameof(command));
        }

        var resolvedDirectory = string.IsNullOrWhiteSpace(workingDirectory)
            ? Environment.CurrentDirectory
            : Path.GetFullPath(workingDirectory.Trim());

        if (!Directory.Exists(resolvedDirectory))
        {
            throw new DirectoryNotFoundException($"Working directory does not exist: {resolvedDirectory}");
        }

        return (normalized, resolvedDirectory);
    }

    private static string FormatToolOutput(CommandOutput result, int maxStreamCharacters)
    {
        var builder = new StringBuilder();
        builder.Append("Exit code: ").Append(result.ExitCode);

        var stdout = result.StandardOutput.TrimEnd('\r', '\n');
        var stderr = result.StandardError.TrimEnd('\r', '\n');

        if (stdout.Length > 0 || result.OutputTruncated)
        {
            builder.Append("\nstdout:\n").Append(stdout);

            if (result.OutputTruncated)
            {
                builder.Append($"\n... (stdout truncated at {maxStreamCharacters} characters)");
            }
        }

        if (stderr.Length > 0 || result.ErrorTruncated)
        {
            builder.Append("\nstderr:\n").Append(stderr);

            if (result.ErrorTruncated)
            {
                builder.Append($"\n... (stderr truncated at {maxStreamCharacters} characters)");
            }
        }

        if (stdout.Length == 0 && stderr.Length == 0 && !result.OutputTruncated && !result.ErrorTruncated)
        {
            builder.Append("\n(no output)");
        }

        return builder.ToString();
    }

    private static string? GetStringArgument(FunctionCallContent call, string name)
    {
        if (call.Arguments is not { } args || !args.TryGetValue(name, out var value) || value is null)
        {
            return null;
        }

        var text = value.ToString();

        return string.IsNullOrWhiteSpace(text) ? null : text.Trim();
    }

    [GeneratedRegex(@"(?:^|[\s""'\\/&|;(])(?:powershell(?:_ise)?|pwsh)(?:\.exe)?(?=$|[\s""'&|><;)])",
                    RegexOptions.IgnoreCase | RegexOptions.CultureInvariant)]
    private static partial Regex PowerShellInvocationRegex();
}
