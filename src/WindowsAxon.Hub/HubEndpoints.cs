using System.Globalization;
using System.Reflection;
using System.Security.Cryptography;
using System.Text;

namespace WindowsAxon.Hub;

internal static class HubEndpoints
{
    private const string IndexResourceName = "WindowsAxon.Hub.wwwroot.index.html";
    private static readonly Lazy<string> IndexHtml = new(LoadIndexHtml);

    // ProductVersion of the hub; build metadata such as "+<commit>" is dropped.
    internal static string ProductVersion { get; } =
        (typeof(HubEndpoints).Assembly.GetCustomAttribute<AssemblyInformationalVersionAttribute>()?.InformationalVersion
            ?? typeof(HubEndpoints).Assembly.GetName().Version?.ToString()
            ?? "0.0.0").Split('+')[0];

    public static void Map(WebApplication app, string? configuredToken, Func<int?> getUiPort)
    {
        app.MapWhen(
            context => getUiPort() is { } uiPort && context.Connection.LocalPort == uiPort,
            uiApp =>
            {
                // Clear any endpoint matched by WebApplication's implicit top-level UseRouting()
                // so hub-port routes (/ws, /health, /version) cannot leak onto the UI port.
                uiApp.Use((context, next) =>
                {
                    context.SetEndpoint(null);
                    return next(context);
                });
                uiApp.UseRouting();
                uiApp.UseEndpoints(endpoints =>
                {
                    endpoints.MapGet("/", () => Results.Content(IndexHtml.Value, "text/html; charset=utf-8"));
                    endpoints.MapGet("/api/nodes", (MeshHubRouter router, HubUpdateService updates) => Results.Ok(new
                    {
                        serverTimeUtc = DateTimeOffset.UtcNow,
                        autoUpdate = new { status = updates.Status, reason = updates.Reason },
                        count = router.OnlinePeerInfos.Count,
                        nodes = router.OnlinePeerInfos.Select(p => new
                        {
                            name = p.DisplayName,
                            onlineSinceUtc = p.OnlineSinceUtc,
                            osDescription = p.Capabilities.OsDescription,
                        }),
                    }));
                    endpoints.MapGet("/api/logs", (HttpContext context) => GetLogs(context, configuredToken));
                });
            });

        app.UseWebSockets(new WebSocketOptions { KeepAliveInterval = TimeSpan.FromSeconds(20) });

        app.MapGet("/health", (MeshHubRouter router, HubUpdateService updates) => Results.Ok(new
        {
            status = "ok",
            onlineNodes = router.OnlineNodes,
            autoUpdate = new { status = updates.Status, reason = updates.Reason },
        }));

        app.MapGet("/version", () => Results.Ok(new { version = ProductVersion }));

        app.Map("/ws", async (HttpContext context, MeshHubRouter router) =>
        {
            if (!context.WebSockets.IsWebSocketRequest)
            {
                context.Response.StatusCode = StatusCodes.Status400BadRequest;
                return;
            }

            if (!IsAuthorized(context.Request.Headers.Authorization.ToString(), configuredToken))
            {
                context.Response.StatusCode = StatusCodes.Status401Unauthorized;
                return;
            }

            using var socket = await context.WebSockets.AcceptWebSocketAsync();
            await router.HandleConnectionAsync(socket, context.RequestAborted);
        });
    }

    internal static bool IsAuthorized(string? authorizationHeader, string? expectedToken)
    {
        if (string.IsNullOrWhiteSpace(expectedToken))
        {
            return true;
        }

        const string prefix = "Bearer ";
        if (string.IsNullOrEmpty(authorizationHeader) || !authorizationHeader.StartsWith(prefix, StringComparison.OrdinalIgnoreCase))
        {
            return false;
        }

        var actualBytes = Encoding.UTF8.GetBytes(authorizationHeader[prefix.Length..].Trim());
        var expectedBytes = Encoding.UTF8.GetBytes(expectedToken.Trim());
        return CryptographicOperations.FixedTimeEquals(actualBytes, expectedBytes);
    }

    private static IResult GetLogs(HttpContext context, string? configuredToken)
    {
        // Node logs hold chat text, so they need the hub token even though the node list does not.
        if (!IsAuthorized(context.Request.Headers.Authorization.ToString(), configuredToken))
        {
            return Results.Unauthorized();
        }

        if (context.RequestServices.GetService<HubLogStore>() is not { } store)
        {
            return Results.NotFound(new { error = "Central logging is disabled on this hub." });
        }

        var query = context.Request.Query;

        if (!TryParseTime(query["from"], out var from) || !TryParseTime(query["to"], out var to))
        {
            return Results.BadRequest(new { error = "from and to must be ISO 8601 date-times." });
        }

        var limit = int.TryParse(query["limit"], out var parsedLimit) ? parsedLimit : HubLogQuery.DefaultLimit;
        var records = store.Query(new HubLogQuery(query["node"],
                                                  query["kind"],
                                                  query["level"],
                                                  query["q"],
                                                  from,
                                                  to,
                                                  limit));

        return Results.Ok(new { nodes = store.Nodes(), count = records.Count, records });
    }

    private static bool TryParseTime(string? text, out DateTimeOffset? value)
    {
        value = null;

        if (string.IsNullOrWhiteSpace(text))
        {
            return true;
        }

        if (!DateTimeOffset.TryParse(text,
                                     CultureInfo.InvariantCulture,
                                     DateTimeStyles.AssumeUniversal,
                                     out var parsed))
        {
            return false;
        }

        value = parsed;

        return true;
    }

    private static string LoadIndexHtml()
    {
        using var stream = Assembly.GetExecutingAssembly().GetManifestResourceStream(IndexResourceName)
            ?? throw new InvalidOperationException($"Embedded resource '{IndexResourceName}' not found.");
        using var reader = new StreamReader(stream, Encoding.UTF8);
        return reader.ReadToEnd();
    }
}

