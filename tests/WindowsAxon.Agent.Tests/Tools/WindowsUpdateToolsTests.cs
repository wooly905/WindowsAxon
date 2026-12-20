using System.ComponentModel;
using System.Diagnostics;
using System.Text;
using WindowsAxon.Agent.Approval;
using WindowsAxon.Agent.Settings;
using WindowsAxon.Agent.Tools;
using WindowsAxon.WindowsTools;

namespace WindowsAxon.Agent.Tests.Tools;

public sealed class WindowsUpdateToolsTests
{
    private const string Id = "11111111-2222-3333-4444-555555555555";

    private static WindowsUpdateTools Tools(Func<ProcessStartInfo, Process?>? launch = null)
    {
        var tools = new WindowsUpdateTools(Path.Combine(Path.GetTempPath(), "windowsaxon-wu-" + Guid.NewGuid().ToString("N")), "session")
        {
            LaunchElevated = launch ?? (_ => throw new InvalidOperationException("Must not launch."))
        };
        tools.Remember($$"""[{"Id":"{{Id}}","Title":"Fixture cumulative update"}]""");
        return tools;
    }

    [Fact]
    public void Install_approval_always_asks_and_names_each_update()
    {
        var tools = Tools();
        var catalog = new ToolCatalog();
        ToolRegistration.Add(catalog, tools);
        var policy = new ApprovalPolicy(catalog, [tools], ApprovalLevel.Local);

        var decision = policy.Decide(new FunctionCallContent("fixture", "windows_update_install",
            new Dictionary<string, object?> { ["ids"] = new[] { Id } }));

        Assert.Equal(ApprovalOutcome.Ask, decision.Outcome);
        Assert.False(decision.AllowForConversation);
        Assert.Contains("Download and install 1 Windows update(s) with administrator rights.", decision.Note);
        Assert.Contains($"- Fixture cumulative update [{Id}]", decision.Note);
    }

    [Fact]
    public async Task Install_rejects_ids_that_are_not_in_the_last_search()
    {
        var error = await Assert.ThrowsAsync<ArgumentException>(() =>
            Tools().Install(["99999999-2222-3333-4444-555555555555"], CancellationToken.None));

        Assert.StartsWith("Run windows_update_search first.", error.Message);
    }

    [Fact]
    public async Task Install_reports_a_denied_administrator_prompt()
    {
        ProcessStartInfo? started = null;
        var tools = Tools(start =>
        {
            started = start;
            throw new Win32Exception(1223);
        });

        var error = await Assert.ThrowsAsync<UnauthorizedAccessException>(() =>
            tools.Install([Id.ToUpperInvariant()], CancellationToken.None, downloadOnly: true));

        Assert.Contains("No updates were downloaded or installed.", error.Message);
        Assert.Equal("runas", started!.Verb);
        var script = Encoding.Unicode.GetString(Convert.FromBase64String(started.ArgumentList[^1]));
        Assert.Contains($"$ids = @('{Id}')", script);
        Assert.Contains("$downloadOnly = $true", script);
    }
}
