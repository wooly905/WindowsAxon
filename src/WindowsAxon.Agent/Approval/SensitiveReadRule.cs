using Microsoft.Extensions.AI;

namespace WindowsAxon.Agent.Approval;

/// <summary>With a remote endpoint, reading files, pages, or windows sends the content out of the computer.</summary>
public sealed class SensitiveReadRule(bool endpointIsRemote, string endpointHost) : IApprovalRule
{
    private static readonly HashSet<string> Tools = [
        "fs_read_text",
        "fs_read_document_outline",
        "fs_search_document",
        "fs_read_document",
        "browser_read",
        "ui_read_text",
        "browser_snapshot",
        "browser_find",
        "ui_snapshot",
        "ui_screenshot",
        "terminal_read"
];

    public bool AppliesTo(string toolName) => Tools.Contains(toolName);

    internal bool RequiresDocumentApproval(string toolName) => endpointIsRemote && IsDocumentTool(toolName);

    public static bool IsDocumentTool(string toolName) => toolName is "fs_read_document_outline" or "fs_search_document" or "fs_read_document";

    public ApprovalDecision Decide(FunctionCallContent call) =>
        endpointIsRemote
        ? new ApprovalDecision(ApprovalOutcome.Ask, !IsDocumentTool(call.Name), $"The content will be sent to {endpointHost}.")
        : new ApprovalDecision(ApprovalOutcome.AutoApprove, false, null);
}
