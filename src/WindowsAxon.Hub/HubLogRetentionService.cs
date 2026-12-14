namespace WindowsAxon.Hub;

/// <summary>Deletes node log files older than the retention period once per hour.</summary>
public sealed class HubLogRetentionService(HubLogStore store,
                                           ILogger<HubLogRetentionService> logger) : BackgroundService
{
    private static readonly TimeSpan Interval = TimeSpan.FromHours(1);

    protected override async Task ExecuteAsync(CancellationToken stoppingToken)
    {
        using var timer = new PeriodicTimer(Interval);

        do
        {
            try
            {
                var deleted = store.DeleteExpired(DateTimeOffset.UtcNow);

                if (deleted > 0)
                {
                    logger.LogInformation("Deleted {Count} node log files older than {Days} days.",
                                          deleted,
                                          store.RetentionDays);
                }
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
                logger.LogWarning(ex, "Could not delete expired node log files in {Root}.", store.Root);
            }
        }
        while (await timer.WaitForNextTickAsync(stoppingToken));
    }
}
