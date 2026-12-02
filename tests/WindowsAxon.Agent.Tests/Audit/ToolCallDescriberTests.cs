using WindowsAxon.Agent.Audit;
using WindowsAxon.Agent.Guard;

namespace WindowsAxon.Agent.Tests.Audit;

public class ToolCallDescriberTests
{
    [Theory]
    [InlineData("net_ping", """{"host":"10.0.0.1"}""", "10.0.0.1")]
    [InlineData("enable_tools", """{"group":"eventlog"}""", "eventlog")]
    [InlineData("system_get_info", "{}", "")]
    [InlineData("ui_snapshot", """{"windowId":"9613985e382e4753ad9a0260e435458a"}""", "")]
    [InlineData("fs_list_dir", """{"limit":50,"path":"C:\\temp"}""", "path: C:\\temp, limit: 50")]
    [InlineData("script_create", """{"language":"powershell","task":"Read WLAN\nevents"}""", "task: Read WLAN events, language: powershell")]
    [InlineData("paint_draw_free", """{"points":[[1,2]],"windowId":"4cfcb9fb5d7d4c31"}""", "")]
    [InlineData("broken", "not json", "")]
    [InlineData("web_search", """{"query":"deadbeefcafe"}""", "deadbeefcafe")]
    public void Describe_shows_readable_arguments(string tool, string arguments, string expected) =>
        Assert.Equal(expected, new ToolCallDescriber().Describe(tool, arguments));

    [Fact]
    public void Script_run_shows_what_the_created_script_does()
    {
        var describer = new ToolCallDescriber();
        describer.Remember(Completed("script_create",
                                     """{"language":"powershell","task":"list adapters"}""",
                                     """{"id":"ee4786ff81a943a6bf4190fcefa3dd35","summary":"Lists the Wi-Fi adapter settings"}"""));

        Assert.Equal("Lists the Wi-Fi adapter settings",
                     describer.Describe("script_run", """{"id":"ee4786ff81a943a6bf4190fcefa3dd35","elevated":false}"""));
        Assert.Equal("Lists the Wi-Fi adapter settings (as administrator)",
                     describer.Describe("script_run", """{"id":"ee4786ff81a943a6bf4190fcefa3dd35","elevated":true}"""));
        Assert.Equal("elevated: false", describer.Describe("script_run", """{"id":"0a1b2c3d4e5f60718293a4b5c6d7e8f9","elevated":false}"""));
    }

    [Fact]
    public void Long_text_is_cut_and_card_numbers_are_masked()
    {
        var describer = new ToolCallDescriber();

        var cut = describer.Describe("web_search", $$"""{"query":"{{new string('a', 300)}}"}""");
        var masked = describer.Describe("web_search", """{"query":"card 4111 1111 1111 1111"}""");

        Assert.Equal(ToolCallDescriber.MaxLength, cut.Length);
        Assert.EndsWith("…", cut);
        Assert.Contains(CardNumberMasker.Replacement, masked);
        Assert.DoesNotContain("4111 1111", masked);
    }

    private static AuditEntry Completed(string tool, string arguments, string result) =>
        new(DateTimeOffset.Now, "call", "request", tool, arguments, "Read", "not needed", true, Result: result);
}
