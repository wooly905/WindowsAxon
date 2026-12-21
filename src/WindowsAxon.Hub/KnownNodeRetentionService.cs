using WindowsAxon.Mesh;

namespace WindowsAxon.Hub;

internal sealed class KnownNodeRetentionService(MeshHubRouter router) : BackgroundService
{
    protected override async Task ExecuteAsync(CancellationToken stoppingToken)
    {
        using var timer = new PeriodicTimer(KnownNodeList.PruneInterval);

        do
        {
            await router.PruneKnownNodesAsync(stoppingToken);
        }
        while (await timer.WaitForNextTickAsync(stoppingToken));
    }
}
