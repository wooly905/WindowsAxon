using System.Text.Json;
using WindowsAxon.Agent.Audit;
using WindowsAxon.Agent.Steps;
using Microsoft.Agents.AI;
using Microsoft.Extensions.AI;

namespace WindowsAxon.Agent;

public sealed record RunResult(RunStatus Status, string Text, int Steps);

/// <summary>Runs one user message: new request or ask_user reply, approvals, Stop.</summary>
public sealed class AgentRunner(WindowsAxonSession session, IApprovalPrompter approvals, IAuditLog audit)
{
    private const int MaxReasonChars = 200;
    private const string InterruptedReason = "The request was stopped before this action finished.";
    private const string ContinueAfterEmptyResponse =
        "Your last response was empty. Continue the current request using the available tools if needed, "
        + "then give a non-empty answer. Do not repeat actions that already succeeded.";
    public const string ThinkingNotSupportedError =
        "This model does not support thinking mode. Turn off Thinking in Settings > LLM, then try again.";
    private const string EmptyResponseError =
        "The model returned an empty response twice. The request could not be completed. Try again or select a different model in Settings.";

    // Approval requests left in the session history by a run that was stopped or failed.
    // They are answered (denied) at the start of the next run, or the chat client rejects the history.
    private List<ToolApprovalRequestContent>? _unanswered;

    public bool AwaitingReply => session.Selection.AwaitingReply;

    private sealed record SavedState(JsonElement Session,
                                     bool AwaitingReply,
                                     string? CurrentRequest,
                                     List<AIContent>? Unanswered,
                                     SavedSelection? Selection = null);

    // The step budget and active tools of the current request. An ask_user reply continues them.
    private sealed record SavedSelection(int StepCount,
                                         bool ExtensionUsed,
                                         bool MustFinish,
                                         bool AppControlUsed,
                                         List<KeyValuePair<string, IReadOnlyList<string>>> Active,
                                         List<string> History);

    /// <summary>Saves the conversation so a new process can continue it with <see cref="RestoreAsync"/>.</summary>
    public async Task<JsonElement> SaveAsync(CancellationToken cancellationToken = default)
    {
        var state = new SavedState(await session.Agent.SerializeSessionAsync(session.Session,
                                                                             cancellationToken: cancellationToken),
                                   session.Selection.AwaitingReply,
                                   session.Ledger.CurrentRequest,
                                   _unanswered?.Cast<AIContent>().ToList(),
                                   new SavedSelection(session.Selection.Budget.StepCount,
                                                      session.Selection.Budget.ExtensionUsed,
                                                      session.Selection.Budget.MustFinish,
                                                      session.Selection.Budget.AppControlUsed,
                                                      [.. session.Selection.SaveActive()],
                                                      [.. session.Selection.ActivationHistory]));

        return JsonSerializer.SerializeToElement(state, AIJsonUtilities.DefaultOptions);
    }

    /// <summary>Continues a conversation saved by <see cref="SaveAsync"/>. Call it before the first run.</summary>
    public async Task RestoreAsync(JsonElement saved, CancellationToken cancellationToken = default)
    {
        var state = saved.Deserialize<SavedState>(AIJsonUtilities.DefaultOptions)
            ?? throw new JsonException("The saved conversation is empty.");
        session.Session = await session.Agent.DeserializeSessionAsync(state.Session, cancellationToken: cancellationToken);
        session.Selection.AwaitingReply = state.AwaitingReply;
        session.Ledger.CurrentRequest = state.CurrentRequest;
        _unanswered = state.Unanswered?.OfType<ToolApprovalRequestContent>().ToList();
        if (state.Selection is { } selection)
        {
            session.Selection.Budget.Restore(selection.StepCount,
                                             selection.ExtensionUsed,
                                             selection.MustFinish,
                                             selection.AppControlUsed);
            session.Selection.RestoreActive(selection.Active, selection.History);
        }
    }

    public async Task<RunResult> RunAsync(string text,
                                          bool forceNewRequest = false,
                                          CancellationToken cancellationToken = default)
    {
        var isReply = session.Selection.AwaitingReply && !forceNewRequest;
        if (!isReply)
        {
            session.Selection.StartRequest();
            session.Calls.Reset();
            session.Ledger.Reset();
            session.Ledger.CurrentRequest = text;
        }

        session.Selection.AwaitingReply = false;
        session.Approvals.Prompter = approvals;
        var messages = new List<ChatMessage>();
        if (_unanswered is { Count: > 0 } unanswered)
        {
            messages.Add(new ChatMessage(ChatRole.User,
                                         unanswered.Select(r => (AIContent)r.CreateResponse(false,
                                                                                            InterruptedReason))
                .ToList()));
        }

        messages.Add(isReply ? new ChatMessage(ChatRole.User, text) : TranscriptWriter.NewRequest(text));

        try
        {
            var response = await session.Agent.RunAsync(messages, session.Session, cancellationToken: cancellationToken);
            _unanswered = null;
            var retriedEmptyResponse = false;
            while (true)
            {
                response = await session.Approvals.ResolveAsync(session.Agent,
                                                                session.Session,
                                                                response,
                                                                requests => _unanswered = requests,
                                                                null,
                                                                cancellationToken);

                if (string.IsNullOrWhiteSpace(response.Text))
                {
                    audit.Write(new AuditEntry(DateTimeOffset.Now,
                                               "response",
                                               session.Ledger.CurrentRequest,
                                               "",
                                               "{}",
                                               "None",
                                               null,
                                               false,
                                               Status: "empty",
                                               Result: response.Text,
                                               Error: retriedEmptyResponse
                                                   ? EmptyResponseError : "Empty model answer; continuing the current request once."));
                    if (retriedEmptyResponse)
                    {
                        return new RunResult(RunStatus.Failed, EmptyResponseError, session.Selection.StepCount);
                    }

                    // Continue the existing session so tool results, approvals, and active groups are retained.
                    retriedEmptyResponse = true;
                    response = await session.Agent.RunAsync(new ChatMessage(ChatRole.User, ContinueAfterEmptyResponse),
                                                            session.Session,
                                                            cancellationToken: cancellationToken);
                    continue;
                }

                var asked = session.Steps.LastFinalAction == StepSchemaBuilder.AskUser;
                session.Selection.AwaitingReply = asked;
                return new RunResult(asked ? RunStatus.AskedUser : RunStatus.Answered,
                                     response.Text,
                                     session.Selection.StepCount);
            }
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            session.Ledger.Reset();
            return new RunResult(RunStatus.Cancelled, "Stopped.", session.Selection.StepCount);
        }
        catch (Exception ex) when (ex is not OperationCanceledException || !cancellationToken.IsCancellationRequested)
        {
            session.Ledger.Reset();
            // An OperationCanceledException without the caller's token is a model-side timeout.
            var reason = ex.Message.Length > MaxReasonChars ? ex.Message[..MaxReasonChars] : ex.Message;
            var summary = session.Thinking && IsThinkingRejected(ex)
                ? ThinkingNotSupportedError
                : "The model service is busy or not available.";
            return new RunResult(RunStatus.Failed, $"{summary} {reason}", session.Selection.StepCount);
        }
    }

    // A model without reasoning support rejects reasoning_effort with HTTP 400, and the error names reasoning or thinking.
    private static bool IsThinkingRejected(Exception ex)
    {
        for (Exception? e = ex; e is not null; e = e.InnerException)
        {
            if (e is System.ClientModel.ClientResultException { Status: 400 }
                && (e.Message.Contains("reasoning", StringComparison.OrdinalIgnoreCase)
                    || e.Message.Contains("thinking", StringComparison.OrdinalIgnoreCase)))
            {
                return true;
            }
        }

        return false;
    }
}
