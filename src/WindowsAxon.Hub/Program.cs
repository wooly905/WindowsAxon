using Microsoft.Extensions.Hosting.WindowsServices;
using WindowsAxon.Hub;
using WindowsAxon.Mesh;

// A Windows service starts in System32, so read appsettings.json from the executable folder.
var builder = WebApplication.CreateBuilder(new WebApplicationOptions
{
    Args = args,
    ContentRootPath = WindowsServiceHelpers.IsWindowsService() ? AppContext.BaseDirectory : null,
});
builder.Services.AddWindowsService(options => options.ServiceName = "WindowsAxon.Hub");
if (string.IsNullOrWhiteSpace(builder.Configuration[WebHostDefaults.ServerUrlsKey]))
{
    builder.WebHost.UseUrls("http://0.0.0.0:5250", "http://0.0.0.0:80");
}

var knownNodesPath = builder.Configuration["Hub:KnownNodesPath"];

if (string.IsNullOrWhiteSpace(knownNodesPath))
{
    knownNodesPath = Path.Combine(AppContext.BaseDirectory, "known-nodes.json");
}

builder.Services.AddSingleton(sp =>
{
    var logger = sp.GetRequiredService<ILogger<KnownNodeList>>();

    return new KnownNodeList(knownNodesPath, message => logger.LogWarning("{Message}", message));
});
builder.Services.AddSingleton<MeshHubRouter>();
builder.Services.AddSingleton<HubUpdateService>();
builder.Services.AddHostedService(sp => sp.GetRequiredService<HubUpdateService>());

var app = builder.Build();
var configuredToken = app.Configuration["Hub:Token"];
if (string.IsNullOrWhiteSpace(configuredToken))
{
    configuredToken = Environment.GetEnvironmentVariable("WINDOWSAXON_HUB_TOKEN");
}

if (string.IsNullOrWhiteSpace(configuredToken))
{
    app.Logger.LogWarning("Hub:Token / WINDOWSAXON_HUB_TOKEN is not set. Accepting unauthenticated WebSocket connections.");
}

var uiPortSection = app.Configuration.GetSection("Hub:UiPort");
int? uiPort = uiPortSection.Exists() ? uiPortSection.Get<int?>() : 80;
HubEndpoints.Map(app, configuredToken, () => uiPort);

app.Run();

if (HubUpdateService.RestartRequested)
{
    HubUpdateService.Restart(args);
}

