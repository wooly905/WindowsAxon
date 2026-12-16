using System.Net;
using System.Runtime.InteropServices;
using System.Security.Cryptography;
using System.Text;
using WindowsAxon.App;
using WindowsAxon.App.Updates;
using WindowsAxon.Mesh.Updates;

namespace WindowsAxon.Agent.Tests.Updates;

public sealed class UpdateTests : IDisposable
{
    private readonly string _folder = Path.Combine(Path.GetTempPath(), $"windowsaxon-update-{Guid.NewGuid():N}");

    private static string ReleaseJson(string tag = "v0.1.7") => ReleaseJson(tag, UpdateChecker.AppExeName);

    private static string ReleaseJson(string tag, string? exeName, bool withSha = true)
    {
        var assets = new List<string>();
        if (exeName is not null)
        {
            assets.Add($$"""{"name":"{{exeName}}","browser_download_url":"https://example.com/{{exeName}}"}""");
            if (withSha)
            {
                assets.Add($$"""{"name":"{{exeName}}.sha256","browser_download_url":"https://example.com/{{exeName}}.sha256"}""");
            }
        }

        return $$"""
            {"tag_name":"{{tag}}","html_url":"https://github.com/wooly905/WindowsAxon/releases/tag/{{tag}}",
             "assets":[{{string.Join(",", assets)}}]}
            """;
    }

    private static ReleaseInfo Release(string version = "0.1.7") =>
        new(Version.Parse(version),
            new Uri("https://github.com/wooly905/WindowsAxon/releases"),
            "WindowsAxon.App.win-x64.exe",
            new Uri("https://example.com/WindowsAxon.App.win-x64.exe"),
            new Uri("https://example.com/WindowsAxon.App.win-x64.exe.sha256"));

    [Fact]
    public void Parse_reads_version_and_matching_assets()
    {
        var release = UpdateChecker.Parse(ReleaseJson());

        Assert.NotNull(release);
        Assert.Equal(new Version(0, 1, 7), release.Version);
        Assert.Equal(UpdateChecker.AppExeName, release.ExeName);
        Assert.Equal($"https://example.com/{UpdateChecker.AppExeName}.sha256", release.Sha256Url.AbsoluteUri);
    }

    [Fact]
    public void Parse_ignores_hub_exe_and_selects_matching_app_exe()
    {
        var json = """
            {"tag_name":"v0.1.7","html_url":"https://github.com/wooly905/WindowsAxon/releases/tag/v0.1.7",
             "assets":[
               {"name":"WindowsAxon.Hub.win-x64.exe","browser_download_url":"https://example.com/WindowsAxon.Hub.win-x64.exe"},
               {"name":"WindowsAxon.Hub.win-x64.exe.sha256","browser_download_url":"https://example.com/WindowsAxon.Hub.win-x64.exe.sha256"},
               {"name":"WindowsAxon.App.win-x64.exe","browser_download_url":"https://example.com/WindowsAxon.App.win-x64.exe"},
               {"name":"WindowsAxon.App.win-x64.exe.sha256","browser_download_url":"https://example.com/WindowsAxon.App.win-x64.exe.sha256"},
               {"name":"WindowsAxon.App.win-arm64.exe","browser_download_url":"https://example.com/WindowsAxon.App.win-arm64.exe"},
               {"name":"WindowsAxon.App.win-arm64.exe.sha256","browser_download_url":"https://example.com/WindowsAxon.App.win-arm64.exe.sha256"}
             ]}
            """;

        var release = UpdateChecker.Parse(json);

        Assert.NotNull(release);
        Assert.Equal(UpdateChecker.AppExeName, release.ExeName);
        Assert.Equal(UpdateChecker.AppX64ExeName, UpdateChecker.Parse(json, UpdateChecker.AppX64ExeName)!.ExeName);
        Assert.Equal(UpdateChecker.AppArm64ExeName, UpdateChecker.Parse(json, UpdateChecker.AppArm64ExeName)!.ExeName);
        Assert.Equal(UpdateChecker.HubExeName, UpdateChecker.Parse(json, UpdateChecker.HubExeName)!.ExeName);
        Assert.Equal($"https://example.com/{UpdateChecker.AppExeName}.sha256", release.Sha256Url.AbsoluteUri);
    }

    [Theory]
    [InlineData(Architecture.X64, UpdateChecker.AppX64ExeName)]
    [InlineData(Architecture.Arm64, UpdateChecker.AppArm64ExeName)]
    public void AppExeNameFor_selects_architecture_specific_asset(Architecture architecture, string expected) =>
        Assert.Equal(expected, UpdateChecker.AppExeNameFor(architecture));

    [Theory]
    [InlineData("not-a-version", "WindowsAxon.App.win-x64.exe", true)]
    [InlineData("v0.1.7", null, true)]
    [InlineData("v0.1.7", "WindowsAxon.App.win-x64.exe", false)]
    [InlineData("v0.1.7", "WindowsAxon-0.1.7.zip", true)]
    public void Parse_returns_null_without_a_valid_tag_or_both_assets(string tag, string? exeName, bool withSha) =>
        Assert.Null(UpdateChecker.Parse(ReleaseJson(tag, exeName, withSha)));

    [Theory]
    [InlineData("{")]
    [InlineData("[]")]
    [InlineData("""{"message":"API rate limit exceeded"}""")]
    public void Parse_returns_null_for_malformed_json(string json) => Assert.Null(UpdateChecker.Parse(json));

    [Fact]
    public void Parse_rejects_non_https_download_urls()
    {
        var json = ReleaseJson().Replace("https://example.com", "http://example.com");

        Assert.Null(UpdateChecker.Parse(json));
    }

    [Theory]
    [InlineData("0.1.6.0", null, true)]
    [InlineData("0.1.0.0", null, true)]
    [InlineData("0.1.7.0", null, false)]
    [InlineData("0.1.8.0", null, false)]
    [InlineData("0.1.6.0", "0.1.7", false)]
    [InlineData("0.1.6.0", "0.1.9", false)]
    [InlineData("0.1.6.0", "0.1.5", true)]
    [InlineData("0.1.6.0", "garbage", true)]
    public void ShouldPrompt_offers_only_newer_unskipped_versions(string current, string? skipped, bool expected) =>
        Assert.Equal(expected, UpdateChecker.ShouldPrompt(Version.Parse(current), Release("0.1.7"), skipped));

    [Fact]
    public async Task GetLatest_returns_the_release_from_the_github_api()
    {
        using var http = new HttpClient(new FakeHandler(request =>
        {
            Assert.Equal(UpdateChecker.LatestReleaseUri, request.RequestUri);
            Assert.Contains("WindowsAxon", request.Headers.UserAgent.ToString());
            return new HttpResponseMessage(HttpStatusCode.OK) { Content = new StringContent(ReleaseJson()) };
        }));

        var release = await new UpdateChecker(http).GetLatestAsync(TestContext.Current.CancellationToken);

        Assert.Equal(new Version(0, 1, 7), release?.Version);
    }

    [Fact]
    public async Task GetLatest_returns_null_on_http_error_or_network_failure()
    {
        using var notFound = new HttpClient(new FakeHandler(_ => new HttpResponseMessage(HttpStatusCode.Forbidden)));
        using var offline = new HttpClient(new FakeHandler(_ => throw new HttpRequestException("offline")));

        Assert.Null(await new UpdateChecker(notFound).GetLatestAsync(TestContext.Current.CancellationToken));
        Assert.Null(await new UpdateChecker(offline).GetLatestAsync(TestContext.Current.CancellationToken));
    }

    [Fact]
    public void UpdateState_round_trips_the_skipped_version()
    {
        var state = new UpdateState(Path.Combine(_folder, "update.json"));

        Assert.Null(state.LoadSkippedVersion());
        state.SaveSkippedVersion(new Version(0, 1, 7));

        Assert.Equal("0.1.7", new UpdateState(Path.Combine(_folder, "update.json")).LoadSkippedVersion());
    }

    [Fact]
    public void UpdateState_ignores_a_corrupt_file()
    {
        Directory.CreateDirectory(_folder);
        var path = Path.Combine(_folder, "update.json");
        File.WriteAllText(path, "{not json");

        Assert.Null(new UpdateState(path).LoadSkippedVersion());
    }

    [Fact]
    public void UpdateState_auto_update_is_on_by_default_and_keeps_the_skipped_version()
    {
        var path = Path.Combine(_folder, "update.json");
        var state = new UpdateState(path);
        Assert.True(state.LoadAutoUpdate());

        state.SaveSkippedVersion(new Version(0, 1, 7));
        state.SaveAutoUpdate(false);

        var reloaded = new UpdateState(path);
        Assert.False(reloaded.LoadAutoUpdate());
        Assert.Equal("0.1.7", reloaded.LoadSkippedVersion());
        reloaded.SaveSkippedVersion(new Version(0, 1, 8));
        Assert.False(reloaded.LoadAutoUpdate());
    }

    [Fact]
    public void UpdateState_reads_an_old_file_without_auto_update_as_on()
    {
        Directory.CreateDirectory(_folder);
        var path = Path.Combine(_folder, "update.json");
        File.WriteAllText(path, """{"SkippedVersion":"0.1.7"}""");

        Assert.True(new UpdateState(path).LoadAutoUpdate());
    }

    [Fact]
    public void ChatSnapshotFile_round_trips_once_and_then_is_gone()
    {
        var file = new ChatSnapshotFile(Path.Combine(_folder, "restore-chat.json"));
        var time = new DateTimeOffset(2026, 12, 1, 9, 30, 0, TimeSpan.Zero);
        var agent = System.Text.Json.JsonDocument.Parse("""{"session":{"x":1}}""").RootElement;
        file.Save(new ChatSnapshot("PC-2",
                                   "draft",
                                   true,
                                   [
                                       new ChatSnapshotConversation(null, "local-id", 0, time, [new ChatSnapshotMessage("You", "hi", MessageKind.Message, time)]),
                                       new ChatSnapshotConversation("PC-2", "peer-id", 2, null, [new ChatSnapshotMessage("", "Today", MessageKind.Divider, null)]),
                                   ],
                                   agent,
                                   new Dictionary<string, System.Text.Json.JsonElement> { ["PC-3\0conv"] = agent }));

        var restored = file.Take();

        Assert.NotNull(restored);
        Assert.Equal("PC-2", restored.ActivePeer);
        Assert.Equal("draft", restored.Input);
        Assert.True(restored.LocalAwaitingReply);
        Assert.Equal(new ChatSnapshotMessage("You", "hi", MessageKind.Message, time), restored.Conversations[0].Messages.Single());
        Assert.Equal(MessageKind.Divider, restored.Conversations[1].Messages.Single().Kind);
        Assert.Equal(1, restored.LocalAgent!.Value.GetProperty("session").GetProperty("x").GetInt32());
        Assert.Equal(1, restored.RemoteAgents!["PC-3\0conv"].GetProperty("session").GetProperty("x").GetInt32());
        Assert.Null(file.Take());
    }

    [Fact]
    public void ChatSnapshotFile_deletes_only_a_stale_file()
    {
        var path = Path.Combine(_folder, "restore-chat.json");
        var file = new ChatSnapshotFile(path);
        file.Save(new ChatSnapshot(null, "", false, [], null));

        file.DeleteIfOlderThan(TimeSpan.FromDays(1));
        Assert.True(File.Exists(path));

        File.SetLastWriteTimeUtc(path, DateTime.UtcNow.AddDays(-2));
        file.DeleteIfOlderThan(TimeSpan.FromDays(1));
        Assert.False(File.Exists(path));
    }

    [Fact]
    public void ParseSha256_reads_the_hash_from_a_checksum_line()
    {
        var hash = new string('A', 64);

        Assert.Equal(new string('a', 64), UpdateInstaller.ParseSha256($"{hash}  WindowsAxon.App.win-x64.exe\r\n"));
        Assert.Throws<InvalidDataException>(() => UpdateInstaller.ParseSha256("not-a-hash file.exe"));
    }

    [Fact]
    public async Task Download_keeps_a_file_whose_hash_matches()
    {
        var payload = Encoding.UTF8.GetBytes("new exe");
        using var http = DownloadClient(payload, Convert.ToHexStringLower(SHA256.HashData(payload)));

        var path = await new UpdateInstaller(http).DownloadAsync(Release(), _folder, TestContext.Current.CancellationToken);

        Assert.Equal(payload, await File.ReadAllBytesAsync(path, TestContext.Current.CancellationToken));
    }

    [Fact]
    public async Task Download_rejects_and_deletes_a_file_whose_hash_does_not_match()
    {
        using var http = DownloadClient(Encoding.UTF8.GetBytes("tampered"), new string('0', 64));

        await Assert.ThrowsAsync<InvalidDataException>(() =>
            new UpdateInstaller(http).DownloadAsync(Release(), _folder, TestContext.Current.CancellationToken));

        Assert.Empty(Directory.GetFiles(_folder));
    }

    [Fact]
    public void Replace_swaps_the_executable_and_keeps_the_old_one_for_cleanup()
    {
        Directory.CreateDirectory(_folder);
        var current = Path.Combine(_folder, "WindowsAxon.exe");
        var downloaded = Path.Combine(_folder, "download.exe");
        File.WriteAllText(current, "old");
        File.WriteAllText(downloaded, "new");

        UpdateInstaller.Replace(current, downloaded);

        Assert.Equal("new", File.ReadAllText(current));
        Assert.Equal("old", File.ReadAllText($"{current}.old"));
        Assert.False(File.Exists(downloaded));
        Assert.False(File.Exists($"{current}.new"));

        UpdateInstaller.CleanupOld(current);
        Assert.False(File.Exists($"{current}.old"));
    }

    [Fact]
    public void Install_launches_the_new_executable()
    {
        var (current, downloaded) = CreateExecutables();
        string? launched = null;

        UpdateInstaller.Install(current, downloaded, path => launched = path);

        Assert.Equal(current, launched);
        Assert.Equal("new", File.ReadAllText(current));
    }

    [Fact]
    public void Install_restores_the_original_executable_when_launch_fails()
    {
        var (current, downloaded) = CreateExecutables();

        Assert.Throws<InvalidOperationException>(() =>
            UpdateInstaller.Install(current, downloaded, _ => throw new InvalidOperationException("launch failed")));

        Assert.Equal("old", File.ReadAllText(current));
        Assert.False(File.Exists($"{current}.old"));
        Assert.False(File.Exists($"{current}.new"));
    }

    private (string Current, string Downloaded) CreateExecutables()
    {
        Directory.CreateDirectory(_folder);
        var current = Path.Combine(_folder, "WindowsAxon.exe");
        var downloaded = Path.Combine(_folder, "download.exe");
        File.WriteAllText(current, "old");
        File.WriteAllText(downloaded, "new");
        return (current, downloaded);
    }

    [Fact]
    public void IsSingleFile_is_false_beside_the_hub_dll()
    {
        Directory.CreateDirectory(_folder);
        var exe = Path.Combine(_folder, "WindowsAxon.Hub.exe");

        Assert.True(UpdateInstaller.IsSingleFile(exe));
        File.WriteAllText(Path.Combine(_folder, "WindowsAxon.Hub.dll"), "");
        Assert.False(UpdateInstaller.IsSingleFile(exe));
    }

    [Fact]
    public void Hub_turns_auto_update_off_under_a_service_wrapper_only()
    {
        const bool exe = true;
        (string, string)? wrapper = ("nssm.exe", "WindowsAxonHub");

        Assert.Equal(WindowsAxon.Hub.HubUpdateService.StatusDisabledByWrapper,
                     WindowsAxon.Hub.HubUpdateService.Decide(true, exe, false, () => wrapper).Status);
        Assert.Contains("nssm.exe", WindowsAxon.Hub.HubUpdateService.Decide(true, exe, false, () => wrapper).Reason);
        Assert.Equal(WindowsAxon.Hub.HubUpdateService.StatusOn,
                     WindowsAxon.Hub.HubUpdateService.Decide(true, exe, true, () => wrapper).Status);
        Assert.Equal(WindowsAxon.Hub.HubUpdateService.StatusOn,
                     WindowsAxon.Hub.HubUpdateService.Decide(true, exe, false, () => null).Status);
        Assert.Equal(WindowsAxon.Hub.HubUpdateService.StatusOff,
                     WindowsAxon.Hub.HubUpdateService.Decide(false, exe, false, () => wrapper).Status);
        Assert.Equal(WindowsAxon.Hub.HubUpdateService.StatusOff,
                     WindowsAxon.Hub.HubUpdateService.Decide(true, false, false, () => null).Status);
    }

    [Fact]
    public void IsAppHostFor_rejects_the_shared_dotnet_host()
    {
        // The test host is testhost.exe, the apphost of testhost.dll.
        var testHost = Environment.ProcessPath!;

        Assert.Equal(Path.GetFileNameWithoutExtension(testHost) == "testhost",
                     UpdateInstaller.IsAppHostFor(testHost, "testhost"));
        Assert.False(UpdateInstaller.IsAppHostFor(testHost, "WindowsAxon.Hub"));
    }

    [Theory]
    [InlineData("\"WindowsAxon.Hub.exe\",\"1234\",\"WindowsAxonHub\"\r\n", "WindowsAxonHub")]
    [InlineData("\"WindowsAxon.Hub.exe\",\"1234\",\"N/A\"", null)]
    [InlineData("INFO: No tasks are running which match the specified criteria.", null)]
    public void Hub_reads_its_service_name_from_tasklist(string output, string? expected) =>
        Assert.Equal(expected, WindowsAxon.Hub.HubUpdateService.ParseServiceName(output));

    [Fact]
    public void IsSingleFile_is_false_beside_the_app_dll()
    {
        Directory.CreateDirectory(_folder);
        var exe = Path.Combine(_folder, "WindowsAxon.App.exe");

        Assert.True(UpdateInstaller.IsSingleFile(exe));
        File.WriteAllText(Path.Combine(_folder, "WindowsAxon.App.dll"), "");
        Assert.False(UpdateInstaller.IsSingleFile(exe));
    }

    private static HttpClient DownloadClient(byte[] payload, string hash) =>
        new(new FakeHandler(request => new HttpResponseMessage(HttpStatusCode.OK)
        {
            Content = request.RequestUri!.AbsolutePath.EndsWith(".sha256", StringComparison.Ordinal)
                ? new StringContent($"{hash}  WindowsAxon.App.win-x64.exe\n")
                : new ByteArrayContent(payload),
        }));

    public void Dispose()
    {
        if (Directory.Exists(_folder))
        {
            Directory.Delete(_folder, recursive: true);
        }
    }

    private sealed class FakeHandler(Func<HttpRequestMessage, HttpResponseMessage> respond) : HttpMessageHandler
    {
        protected override Task<HttpResponseMessage> SendAsync(HttpRequestMessage request,
                                                               CancellationToken cancellationToken) =>
            Task.FromResult(respond(request));
    }
}
