using System.Text.Json;
using Microsoft.Agents.AI;
using Microsoft.Extensions.AI;
using WindowsAxon.Agent.Approval;
using WindowsAxon.Agent.Audit;
using WindowsAxon.Agent.Guard;
using WindowsAxon.Agent.Selection;
using WindowsAxon.Agent.Settings;
using WindowsAxon.Agent.Skills;
using WindowsAxon.Agent.Steps;
using WindowsAxon.Agent.SubAgents;
using WindowsAxon.Agent.Tools;

namespace WindowsAxon.Agent;

public sealed class AgentFactory(AgentDependencies dependencies)
{
    public async Task<WindowsAxonSession> CreateSessionAsync(CancellationToken cancellationToken = default)
    {
        var d = dependencies;
        var groups = d.Chat.ToolSelection == ToolSelectionMode.Groups;
        var subAgents = d.Chat.ToolSelection == ToolSelectionMode.SubAgents;
        var selection = new ToolSelectionState(d.Catalog, d.Chat.MaxActiveTools) { AllToolsActive = !groups };
        var steps = new StepEvents();
        var calls = new CallTracker();
        var ledger = new ApprovalLedger();
        var policy = new ApprovalPolicy(d.Catalog, d.ApprovalRules, d.Chat.ResolveApprovalLevel());
        var approvals = new ApprovalLoop(policy, ledger, d.Audit);
        var allAgents = SubAgentCatalog.All.Concat(d.ExtraAgents ?? []).ToList();
        var toolsByAgent = allAgents.ToDictionary(a => a.Name,
                                                  a => (IReadOnlyList<string>)d.Catalog.Entries
                                                      .Where(a.Includes)
                                                      .Select(e => e.Name)
                                                      .ToList());
        var agents = allAgents.Where(a => toolsByAgent[a.Name].Count > 0).ToList();
        var agentList = DelegateFunction.DescribeAgents(agents, toolsByAgent);
        var mcpAvailable = d.Catalog.Groups.Any(g => g.StartsWith(McpServerSettings.GroupPrefix, StringComparison.Ordinal));
        var fallbackPrompt = subAgents
            ? Prompts.Orchestrator(mcpAvailable, agentList, StepMode.Structured, d.Chat.PersonalInstructions)
            : Prompts.System(mcpAvailable, StepMode.Structured, d.Chat.PersonalInstructions);

        var tools = d.Catalog.BuildAgentTools(entry => new GuardedAIFunction(entry, selection, calls, ledger, d.Audit),
                                              entry => !subAgents || entry.AlwaysInclude || SubAgentCatalog.MainGroups.Contains(entry.Group))
            .ToList();

        if (groups)
        {
            tools.Add(new EnableToolsFunction(d.Catalog,
                                              selection,
                                              d.ExtraAgents?.ToDictionary(a => a.Name, a => a.Description)));
        }
        else if (subAgents && agents.Count > 0)
        {
            tools.Add(new DelegateFunction(agents,
                                           (definition, trace) => CreateSubAgent(definition,
                                                                                 trace,
                                                                                 selection.Budget,
                                                                                 ledger),
                                           approvals,
                                           selection));
        }

        // The catalog snapshot, so the skill list and content match the metadata.tools that ToolScopeChatClient uses.
        var skillsProvider = new AgentSkillsProvider(d.Skills.AgentSkills,
                                                     new AgentSkillsProviderOptions
                                                     {
                                                         DisableLoadSkillApproval = true,
                                                         DisableReadSkillResourceApproval = true,
                                                         SkillsInstructionPrompt = Prompts.SkillsInstruction,
                                                     });

        var agent = BuildChatClient(selection, steps, ledger, scopeTools: groups, fallbackPrompt)
            .AsAIAgent(new ChatClientAgentOptions
            {
                Name = "WindowsAxon",
                ChatOptions = new ChatOptions
                {
                    Instructions = subAgents
                        ? Prompts.Orchestrator(mcpAvailable, agentList, d.Chat.StepMode, d.Chat.PersonalInstructions)
                        : Prompts.System(mcpAvailable, d.Chat.StepMode, d.Chat.PersonalInstructions),
                    Temperature = Temperature,
                    Tools = tools,
                },
                AIContextProviders = [skillsProvider],
                UseProvidedChatClientAsIs = true,
            });

        return new WindowsAxonSession
        {
            Agent = agent,
            Session = await agent.CreateSessionAsync(cancellationToken: cancellationToken),
            Selection = selection,
            Steps = steps,
            Calls = calls,
            Ledger = ledger,
            Policy = policy,
            Approvals = approvals,
            Tools = tools,
            Thinking = dependencies.Chat.Thinking,
        };
    }

    private float? Temperature => string.Equals(dependencies.Chat.Model, "auto", StringComparison.OrdinalIgnoreCase) ? null : 0.1f;

    /// <summary>The model pipeline shared by the main agent and the sub-agents.</summary>
    private IChatClient BuildChatClient(ToolSelectionState selection,
                                        StepEvents steps,
                                        ApprovalLedger ledger,
                                        bool scopeTools,
                                        string structuredFallbackPrompt)
    {
        var d = dependencies;
        var builder = d.Model.AsBuilder()
            .UseFunctionInvocation(configure: f =>
            {
                f.MaximumIterationsPerRequest = StepBudget.BaseLimit + StepBudget.ExtensionSteps + 10; // backstop
                f.MaximumConsecutiveErrorsPerRequest = GuardedAIFunction.MaxConsecutiveErrors;
                f.IncludeDetailedErrors = true;
                // Catalog tools log inside their guard, before results are trimmed. Include provider tools too.
                f.FunctionInvoker = (context, token) => d.Catalog.Find(context.Function.Name) is not null
                    ? context.Function.InvokeAsync(context.Arguments, token)
                    : ToolCallAudit.InvokeAsync(context, d.Audit, ledger, token);
            })
            .Use(inner => new ToolScopeChatClient(inner, selection, d.Skills, d.StepLimitPrompter, scopeTools));

        if (d.Chat.StepMode == StepMode.Structured)
        {
            builder.Use(inner => new ReActStepChatClient(inner,
                                                         d.Chat.ArgsSchema,
                                                         new TranscriptWriter(d.Chat.ContextWindow),
                                                         steps));
        }
        else
        {
            builder.Use(inner => new NativeFallbackChatClient(new ToolImageChatClient(inner),
                                                               new ReActStepChatClient(inner,
                                                                                       d.Chat.ArgsSchema,
                                                                                       new TranscriptWriter(d.Chat.ContextWindow),
                                                                                       steps),
                                                               structuredFallbackPrompt,
                                                               response => LogNativeFallback(d.Audit, ledger, response)));
        }

        builder.Use(inner => new ImageFallbackChatClient(inner, error => LogImageFallback(d.Audit, ledger, error)));

        return builder.Build();
    }

    private SubAgentInstance CreateSubAgent(SubAgentDefinition definition,
                                            SubAgentTrace trace,
                                            StepBudget budget,
                                            ApprovalLedger ledger)
    {
        var d = dependencies;
        var selection = new ToolSelectionState(d.Catalog, d.Chat.MaxActiveTools, budget) { AllToolsActive = true };
        var steps = new StepEvents();
        var calls = new CallTracker();
        var tools = d.Catalog.BuildAgentTools(entry => new GuardedAIFunction(entry,
                                                                             selection,
                                                                             calls,
                                                                             ledger,
                                                                             d.Audit,
                                                                             trace),
                                              definition.Includes);
        var agent = BuildChatClient(selection,
                                    steps,
                                    ledger,
                                    scopeTools: false,
                                    Prompts.SubAgent(definition, StepMode.Structured))
            .AsAIAgent(new ChatClientAgentOptions
            {
                Name = definition.Name,
                ChatOptions = new ChatOptions
                {
                    Instructions = Prompts.SubAgent(definition, d.Chat.StepMode),
                    Temperature = Temperature,
                    Tools = tools,
                },
                UseProvidedChatClientAsIs = true,
            });

        return new SubAgentInstance(agent, steps);
    }

    private static void LogImageFallback(IAuditLog audit, ApprovalLedger ledger, Exception error) =>
        audit.Write(new AuditEntry(DateTimeOffset.Now,
                                   "model_fallback",
                                   ledger.CurrentRequest,
                                   "",
                                   "{}",
                                   "None",
                                   null,
                                   null,
                                   Status: "no_images",
                                   Error: error.ToString()));

    private static void LogNativeFallback(IAuditLog audit, ApprovalLedger ledger, ChatResponse response)
    {
        var metadata = JsonSerializer.Serialize(new
        {
            response.ModelId,
            FinishReason = response.FinishReason?.Value
        });
        var reasoning = string.Join("\n", response.Messages.SelectMany(m => m.Contents)
            .OfType<TextReasoningContent>().Select(c => c.Text));
        audit.Write(new AuditEntry(DateTimeOffset.Now,
                                   "model_fallback",
                                   ledger.CurrentRequest,
                                   "",
                                   metadata,
                                   "None",
                                   null,
                                   null,
                                   Status: "structured",
                                   Result: reasoning,
                                   Error: "Native response contained reasoning but no answer or tool call."));
    }
}
