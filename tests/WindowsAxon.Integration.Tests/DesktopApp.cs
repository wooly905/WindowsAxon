using System.Diagnostics;
using System.IO;
using System.Net;
using System.Net.Sockets;
using System.Reflection;
using System.Runtime.InteropServices;
using System.Text.Json;
using System.Windows.Automation;

namespace WindowsAxon.Integration.Tests;

internal static class DesktopApp
{
    internal sealed record ToolCall(string Name, Func<object> Args, Action<string> Verify)
    {
        public ToolCall(string name, object args, Action<string> verify) : this(name, () => args, verify)
        {
        }
    }

    public static async Task RunAsync(string prompt,
                                      IReadOnlyList<ToolCall> scenario,
                                      CancellationToken cancellationToken)
    {
        using var deadline = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken);
        deadline.CancelAfter(TimeSpan.FromMinutes(2));
        var token = deadline.Token;
        using var listener = new HttpListener();
        var port = FindLoopbackPort();
        listener.Prefixes.Add($"http://localhost:{port}/");
        listener.Start();
        using var temporary = new TestDirectory();
        var settings = Path.Combine(temporary.Path, "settings.json");
        await File.WriteAllTextAsync(settings, Settings(port), token);

        var instance = $"ScheduleTests-{Guid.NewGuid():N}"[..26];
        var instances = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                                     "WindowsAxon", "instances");
        var instanceDirectory = Path.Combine(instances, instance);
        Assert.False(Directory.Exists(instanceDirectory));
        var app = new ProcessStartInfo(FindApp()) { UseShellExecute = false };
        app.ArgumentList.Add("--instance");
        app.ArgumentList.Add(instance);
        app.ArgumentList.Add("--config");
        app.ArgumentList.Add(settings);
        const string answer = "Scheduled task integration scenario passed.";
        var calls = new[]
        {
            new ToolCall("enable_tools", new { group = "schedule_tasks" },
                         observation => Assert.Contains("Enabled: schedule_tasks", observation))
        }.Concat(scenario).ToArray();
        var model = ServeAsync(listener, prompt, calls, answer, token);

        try
        {
            using var process = Process.Start(app) ?? throw new InvalidOperationException("Could not start WindowsAxon.App.");

            try
            {
                var window = await WaitForAsync(() => FindWindow(process), "App window", model, token);
                var input = await WaitForAsync(() => FindEnabled(window, "Command text"), "command box", model, token);
                ((ValuePattern)input.GetCurrentPattern(ValuePattern.Pattern)).SetValue(prompt);
                var send = await WaitForAsync(() => FindEnabled(window, "Send"), "Send button", model, token);
                ((InvokePattern)send.GetCurrentPattern(InvokePattern.Pattern)).Invoke();

                while (!model.IsCompleted)
                {
                    Assert.True(FindEnabled(window, "Allow") is null,
                                "WindowsAxon.App showed an approval prompt in Allow all actions mode.");
                    await Task.Delay(100, token);
                }

                await model.WaitAsync(token);
                var chat = await WaitForAsync(() => FindChatEntry(instanceDirectory, prompt), "the final chat response", model, token);
                Assert.Equal("answered", chat.Status);
                Assert.Contains(answer, chat.Response);
                Assert.All(scenario, call => Assert.Contains(call.Name, chat.Tools));
            }
            finally
            {
                if (!process.HasExited)
                {
                    if (!process.CloseMainWindow() || !process.WaitForExit(5000))
                    {
                        process.Kill();
                        process.WaitForExit();
                    }
                }
            }
        }
        finally
        {
            deadline.Cancel();
            listener.Close();
            TestDirectory.RemoveChild(instances, instance);
        }
    }

    private static async Task ServeAsync(HttpListener listener,
                                         string prompt,
                                         IReadOnlyList<ToolCall> calls,
                                         string answer,
                                         CancellationToken token)
    {
        for (var index = 0; index <= calls.Count; index++)
        {
            var context = await listener.GetContextAsync().WaitAsync(token);

            try
            {
                Assert.Equal("/v1/chat/completions", context.Request.Url?.AbsolutePath);
                using var request = await JsonDocument.ParseAsync(context.Request.InputStream, cancellationToken: token);
                var messages = request.RootElement.GetProperty("messages").EnumerateArray().ToArray();

                if (index == 0)
                {
                    Assert.Contains(messages, message => MessageText(message) == prompt);
                }
                else
                {
                    var previous = calls[index - 1];
                    var prefix = $"<observation tool=\"{previous.Name}\"";
                    var observation = messages.Select(MessageText)
                        .LastOrDefault(text => text.StartsWith(prefix, StringComparison.Ordinal));
                    Assert.True(observation is not null, $"No tool result was received for {previous.Name}.");
                    previous.Verify(observation[(observation.IndexOf('>') + 1)..^"</observation>".Length]);
                }

                if (index < calls.Count)
                {
                    var tool = calls[index];
                    Assert.Contains(messages, message =>
                        message.GetProperty("role").GetString() == "system"
                        && MessageText(message).Contains($"- {tool.Name}(", StringComparison.Ordinal));
                    await ReplyAsync(context.Response, new { thought = "Run integration check.", action = tool.Name, args = tool.Args() }, token);
                }
                else
                {
                    await ReplyAsync(context.Response, new { thought = "Checks passed.", action = "final_answer", answer }, token);
                }
            }
            catch
            {
                context.Response.StatusCode = 400;
                throw;
            }
            finally
            {
                context.Response.Close();
            }
        }
    }

    private static string MessageText(JsonElement message) => message.GetProperty("content").GetString() ?? "";

    private static Task ReplyAsync(HttpListenerResponse response, object step, CancellationToken token)
    {
        var body = JsonSerializer.SerializeToUtf8Bytes(new
        {
            id = "chatcmpl-schedule-tests",
            @object = "chat.completion",
            created = 1,
            model = "schedule-tests",
            choices = new[]
            {
                new
                {
                    index = 0,
                    finish_reason = "stop",
                    message = new { role = "assistant", content = JsonSerializer.Serialize(step) }
                }
            }
        });
        response.ContentType = "application/json";
        response.ContentLength64 = body.Length;

        return response.OutputStream.WriteAsync(body, 0, body.Length, token);
    }

    private static async Task<T> WaitForAsync<T>(Func<T?> find, string description, Task model, CancellationToken token)
        where T : class
    {
        var timeout = Stopwatch.StartNew();

        while (timeout.Elapsed < TimeSpan.FromSeconds(15))
        {
            if (model.IsFaulted)
            {
                await model;
            }

            if (find() is { } element)
            {
                return element;
            }

            await Task.Delay(100, token);
        }

        throw new TimeoutException($"Timed out waiting for {description} in WindowsAxon.App.");
    }

    private static AutomationElement? FindWindow(Process process)
    {
        process.Refresh();
        Assert.False(process.HasExited, "WindowsAxon.App exited before the UI test could run.");

        return process.MainWindowHandle == 0 ? null : AutomationElement.FromHandle(process.MainWindowHandle);
    }

    private static AutomationElement? FindEnabled(AutomationElement window, string name) =>
        window.FindFirst(TreeScope.Descendants, new AndCondition(new PropertyCondition(AutomationElement.NameProperty, name),
                                                                 new PropertyCondition(AutomationElement.IsEnabledProperty, true)));

    private static ChatEntry? FindChatEntry(string instanceDirectory, string prompt)
    {
        var logs = Path.Combine(instanceDirectory, "logs");

        if (!Directory.Exists(logs))
        {
            return null;
        }

        foreach (var path in Directory.EnumerateFiles(logs, "chat-*.jsonl"))
        {
            try
            {
                using var file = new FileStream(path, FileMode.Open, FileAccess.Read, FileShare.ReadWrite);
                using var reader = new StreamReader(file);

                while (reader.ReadLine() is { Length: > 0 } line)
                {
                    using var document = JsonDocument.Parse(line);
                    var item = document.RootElement;

                    if (item.GetProperty("prompt").GetString() == prompt)
                    {
                        return new(item.GetProperty("response").GetString()!, item.GetProperty("status").GetString()!,
                                   item.GetProperty("tools").EnumerateArray().Select(tool => tool.GetString()!).ToArray());
                    }
                }
            }
            catch (JsonException)
            {
                // The App may still be appending the chat entry.
            }
        }

        return null;
    }

    private sealed record ChatEntry(string Response, string Status, string[] Tools);

    private static int FindLoopbackPort()
    {
        using var server = new TcpListener(IPAddress.Loopback, 0);
        server.Start();

        return ((IPEndPoint)server.LocalEndpoint).Port;
    }

    private static string FindApp()
    {
        var root = new DirectoryInfo(AppContext.BaseDirectory);

        while (root is not null && !File.Exists(Path.Combine(root.FullName, "WindowsAxon.slnx")))
        {
            root = root.Parent;
        }

        var configuration = typeof(DesktopApp).Assembly.GetCustomAttribute<AssemblyConfigurationAttribute>()!.Configuration;
        var architecture = RuntimeInformation.OSArchitecture == Architecture.Arm64 ? "win-arm64" : "win-x64";
        var path = Path.Combine(root?.FullName ?? throw new InvalidOperationException("WindowsAxon.slnx was not found."),
                                "src", "WindowsAxon.App", "bin", configuration, "net10.0-windows10.0.26100.0",
                                architecture, "WindowsAxon.App.exe");
        Assert.True(File.Exists(path), $"Build WindowsAxon.App first. Expected: {path}");

        return path;
    }

    private static string Settings(int port) => $$"""
        {
          "Models": {
            "Endpoints": { "local": { "Api": "ChatCompletions", "BaseUrl": "http://localhost:{{port}}/v1" } },
            "Chat": {
              "Endpoint": "local", "Model": "schedule-tests", "StepMode": "Structured",
              "ToolSelection": "Groups", "ApprovalLevel": "All", "Thinking": false,
              "ReasoningEffortWhenThinkingOff": null, "McpServers": []
            }
          }
        }
        """;
}

internal sealed class TestDirectory : IDisposable
{
    private readonly DirectoryInfo _directory = Directory.CreateTempSubdirectory("WindowsAxon-ScheduleTests-");

    public string Path => _directory.FullName;

    public void Dispose() => RemoveChild(_directory.Parent!.FullName, _directory.Name);

    internal static void RemoveChild(string parent, string name)
    {
        var root = System.IO.Path.GetFullPath(parent);
        var path = System.IO.Path.GetFullPath(System.IO.Path.Combine(root, name));

        if (!string.Equals(System.IO.Path.GetDirectoryName(path), root, StringComparison.OrdinalIgnoreCase))
        {
            throw new IOException($"Refusing to remove a directory outside the test folder: {path}");
        }

        if (Directory.Exists(path))
        {
            Directory.Delete(path, recursive: true);
        }
    }
}
