using System.Diagnostics;
using WindowsAxon.WindowsTools;

namespace WindowsAxon.Agent.Tests.Tools;

public class ChildProcessesTests
{
    [Fact]
    public void Find_returns_children_and_grandchildren_but_not_detached_processes()
    {
        using var kept = StartPing();
        using var helper = Process.Start(new ProcessStartInfo("cmd.exe", "/c ping -n 30 127.0.0.1 > nul")
        {
            UseShellExecute = false,
            CreateNoWindow = true,
        })!;
        try
        {
            ChildProcesses.Detach(kept);
            Thread.Sleep(500);

            var found = ChildProcesses.Find();

            Assert.Contains(helper.Id, found);
            Assert.DoesNotContain(kept.Id, found);
            Assert.Contains(found, id => id != kept.Id && IsPing(id));
        }
        finally
        {
            helper.Kill(entireProcessTree: true);
            kept.Kill(entireProcessTree: true);
        }
    }

    private static Process StartPing() =>
        Process.Start(new ProcessStartInfo("ping.exe", "-n 30 127.0.0.1")
        {
            UseShellExecute = false,
            CreateNoWindow = true,
        })!;

    private static bool IsPing(int id)
    {
        try
        {
            using var process = Process.GetProcessById(id);

            return process.ProcessName.Equals("ping", StringComparison.OrdinalIgnoreCase);
        }
        catch (ArgumentException)
        {
            return false;
        }
    }
}
