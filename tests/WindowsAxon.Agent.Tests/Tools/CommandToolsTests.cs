using System.Diagnostics;
using System.Text;
using NSubstitute;
using WindowsAxon.Agent.Approval;
using WindowsAxon.Agent.Settings;
using WindowsAxon.Agent.Tools;
using WindowsAxon.WindowsTools;

namespace WindowsAxon.Agent.Tests.Tools;

public sealed class CommandToolsTests : IDisposable
{
    private static CancellationToken Ct => TestContext.Current.CancellationToken;

    private readonly string _folder = Path.Combine(Path.GetTempPath(),
                                                   "windowsaxon-command-test-" + Guid.NewGuid().ToString("N"));

    public CommandToolsTests() => Directory.CreateDirectory(_folder);

    public void Dispose()
    {
        if (!Directory.Exists(_folder))
        {
            return;
        }

        try
        {
            Directory.Delete(_folder, recursive: true);
        }
        catch (IOException)
        {
            // A terminated command may hold the workspace handle briefly; the temp folder is disposable.
        }
    }

    [Fact]
    public async Task Echo_returns_exit_code_zero_and_stdout()
    {
        var tools = new CommandTools();

        var result = await tools.RunAsync("echo hello world", Ct, _folder);

        Assert.Contains("Exit code: 0", result);
        Assert.Contains("hello world", result);
    }

    [Fact]
    public async Task Working_directory_is_applied_to_command_execution()
    {
        var tools = new CommandTools();

        var result = await tools.RunAsync("cd", Ct, _folder);

        Assert.Contains("Exit code: 0", result);
        Assert.Contains(_folder, result, StringComparison.OrdinalIgnoreCase);
    }

    [Fact]
    public async Task Non_zero_exit_code_and_stderr_are_returned_without_throwing()
    {
        var tools = new CommandTools();

        var result = await tools.RunAsync("echo something went wrong 1>&2 & exit /b 42", Ct, _folder);

        Assert.Contains("Exit code: 42", result);
        Assert.Contains("stderr:", result);
        Assert.Contains("something went wrong", result);
    }

    [Fact]
    public async Task Long_output_is_truncated_with_notice()
    {
        var file = Path.Combine(_folder, "long.txt");
        await File.WriteAllTextAsync(file, new string('A', 600), Encoding.ASCII, Ct);
        var tools = new CommandTools { MaxStreamCharacters = 100 };

        var result = await tools.RunAsync($"type \"{file}\"", Ct, _folder);

        Assert.Contains("Exit code: 0", result);
        Assert.Contains("stdout truncated at 100 characters", result);
    }

    [Fact]
    public async Task Timeout_terminates_entire_process_tree()
    {
        var pidFile = Path.Combine(_folder, "child.pid");
        var tools = new CommandTools();
        using var timeout = CancellationTokenSource.CreateLinkedTokenSource(Ct);
        var command = $"powershell.exe -NoProfile -NonInteractive -Command \"$PID | Set-Content -Path '{pidFile}'; Start-Sleep -Seconds 30\"";

        var runTask = tools.RunAsync(command, timeout.Token, _folder);
        var deadline = DateTimeOffset.UtcNow + TimeSpan.FromSeconds(15);

        while (!File.Exists(pidFile) && DateTimeOffset.UtcNow < deadline)
        {
            await Task.Delay(50, Ct);
        }

        Assert.True(File.Exists(pidFile), "Child PowerShell process did not write its PID file in time.");
        var childPid = int.Parse((await File.ReadAllTextAsync(pidFile, Ct)).Trim());

        await timeout.CancelAsync();
        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => runTask);

        var exitDeadline = DateTimeOffset.UtcNow + TimeSpan.FromSeconds(5);

        while (IsProcessAlive(childPid) && DateTimeOffset.UtcNow < exitDeadline)
        {
            await Task.Delay(50, Ct);
        }

        Assert.False(IsProcessAlive(childPid), $"Child process {childPid} was not terminated on timeout.");
    }

    [Fact]
    public void Approval_card_shows_command_and_working_directory_and_follows_approval_level()
    {
        var tools = new CommandTools();
        var catalog = new ToolCatalog();
        ToolRegistration.Add(catalog, tools);

        var call = new FunctionCallContent("c1",
                                           "command_run",
                                           new Dictionary<string, object?>
                                           {
                                               ["command"] = "ipconfig /all",
                                               ["workingDirectory"] = _folder,
                                           });

        foreach (var level in new[] { ApprovalLevel.Ask, ApprovalLevel.Read, ApprovalLevel.Local })
        {
            var policy = new ApprovalPolicy(catalog, [tools], level);
            var decision = policy.Decide(call);

            Assert.Equal(ApprovalOutcome.Ask, decision.Outcome);
            Assert.False(decision.AllowForConversation);
            Assert.NotNull(decision.Note);
            Assert.Contains("ipconfig /all", decision.Note);
            Assert.Contains(_folder, decision.Note);
        }

        var approveAllPolicy = new ApprovalPolicy(catalog, [tools], ApprovalLevel.All);

        Assert.Equal(ApprovalOutcome.AutoApprove, approveAllPolicy.Decide(call).Outcome);
    }

    [Fact]
    public async Task Non_ascii_oem_output_is_decoded_without_replacement_characters()
    {
        var oem = WindowsCommand.GetConsoleOemEncoding();
        var sample = PickNonAsciiTextForEncoding(oem);
        var file = Path.Combine(_folder, "oem.txt");
        await File.WriteAllBytesAsync(file, oem.GetBytes(sample), Ct);
        var tools = new CommandTools();

        var result = await tools.RunAsync($"type \"{file}\"", Ct, _folder);

        Assert.Contains("Exit code: 0", result);
        Assert.Contains(sample, result);
        Assert.DoesNotContain('\uFFFD', result);
    }

    [Fact]
    public async Task Code_page_950_traditional_chinese_output_is_decoded_correctly()
    {
        Encoding.RegisterProvider(CodePagesEncodingProvider.Instance);
        var cp950 = Encoding.GetEncoding(950);
        const string sample = "繁體中文測試輸出";
        var file = Path.Combine(_folder, "cp950.txt");
        await File.WriteAllBytesAsync(file, cp950.GetBytes(sample), Ct);
        var tools = new CommandTools { OutputEncoding = cp950 };

        var result = await tools.RunAsync($"type \"{file}\"", Ct, _folder);

        Assert.Contains("Exit code: 0", result);
        Assert.Contains(sample, result);
        Assert.DoesNotContain('\uFFFD', result);
    }

    [Fact]
    public async Task Shared_terminal_buffer_records_user_and_axon_commands_and_caps_line_count()
    {
        var buffer = new TerminalBuffer(maxLines: 6);
        var tools = new CommandTools(buffer);

        Assert.Equal("The terminal buffer is empty.", tools.ReadTerminal());

        await CommandTools.ExecuteInteractiveAsync(buffer, "echo user-line-1", Ct, _folder);
        await tools.RunAsync("echo axon-line-2", Ct, _folder);

        var full = tools.ReadTerminal();
        Assert.Contains("[User]", full);
        Assert.Contains("user-line-1", full);
        Assert.Contains("[Axon]", full);
        Assert.Contains("axon-line-2", full);

        var lastTwo = tools.ReadTerminal(lines: 2);
        var lastTwoLines = lastTwo.Split(Environment.NewLine);
        Assert.Equal(2, lastTwoLines.Length);
        Assert.Contains("axon-line-2", lastTwo);

        for (var i = 0; i < 10; i++)
        {
            buffer.AppendStatus($"line-{i}");
        }

        var capped = buffer.Read().Split(Environment.NewLine);
        Assert.Equal(6, capped.Length);
        Assert.Equal("line-4", capped[0]);
        Assert.Equal("line-9", capped[^1]);
    }

    [Fact]
    public async Task Interactive_commands_track_cd_directory_changes_and_preserve_error_exit_codes()
    {
        var nested = Path.Combine(_folder, "child");
        Directory.CreateDirectory(nested);
        var buffer = new TerminalBuffer();

        var toNested = await CommandTools.ExecuteInteractiveAsync(buffer, "cd child", Ct, _folder);
        Assert.Equal(0, toNested.Output.ExitCode);
        Assert.Equal(nested, toNested.WorkingDirectory, ignoreCase: true);

        var toParent = await CommandTools.ExecuteInteractiveAsync(buffer, "cd ..", Ct, toNested.WorkingDirectory);
        Assert.Equal(0, toParent.Output.ExitCode);
        Assert.Equal(_folder, toParent.WorkingDirectory, ignoreCase: true);

        var toRoot = await CommandTools.ExecuteInteractiveAsync(buffer, "cd \\", Ct, toParent.WorkingDirectory);
        Assert.Equal(0, toRoot.Output.ExitCode);
        Assert.Equal(Path.GetPathRoot(_folder)!, toRoot.WorkingDirectory, ignoreCase: true);

        var failedCd = await CommandTools.ExecuteInteractiveAsync(buffer,
                                                                  "cd Z:\\windowsaxon_missing_dir_99999",
                                                                  Ct,
                                                                  toRoot.WorkingDirectory);
        Assert.NotEqual(0, failedCd.Output.ExitCode);
        Assert.Equal(toRoot.WorkingDirectory, failedCd.WorkingDirectory, ignoreCase: true);
    }

    [Theory]
    [InlineData("powershell -ep bypass -c whoami", true)]
    [InlineData("pwsh -c 1+1", true)]
    [InlineData("PWSH.EXE -NoProfile", true)]
    [InlineData("\"C:\\Windows\\System32\\WindowsPowerShell\\v1.0\\powershell.exe\" -Command dir", true)]
    [InlineData("echo hi & powershell -c dir", true)]
    [InlineData("powershell_ise", true)]
    [InlineData("dir C:\\Users", false)]
    [InlineData("echo mypowershellfile.txt", false)]
    public void InvokesPowerShell_detects_powershell_invocations(string command, bool expected) =>
        Assert.Equal(expected, CommandTools.InvokesPowerShell(command));

    [Fact]
    public async Task Command_run_blocks_powershell_when_policy_forbids_scripts()
    {
        var checkedPolicy = false;
        var tools = new CommandTools
        {
            CheckPowerShellPolicy = () =>
            {
                checkedPolicy = true;
                throw new UnauthorizedAccessException("Blocked by policy.");
            },
        };

        await Assert.ThrowsAsync<UnauthorizedAccessException>(() => tools.RunAsync("powershell -ep bypass -c echo hi", Ct, _folder));
        Assert.True(checkedPolicy);
    }

    [Fact]
    public async Task Detached_start_command_returns_promptly_without_waiting_for_child_pipe_eof()
    {
        var tools = new CommandTools();
        var stopwatch = Stopwatch.StartNew();

        var result = await tools.RunAsync("start \"\" /b ping -n 6 127.0.0.1", Ct, _folder);
        stopwatch.Stop();

        Assert.Contains("Exit code: 0", result);
        Assert.True(stopwatch.Elapsed < TimeSpan.FromSeconds(3),
                    $"Detached start command took {stopwatch.Elapsed.TotalMilliseconds:F0} ms instead of returning after cmd.exe exited.");
    }

    [Theory]
    [InlineData(false)]
    [InlineData(true)]
    public void Terminal_read_uses_sensitive_read_approval_gate(bool remote)
    {
        var tools = new CommandTools();
        var catalog = new ToolCatalog();
        ToolRegistration.Add(catalog, tools);
        var policy = new ApprovalPolicy(catalog,
                                        [tools, new SensitiveReadRule(remote, "api.example.com")],
                                        ApprovalLevel.Read);

        var call = new FunctionCallContent("t1", "terminal_read");
        var decision = policy.Decide(call);

        Assert.Equal(remote ? ApprovalOutcome.Ask : ApprovalOutcome.AutoApprove, decision.Outcome);
        Assert.Equal(remote, decision.AllowForConversation);

        if (remote)
        {
            Assert.Contains("api.example.com", decision.Note);
            policy.AllowForConversation(new FunctionCallContent("grant", "terminal_read"));
            Assert.Equal(ApprovalOutcome.AutoApprove, policy.Decide(call).Outcome);
        }
    }

    [Fact]
    public void WindowsToolSet_registers_command_run_and_terminal_read_with_expected_metadata()
    {
        var catalog = new ToolCatalog();
        var buffer = new TerminalBuffer();
        using var toolSet = new WindowsToolSet(catalog,
                                               Substitute.For<IChatClient>(),
                                               _folder,
                                               "test",
                                               _ => throw new ArgumentException("No window"),
                                               () => { },
                                               _ => { },
                                               terminalBuffer: buffer);

        var commandRun = catalog.Find("command_run");
        Assert.NotNull(commandRun);
        Assert.Equal("scripts", commandRun.Group);
        Assert.Equal(RiskLevel.Danger, commandRun.Risk);
        Assert.True(commandRun.PolicyDriven);
        Assert.Equal(TimeSpan.FromSeconds(120), commandRun.Timeout);

        var terminalRead = catalog.Find("terminal_read");
        Assert.NotNull(terminalRead);
        Assert.Equal("utilities", terminalRead.Group);
        Assert.Equal(RiskLevel.Read, terminalRead.Risk);
        Assert.True(terminalRead.PolicyDriven);
        Assert.True(terminalRead.AlwaysInclude);
        Assert.True(terminalRead.NeedsApproval);
    }

    private static bool IsProcessAlive(int pid)
    {
        try
        {
            using var process = Process.GetProcessById(pid);

            return !process.HasExited;
        }
        catch (ArgumentException)
        {
            return false;
        }
    }

    private static string PickNonAsciiTextForEncoding(Encoding encoding)
    {
        var candidates = new[] { "繁體中文", "café naïve", "Ω≈ç√" };

        foreach (var candidate in candidates)
        {
            var bytes = encoding.GetBytes(candidate);

            if (encoding.GetString(bytes) == candidate)
            {
                return candidate;
            }
        }

        // Fall back to byte 0x82 which maps to a valid non-ASCII character in OEM code pages such as 437 and 850.
        return encoding.GetString([0x82]);
    }
}
