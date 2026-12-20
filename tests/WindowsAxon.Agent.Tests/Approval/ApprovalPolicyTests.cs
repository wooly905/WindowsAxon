using NSubstitute;
using WindowsAxon.Agent.Approval;
using WindowsAxon.Agent.Settings;
using WindowsAxon.Agent.Tools;

namespace WindowsAxon.Agent.Tests.Approval;

public class ApprovalPolicyTests
{
    [Theory]
    [InlineData("fs_read_document_outline")]
    [InlineData("fs_search_document")]
    [InlineData("fs_read_document")]
    public void Remote_document_reads_follow_approval_level(string name)
    {
        foreach (var level in Enum.GetValues<ApprovalLevel>())
        {
            var catalog = new ToolCatalog();
            catalog.Add(AIFunctionFactory.Create(() => "", name), "files", RiskLevel.Read, policyDriven: true);
            var policy = new ApprovalPolicy(catalog, [new SensitiveReadRule(true, "api.example.com")], level);
            var call = Call(name);
            policy.AllowForConversation(call);
            var expected = level == ApprovalLevel.All
                ? new ApprovalDecision(ApprovalOutcome.AutoApprove, false, null)
                : new ApprovalDecision(ApprovalOutcome.Ask, false, "The content will be sent to api.example.com.");
            Assert.Equal(expected, policy.Decide(call));
        }
    }

    [Fact]
    public void Automatic_read_approval_does_not_run_the_rule_decision()
    {
        var catalog = new ToolCatalog();
        catalog.Add(AIFunctionFactory.Create(() => "", "read"), "local", RiskLevel.Read);
        var rule = Substitute.For<IApprovalRule>();
        rule.AppliesTo("read").Returns(true);
        var policy = new ApprovalPolicy(catalog, [rule], autoApprove: true);

        Assert.Equal(ApprovalOutcome.AutoApprove, policy.Decide(new FunctionCallContent("id", "read")).Outcome);
        rule.DidNotReceiveWithAnyArgs().Decide(default!);
        rule.Received(1).AlwaysAsks(Arg.Any<FunctionCallContent>());
    }

    private static ApprovalPolicy Policy(bool remote = false, bool autoApprove = false)
    {
        var catalog = new ToolCatalog();
        catalog.Add(AIFunctionFactory.Create(() => "", "wallpaper_set"), "personalize", RiskLevel.Change);
        catalog.Add(AIFunctionFactory.Create(() => "", "fs_delete"), "files", RiskLevel.Danger);
        catalog.Add(AIFunctionFactory.Create(() => "", "fs_read_text"), "files", RiskLevel.Read, policyDriven: true);
        return new ApprovalPolicy(catalog, [new SensitiveReadRule(remote, "api.example.com")], autoApprove);
    }

    private static FunctionCallContent Call(string name) => new("c1", name);

    [Theory]
    [InlineData("wallpaper_set")]
    [InlineData("fs_delete")]
    [InlineData("fs_read_text")]
    public void Auto_approve_cannot_bypass_sensitive_actions(string tool)
    {
        Assert.Equal(ApprovalOutcome.Ask, Policy(remote: true, autoApprove: true).Decide(Call(tool)).Outcome);
    }

    [Fact]
    public void Auto_approve_still_asks_for_an_unknown_tool()
    {
        Assert.Equal(ApprovalOutcome.Ask, Policy(autoApprove: true).Decide(Call("mystery")).Outcome);
    }

    [Theory]
    [InlineData("wallpaper_set")]
    [InlineData("fs_delete")]
    [InlineData("fs_read_text")]
    [InlineData("mystery")]
    public void Approve_all_approves_every_tool(string tool)
    {
        var catalog = new ToolCatalog();
        catalog.Add(AIFunctionFactory.Create(() => "", "wallpaper_set"), "personalize", RiskLevel.Change);
        catalog.Add(AIFunctionFactory.Create(() => "", "fs_delete"), "files", RiskLevel.Danger);
        catalog.Add(AIFunctionFactory.Create(() => "", "fs_read_text"), "files", RiskLevel.Read, policyDriven: true);
        var policy = new ApprovalPolicy(catalog, [new SensitiveReadRule(true, "api.example.com")], approveAll: true);

        Assert.Equal(ApprovalOutcome.AutoApprove, policy.Decide(Call(tool)).Outcome);
    }

    [Fact]
    public void Approve_all_is_off_by_default()
    {
        Assert.False(new WindowsAxon.Agent.Settings.ChatSettings().ApproveAllTools);
    }

    [Fact]
    public void Auto_approve_is_the_default_setting()
    {
        Assert.True(new WindowsAxon.Agent.Settings.ChatSettings().AutoApproveTools);
    }

    [Fact]
    public void Change_tool_asks_without_conversation_grant()
    {
        var decision = Policy().Decide(Call("wallpaper_set"));

        Assert.Equal(new ApprovalDecision(ApprovalOutcome.Ask, false, null), decision);
    }

    [Fact]
    public void Change_tool_cannot_inherit_a_conversation_grant()
    {
        var policy = Policy();
        policy.AllowForConversation(Call("wallpaper_set"));

        Assert.Equal(ApprovalOutcome.Ask, policy.Decide(Call("wallpaper_set")).Outcome);

        policy.Reset();
        Assert.Equal(ApprovalOutcome.Ask, policy.Decide(Call("wallpaper_set")).Outcome);
    }

    [Fact]
    public void Danger_tool_asks_every_time()
    {
        var policy = Policy();
        policy.AllowForConversation(Call("fs_delete"));

        Assert.Equal(new ApprovalDecision(ApprovalOutcome.Ask, false, null), policy.Decide(Call("fs_delete")));
    }

    [Fact]
    public void Unknown_tool_asks_without_allow_always()
    {
        Assert.Equal(new ApprovalDecision(ApprovalOutcome.Ask, false, null), Policy().Decide(Call("mystery")));
    }

    [Fact]
    public void Sensitive_read_runs_without_approval_on_a_local_endpoint()
    {
        Assert.Equal(ApprovalOutcome.AutoApprove, Policy(remote: false).Decide(Call("fs_read_text")).Outcome);
    }

    [Fact]
    public void Sensitive_read_asks_on_a_remote_endpoint_and_names_the_host()
    {
        var policy = Policy(remote: true);

        var decision = policy.Decide(Call("fs_read_text"));

        Assert.Equal(ApprovalOutcome.Ask, decision.Outcome);
        Assert.True(decision.AllowForConversation);
        Assert.Equal("The content will be sent to api.example.com.", decision.Note);

        policy.AllowForConversation(Call("fs_read_text"));
        Assert.Equal(ApprovalOutcome.AutoApprove, policy.Decide(Call("fs_read_text")).Outcome);
    }

    private static ApprovalPolicy LocalPolicy()
    {
        var catalog = new ToolCatalog();
        catalog.Add(AIFunctionFactory.Create(() => "", "wallpaper_set"), "personalize", RiskLevel.Change);
        catalog.Add(AIFunctionFactory.Create(() => "", "fs_delete"), "files", RiskLevel.Danger);
        catalog.Add(AIFunctionFactory.Create(() => "", "fs_read_text"), "files", RiskLevel.Read, policyDriven: true);
        catalog.Add(AIFunctionFactory.Create(() => "", "send"), "mesh", RiskLevel.Change, outbound: true);
        return new ApprovalPolicy(catalog, [new SensitiveReadRule(true, "api.example.com")], ApprovalLevel.Local);
    }

    [Theory]
    [InlineData("wallpaper_set")]
    [InlineData("fs_read_text")]
    public void Local_level_approves_local_reads_and_changes(string tool)
    {
        Assert.Equal(ApprovalOutcome.AutoApprove, LocalPolicy().Decide(Call(tool)).Outcome);
    }

    [Theory]
    [InlineData("fs_delete")]
    [InlineData("send")]
    [InlineData("mystery")]
    public void Local_level_asks_for_danger_outbound_and_unknown_tools(string tool)
    {
        Assert.Equal(ApprovalOutcome.Ask, LocalPolicy().Decide(Call(tool)).Outcome);
    }

    [Fact]
    public void Local_level_respects_a_rule_that_always_asks()
    {
        var catalog = new ToolCatalog();
        catalog.Add(AIFunctionFactory.Create(() => "", "app_launch"), "apps", RiskLevel.Change, policyDriven: true);
        var rule = Substitute.For<IApprovalRule>();
        rule.AppliesTo("app_launch").Returns(true);
        rule.AlwaysAsks(Arg.Any<FunctionCallContent>()).Returns(true);
        rule.Decide(Arg.Any<FunctionCallContent>()).Returns(new ApprovalDecision(ApprovalOutcome.Ask, false, null));

        var policy = new ApprovalPolicy(catalog, [rule], ApprovalLevel.Local);

        Assert.Equal(ApprovalOutcome.Ask, policy.Decide(Call("app_launch")).Outcome);
    }

    [Theory]
    [InlineData(false, false, ApprovalLevel.Ask)]
    [InlineData(true, false, ApprovalLevel.Read)]
    [InlineData(true, true, ApprovalLevel.All)]
    public void Legacy_settings_map_to_an_approval_level(bool autoApprove, bool approveAll, ApprovalLevel expected)
    {
        var chat = new ChatSettings { AutoApproveTools = autoApprove, ApproveAllTools = approveAll };

        Assert.Equal(expected, chat.ResolveApprovalLevel());
        Assert.Equal(ApprovalLevel.Local, (chat with { ApprovalLevel = ApprovalLevel.Local }).ResolveApprovalLevel());
    }

    [Fact]
    public void Sensitive_read_with_arguments_hides_the_conversation_option()
    {
        var call = new FunctionCallContent("1", "fs_read_text", new Dictionary<string, object?> { ["path"] = "a.txt" });

        var decision = Policy(remote: true).Decide(call);

        Assert.Equal(ApprovalOutcome.Ask, decision.Outcome);
        Assert.False(decision.AllowForConversation);
    }
}
