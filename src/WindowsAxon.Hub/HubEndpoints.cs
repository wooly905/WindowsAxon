using System.Diagnostics.CodeAnalysis;
using System.Globalization;
using System.Reflection;
using System.Security.Cryptography;
using System.Text;
using Microsoft.AspNetCore.Http.Features;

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

        app.MapGet("/api/files", (HttpContext context) => ListFiles(context, configuredToken));
        app.MapGet("/api/files/{id}",
                   (HttpContext context, string id) => DownloadFile(context, configuredToken, id));
        app.MapPut("/api/files",
                   (HttpContext context, CancellationToken cancellationToken) =>
                       UploadFileAsync(context, configuredToken, cancellationToken));
        app.MapDelete("/api/files/{id}",
                      (HttpContext context, string id) => DeleteFile(context, configuredToken, id));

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

    private static bool TryGetFileStore(HttpContext context,
                                        string? configuredToken,
                                        [NotNullWhen(true)] out HubFileStore? store,
                                        [NotNullWhen(false)] out IResult? error)
    {
        store = null;
        error = null;

        // Without a token any client could read every stored file, so the file store needs one.
        if (string.IsNullOrWhiteSpace(configuredToken)
            || context.RequestServices.GetService<HubFileStore>() is not { } found)
        {
            error = Results.NotFound(new
            {
                error = "The file store is off on this hub. Set Hub:Token and keep Hub:Files:Enabled true.",
            });

            return false;
        }

        if (!IsAuthorized(context.Request.Headers.Authorization.ToString(), configuredToken))
        {
            error = Results.Unauthorized();

            return false;
        }

        store = found;

        return true;
    }

    private static IResult ListFiles(HttpContext context, string? configuredToken)
    {
        if (!TryGetFileStore(context, configuredToken, out var store, out var error))
        {
            return error;
        }

        var files = store.List();

        return Results.Ok(new { count = files.Count, files });
    }

    private static IResult DownloadFile(HttpContext context, string? configuredToken, string id)
    {
        if (!TryGetFileStore(context, configuredToken, out var store, out var error))
        {
            return error;
        }

        if (!store.TryGet(id, out var info, out var dataPath))
        {
            return Results.NotFound(new { error = $"No file with id '{id}'." });
        }

        var stream = new FileStream(dataPath,
                                    FileMode.Open,
                                    FileAccess.Read,
                                    FileShare.Read,
                                    1024 * 1024,
                                    useAsync: true);

        return Results.File(stream, "application/octet-stream", info.FileName, enableRangeProcessing: true);
    }

    private static IResult DeleteFile(HttpContext context, string? configuredToken, string id)
    {
        if (!TryGetFileStore(context, configuredToken, out var store, out var error))
        {
            return error;
        }

        try
        {
            return store.Delete(id, out var info)
                ? Results.Ok(info)
                : Results.NotFound(new { error = $"No file with id '{id}'." });
        }
        catch (HubFileInUseException ex)
        {
            return Results.Conflict(new { error = ex.Message });
        }
    }

    private static async Task<IResult> UploadFileAsync(HttpContext context,
                                                       string? configuredToken,
                                                       CancellationToken cancellationToken)
    {
        if (!TryGetFileStore(context, configuredToken, out var store, out var error))
        {
            return error;
        }

        var name = context.Request.Query["name"].ToString();

        if (string.IsNullOrWhiteSpace(name))
        {
            return Results.BadRequest(new { error = "name is required." });
        }

        if (context.Request.ContentLength is not { } length)
        {
            return Results.Json(new { error = "Content-Length is required." },
                                statusCode: StatusCodes.Status411LengthRequired);
        }

        // Files have no size limit, so lift the Kestrel default of 30 MB for this request.
        if (context.Features.Get<IHttpMaxRequestBodySizeFeature>() is { IsReadOnly: false } bodySize)
        {
            bodySize.MaxRequestBodySize = null;
        }

        var node = context.Request.Query["node"].ToString();
        var uploadedBy = string.IsNullOrWhiteSpace(node) ? "unknown" : node;

        try
        {
            var info = await store.SaveAsync(name, uploadedBy, length, context.Request.Body, cancellationToken);

            return Results.Created($"/api/files/{info.Id}", info);
        }
        catch (InvalidDataException ex)
        {
            return Results.BadRequest(new { error = ex.Message });
        }
        catch (IOException ex) when (!cancellationToken.IsCancellationRequested)
        {
            return Results.Json(new { error = ex.Message }, statusCode: StatusCodes.Status507InsufficientStorage);
        }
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

