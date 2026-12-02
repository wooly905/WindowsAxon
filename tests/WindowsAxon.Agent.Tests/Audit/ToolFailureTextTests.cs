using WindowsAxon.Agent.Audit;
using WindowsAxon.App;

namespace WindowsAxon.Agent.Tests.Audit;

public class ToolFailureTextTests
{
    [Theory]
    [InlineData("call", false, "failed", "Error: Not enough disk space in 'E:\\': 10 bytes needed, 5 bytes free.\r\n   at Stack", "Not enough disk space in 'E:\\': 10 bytes needed, 5 bytes free.")]
    [InlineData("call", false, "timed_out", "Error: the tool did not finish in 30 seconds.", "the tool did not finish in 30 seconds.")]
    [InlineData("call", false, "cancelled", null, null)]
    [InlineData("call", true, "succeeded", "ok", null)]
    [InlineData("call_start", null, "started", null, null)]
    public void FailureText_returns_first_error_line_only_for_failed_calls(string kind,
                                                                           bool? success,
                                                                           string status,
                                                                           string? result,
                                                                           string? expected)
    {
        var entry = new AuditEntry(DateTimeOffset.Now, kind, null, "mesh_send_file", "{}", "Change", null, success,
                                   Status: status, Result: result);

        Assert.Equal(expected, DesktopChatService.ToolStartAuditLog.FailureText(entry));
    }
}
