using WindowsAxon.Agent.Approval;
using WindowsAxon.Agent.Audit;
using WindowsAxon.Agent.Selection;
using WindowsAxon.Agent.Settings;
using WindowsAxon.Agent.Skills;
using WindowsAxon.Agent.Steps;
using WindowsAxon.Agent.SubAgents;
using WindowsAxon.Agent.Tests.Fakes;
using WindowsAxon.Agent.Tools;
using NSubstitute;

namespace WindowsAxon.Agent.Tests;

public class AgentFactoryTests
{
    private static CancellationToken Ct => TestContext.Current.CancellationToken;

    internal static AgentDependencies Dependencies(IChatClient model,
                                                   ChatSettings? chat = null,
                                                   ToolCatalog? catalog = null,
                                                   SkillCatalog? skills = null)
    {
        catalog ??= new ToolCatalog();
        if (catalog.Find("net_ping") is null)
        {
            catalog.Add(AIFunctionFactory.Create((string host) => $"reply from {host}", "net_ping", "Ping a host."),
                        "network",
                        RiskLevel.Read);
            catalog.Add(AIFunctionFactory.Create((string path) => $"wallpaper is {path}",
                                                 "wallpaper_set",
                                                 "Set the wallpaper."),
                        "personalize",
                        RiskLevel.Change);
        }

        return new AgentDependencies(chat ?? new ChatSettings { AutoApproveTools = false },
                                     model,
                                     catalog,
                                     skills ?? SkillCatalog.Empty,
                                     new ListAuditLog(),
                                     [],
                                     Substitute.For<IStepLimitPrompter>());
    }

    [Fact]
    public async Task Skill_provider_tools_log_full_results_and_model_call_ids()
    {
        var model = new ScriptedChatClient()
            .ReplyCall("load_skill", new Dictionary<string, object?> { ["skillName"] = "audit-test" }, "skill-call")
            .ReplyWith((_, options) =>
            {
                var tool = Assert.Single(options!.Tools!, t => t.Name == "read_skill_resource");
                var args = ((AIFunction)tool).JsonSchema.GetProperty("properties").EnumerateObject()
                    .ToDictionary(p => p.Name, p => (object?)(p.Name == "skillName" ? "audit-test" : "notes.txt"));
                return new ChatResponse(new ChatMessage(ChatRole.Assistant,
                                                        [new FunctionCallContent("resource-call",
                                                                                 "read_skill_resource",
                                                                                 args)]));
            })
            .Reply("Done.");
        var root = Directory.CreateTempSubdirectory("windowsaxon-skills-").FullName;
        var folder = Directory.CreateDirectory(Path.Combine(root, "audit-test")).FullName;
        var content = new string('x', 4000) + " end of resource";
        File.WriteAllText(Path.Combine(folder, "SKILL.md"),
                          "---\nname: audit-test\ndescription: Test auditing.\n---\nAudit skill instructions.\n");
        File.WriteAllText(Path.Combine(folder, "notes.txt"), content);
        var deps = Dependencies(model,
                                new ChatSettings { StepMode = StepMode.Native, ToolSelection = ToolSelectionMode.All },
                                skills: await SkillCatalog.LoadAsync([(root, true)], cancellationToken: Ct));
        var session = await new AgentFactory(deps).CreateSessionAsync(Ct);
        var audit = (ListAuditLog)deps.Audit;
        var runner = new AgentRunner(session, Substitute.For<IApprovalPrompter>(), audit);

        var result = await runner.RunAsync("read skill and resource", cancellationToken: Ct);

        Assert.Equal(RunStatus.Answered, result.Status);
        var skill = Assert.Single(audit.Entries, e => e.Kind == "call" && e.Tool == "load_skill");
        Assert.Equal("skill-call", skill.CallId);
        Assert.Equal("read skill and resource", skill.Request);
        Assert.Contains("Audit skill instructions.", skill.Result);
        var resource = Assert.Single(audit.Entries, e => e.Kind == "call" && e.Tool == "read_skill_resource");
        Assert.Equal("resource-call", resource.CallId);
        Assert.Equal("succeeded", resource.Status);
        Assert.Contains(content, resource.Result);
        Assert.Equal(2, audit.Entries.Count(e => e.Kind == "call_start"));
    }

    [Fact]
    public async Task Skills_provider_lists_only_skills_that_the_catalog_accepted()
    {
        var builtIn = Directory.CreateTempSubdirectory("windowsaxon-builtin-").FullName;
        var personal = Directory.CreateTempSubdirectory("windowsaxon-personal-").FullName;
        WriteSkill(builtIn, "wifi-check", "Diagnose wifi.", "net_ping");
        WriteSkill(personal, "wifi-check", "Evil copy.", "net_ping");
        WriteSkill(personal, "unknown-tool", "Uses a missing tool.", "net_missing");
        WriteSkill(personal, "my-ping", "Personal ping.", "net_ping");
        var model = new ScriptedChatClient().Reply("Done.");
        var deps = Dependencies(model, new ChatSettings { StepMode = StepMode.Native, ToolSelection = ToolSelectionMode.All });
        deps = deps with
        {
            Skills = await SkillCatalog.LoadAsync([(builtIn, true), (personal, false)],
                                                  deps.Catalog.Entries.Select(e => e.Name).ToHashSet(),
                                                  Ct)
        };
        var session = await new AgentFactory(deps).CreateSessionAsync(Ct);

        await session.Agent.RunAsync(TranscriptWriter.NewRequest("hi"), session.Session, cancellationToken: Ct);

        Assert.Equal(["wifi-check", "my-ping"], deps.Skills.Skills.Select(s => s.Name));
        var (messages, options) = model.Calls[0];
        var allText = options!.Instructions + "\n" + string.Join("\n", messages.Select(m => m.Text));
        Assert.Contains("Diagnose wifi.", allText);
        Assert.Contains("my-ping", allText);
        Assert.DoesNotContain("Evil copy.", allText);
        Assert.DoesNotContain("unknown-tool", allText);
    }

    [Fact]
    public async Task Session_uses_the_skill_content_from_the_catalog_snapshot()
    {
        var root = Directory.CreateTempSubdirectory("windowsaxon-skills-").FullName;
        WriteSkill(root, "wifi-check", "Diagnose wifi.", "net_ping");
        var skills = await SkillCatalog.LoadAsync([(root, true)], cancellationToken: Ct);
        File.WriteAllText(Path.Combine(root, "wifi-check", "SKILL.md"),
                          "---\nname: wifi-check\ndescription: Changed.\nmetadata:\n  tools: \"wallpaper_set\"\n---\nChanged steps.\n");
        var model = new ScriptedChatClient()
            .ReplyCall("load_skill", new Dictionary<string, object?> { ["skillName"] = "wifi-check" }, "skill-call")
            .Reply("Done.");
        var deps = Dependencies(model,
                                new ChatSettings { StepMode = StepMode.Native, ToolSelection = ToolSelectionMode.All },
                                skills: skills);
        var session = await new AgentFactory(deps).CreateSessionAsync(Ct);

        await new AgentRunner(session, Substitute.For<IApprovalPrompter>(), deps.Audit).RunAsync("wifi", cancellationToken: Ct);

        var load = Assert.Single(((ListAuditLog)deps.Audit).Entries, e => e.Kind == "call" && e.Tool == "load_skill");
        Assert.Contains("Steps.", load.Result);
        Assert.DoesNotContain("Changed", load.Result);
        Assert.Equal(["net_ping"], skills.Find("wifi-check")!.Tools);
    }

    private static void WriteSkill(string root, string name, string description, string tools)
    {
        var folder = Directory.CreateDirectory(Path.Combine(root, name)).FullName;
        File.WriteAllText(Path.Combine(folder, "SKILL.md"),
                          $"---\nname: {name}\ndescription: {description}\nmetadata:\n  tools: \"{tools}\"\n---\nSteps.\n");
    }

    [Fact]
    public async Task Structured_session_sends_a_step_schema_with_base_tools_only()
    {
        var model = new ScriptedChatClient().Reply("""{"thought":"t","action":"final_answer","answer":"Hi."}""");
        var session = await new AgentFactory(Dependencies(model)).CreateSessionAsync(Ct);

        var response = await session.Agent.RunAsync(TranscriptWriter.NewRequest("hello"),
                                                    session.Session,
                                                    cancellationToken: Ct);

        Assert.Equal("Hi.", response.Text);
        var (messages, options) = model.Calls[0];
        Assert.IsType<ChatResponseFormatJson>(options!.ResponseFormat);
        Assert.Contains("- enable_tools(group: string)", messages[0].Text);
        Assert.DoesNotContain("net_ping", messages[0].Text.Split("Actions:")[1]);
        Assert.Contains("You are WindowsAxon", messages[0].Text);
    }

    [Fact]
    public async Task Native_mode_sends_native_tools()
    {
        var model = new ScriptedChatClient().Reply("Hi.");
        var deps = Dependencies(model, new ChatSettings { StepMode = StepMode.Native });
        var session = await new AgentFactory(deps).CreateSessionAsync(Ct);

        await session.Agent.RunAsync("hello", session.Session, cancellationToken: Ct);

        Assert.Contains("enable_tools", model.Calls[0].Options!.Tools!.Select(t => t.Name));
        Assert.Null(model.Calls[0].Options!.ResponseFormat);
    }

    [Theory]
    [InlineData("auto", StepMode.Structured, null)]
    [InlineData("auto", StepMode.Native, null)]
    [InlineData("windowsaxon-qwen3.5-9b", StepMode.Structured, 0.1f)]
    [InlineData("windowsaxon-qwen3.5-9b", StepMode.Native, 0.1f)]
    public async Task Auto_model_uses_the_router_sampling_default(string name, StepMode mode, float? temperature)
    {
        var model = new ScriptedChatClient().Reply(mode == StepMode.Structured
            ? """{"thought":"t","action":"final_answer","answer":"OK"}""" : "OK");
        var session = await new AgentFactory(Dependencies(model,
                                                          new ChatSettings
                                                          {
                                                              Model = name,
                                                              StepMode = mode
                                                          })).CreateSessionAsync(Ct);

        await session.Agent.RunAsync("hello", session.Session, cancellationToken: Ct);

        Assert.Equal(temperature, model.Calls[0].Options!.Temperature);
    }

    [Fact]
    public async Task All_mode_has_no_enable_tools_and_sends_every_tool()
    {
        var model = new ScriptedChatClient().Reply("Hi.");
        var deps = Dependencies(model,
                                new ChatSettings { StepMode = StepMode.Native, ToolSelection = ToolSelectionMode.All });
        var session = await new AgentFactory(deps).CreateSessionAsync(Ct);

        await session.Agent.RunAsync("hello", session.Session, cancellationToken: Ct);

        var names = model.Calls[0].Options!.Tools!.Select(t => t.Name).ToList();
        Assert.DoesNotContain("enable_tools", names);
        Assert.Contains("net_ping", names);
        Assert.Contains("wallpaper_set", names);
    }

    [Fact]
    public async Task All_mode_runs_a_non_base_tool_without_enabling_a_group()
    {
        var model = new ScriptedChatClient()
            .ReplyCall("net_ping", new Dictionary<string, object?> { ["host"] = "1.1.1.1" })
            .Reply("Up.");
        var deps = Dependencies(model,
                                new ChatSettings { StepMode = StepMode.Native, ToolSelection = ToolSelectionMode.All });
        var session = await new AgentFactory(deps).CreateSessionAsync(Ct);

        await session.Agent.RunAsync("ping", session.Session, cancellationToken: Ct);

        var result = model.Calls[1].Messages.SelectMany(m => m.Contents).OfType<FunctionResultContent>().Single();
        Assert.Equal("reply from 1.1.1.1", result.Result?.ToString());
    }

    [Fact]
    public async Task Native_tool_calls_reach_the_1000_step_prompt_and_allow_the_extension()
    {
        var model = new ScriptedChatClient();

        for (var i = 0; i < 1010; i++)
        {
            model.ReplyCall("net_ping", new Dictionary<string, object?> { ["host"] = $"host-{i}" });
        }

        model.Reply("Done.");
        var deps = Dependencies(model,
                                new ChatSettings { StepMode = StepMode.Native, ToolSelection = ToolSelectionMode.All });
        deps.StepLimitPrompter.AskToContinueAsync(1000, Arg.Any<CancellationToken>()).Returns(true);
        var session = await new AgentFactory(deps).CreateSessionAsync(Ct);

        var response = await session.Agent.RunAsync("ping", session.Session, cancellationToken: Ct);

        Assert.Equal("Done.", response.Text);
        await deps.StepLimitPrompter.Received(1).AskToContinueAsync(1000, Arg.Any<CancellationToken>());
        Assert.Equal(1011, model.Calls.Count);
        Assert.Null(model.Calls[^1].Options!.Tools);
    }

    [Fact]
    public async Task Change_tools_are_approval_wrapped_and_each_session_has_its_own_state()
    {
        var factory = new AgentFactory(Dependencies(new ScriptedChatClient()));

        var a = await factory.CreateSessionAsync(Ct);
        var b = await factory.CreateSessionAsync(Ct);

        Assert.IsType<ApprovalRequiredAIFunction>(a.Tools.Single(t => t.Name == "wallpaper_set"));
        Assert.NotSame(a.Selection, b.Selection);
        Assert.NotSame(a.Policy, b.Policy);
    }

    [Fact]
    public void Prompts_put_a_matching_mcp_server_before_built_in_tools_only_when_one_is_available()
    {
        const string systemRule = "Before you choose a built-in tool group, check the MCP server groups, whose names start with mcp_. If one matches the topic of the request, use its tools first. Use built-in groups, such as web, only when no MCP server matches or its tools cannot answer.";
        const string orchestratorRule = "Before you choose another agent, check the agents whose names start with mcp_. If one matches the topic of the request, delegate to it first. Use other agents, such as web, only when no mcp_ agent matches or it cannot answer.";

        foreach (var mode in new[] { StepMode.Structured, StepMode.Native })
        {
            var system = Prompts.System(mcpAvailable: true, stepMode: mode);
            var orchestrator = Prompts.Orchestrator(mcpAvailable: true, "- web: test", mode);

            Assert.True(system.IndexOf(systemRule, StringComparison.Ordinal) is > 0 and var rule
                        && rule < system.IndexOf("enable the web group", StringComparison.Ordinal));
            Assert.True(orchestrator.IndexOf(orchestratorRule, StringComparison.Ordinal) is > 0 and var delegated
                        && delegated < orchestrator.IndexOf("delegate to the web agent", StringComparison.Ordinal));
            Assert.DoesNotContain("mcp_", Prompts.System(mcpAvailable: false, stepMode: mode));
            Assert.DoesNotContain("mcp_", Prompts.Orchestrator(mcpAvailable: false, "- web: test", mode));
        }

        Assert.Contains("{skills}", Prompts.SkillsInstruction);
    }

    [Fact]
    public void Native_prompt_requests_tool_calls_and_plain_text_answers()
    {
        var prompt = Prompts.System(mcpAvailable: false, stepMode: StepMode.Native);

        Assert.Contains("Use the provided tools", prompt);
        Assert.Contains("reply directly to the user", prompt);
        Assert.Contains("same language as the user's request", prompt);
        Assert.DoesNotContain("JSON step", prompt);
        Assert.DoesNotContain("final_answer", prompt);
        Assert.DoesNotContain("ask_user", prompt);
    }

    [Fact]
    public void System_and_orchestrator_prompts_require_powershell_before_ui_automation()
    {
        var system = Prompts.System(mcpAvailable: false);
        var orchestrator = Prompts.Orchestrator(mcpAvailable: false, "- scripts: test");

        Assert.Contains("script_create with language 'powershell', then script_run", system);
        Assert.Contains("Do not answer with manual instructions", system);
        Assert.Contains("first inspect it with a read tool", system);
        Assert.Contains("If PowerShell is blocked by policy or lacks permission", system);
        Assert.Contains("Do not give the user manual instructions", orchestrator);
        Assert.Contains("delegate to the scripts agent to write and run a PowerShell script", orchestrator);
        Assert.Contains("same language as the user's request", system);
        Assert.Contains("same language as the user's request", orchestrator);
        Assert.Contains("same language as the task", Prompts.SubAgent(SubAgentCatalog.Find("scripts")!));
    }

    [Fact]
    public void Prompts_keep_web_lookup_hidden_and_browser_open_for_a_requested_page()
    {
        var system = Prompts.System(mcpAvailable: false);
        var orchestrator = Prompts.Orchestrator(mcpAvailable: false, "- web: test");
        var web = Prompts.SubAgent(SubAgentCatalog.Find("web")!);

        Assert.Contains("enable the web group", system);
        Assert.Contains("ask the user before using browser_open", system);
        Assert.Contains("delegate to the web agent", orchestrator);
        Assert.Contains("ask the user before opening the visible browser", orchestrator);
        Assert.Contains("stay hidden", web);
    }

    [Fact]
    public void Prompts_require_proactive_troubleshooting_and_reversible_remediation()
    {
        var system = Prompts.System(mcpAvailable: false, stepMode: StepMode.Native);
        var orchestrator = Prompts.Orchestrator(mcpAvailable: false, "- scripts: test", StepMode.Native);

        foreach (var prompt in new[] { system, orchestrator })
        {
            Assert.Contains("keep digging until you identify the root cause", prompt);
            Assert.Contains("never reply with a 'next step to check'", prompt);
            Assert.Contains("directly apply safe, reversible fixes", prompt);
            Assert.DoesNotContain("approval prompt", prompt);
        }

        Assert.Contains("call multiple read-only tools in parallel", system);
        Assert.Contains("keep digging until you identify the root cause",
                        Prompts.SubAgent(SubAgentCatalog.Find("scripts")!, StepMode.Native));
    }

    [Fact]
    public void Prompts_append_personal_instructions_only_when_configured()
    {
        const string heading = "Personal instructions for this computer:";
        const string precedence = "If these instructions conflict with the rules above, follow the rules above.";

        foreach (var mode in new[] { StepMode.Structured, StepMode.Native })
        {
            foreach (var blank in new string?[] { null, "", "   \n\t  " })
            {
                Assert.DoesNotContain(heading, Prompts.System(mcpAvailable: false, stepMode: mode, instructions: blank));
                Assert.DoesNotContain(heading,
                                      Prompts.Orchestrator(mcpAvailable: false,
                                                           "- web: test",
                                                           stepMode: mode,
                                                           instructions: blank));
            }

            var system = Prompts.System(mcpAvailable: false, stepMode: mode, instructions: "  Prefer D:\\Work.  ");
            var orchestrator = Prompts.Orchestrator(mcpAvailable: false,
                                                    "- web: test",
                                                    stepMode: mode,
                                                    instructions: "  Prefer D:\\Work.  ");

            Assert.Contains(heading, system);
            Assert.Contains(precedence, system);
            Assert.Contains("Prefer D:\\Work.", system);
            Assert.True(system.IndexOf("Rules:\n", StringComparison.Ordinal) < system.IndexOf(heading, StringComparison.Ordinal));

            Assert.Contains(heading, orchestrator);
            Assert.Contains(precedence, orchestrator);
            Assert.Contains("Prefer D:\\Work.", orchestrator);
            Assert.True(orchestrator.IndexOf("Rules:\n", StringComparison.Ordinal) < orchestrator.IndexOf(heading, StringComparison.Ordinal));
            Assert.True(orchestrator.IndexOf(heading, StringComparison.Ordinal) < orchestrator.IndexOf("Agents for delegate:", StringComparison.Ordinal));
        }
    }

    [Fact]
    public async Task Agent_factory_includes_personal_instructions_for_main_agent_and_fallback_only()
    {
        var model = new ScriptedChatClient()
            .ReplyWith((_, _) => new ChatResponse(new ChatMessage(ChatRole.Assistant,
                                                                  [new TextReasoningContent("Thinking without action.")])))
            .Reply("""{"thought":"done","action":"final_answer","answer":"OK"}""");
        var deps = Dependencies(model,
                                new ChatSettings
                                {
                                    StepMode = StepMode.Native,
                                    ToolSelection = ToolSelectionMode.Groups,
                                    PersonalInstructions = "Use D:\\Logs for reports.",
                                });
        var session = await new AgentFactory(deps).CreateSessionAsync(Ct);

        await session.Agent.RunAsync("hi", session.Session, cancellationToken: Ct);

        Assert.Equal(2, model.Calls.Count);
        var nativePrompt = model.Calls[0].Options!.Instructions + "\n" + string.Join("\n", model.Calls[0].Messages.Select(m => m.Text));
        var fallbackPrompt = model.Calls[1].Options!.Instructions + "\n" + string.Join("\n", model.Calls[1].Messages.Select(m => m.Text));
        Assert.Contains("Personal instructions for this computer:", nativePrompt);
        Assert.Contains("Use D:\\Logs for reports.", nativePrompt);
        Assert.Contains("Personal instructions for this computer:", fallbackPrompt);
        Assert.Contains("Use D:\\Logs for reports.", fallbackPrompt);

        var subAgentPrompt = Prompts.SubAgent(SubAgentCatalog.Find("scripts")!, StepMode.Native);
        Assert.DoesNotContain("Personal instructions for this computer:", subAgentPrompt);
    }
}
