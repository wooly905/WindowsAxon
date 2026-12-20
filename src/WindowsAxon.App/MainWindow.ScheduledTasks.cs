using System.Diagnostics.Eventing.Reader;
using System.Runtime.InteropServices;
using System.Security;
using System.Xml;
using Microsoft.UI.Xaml.Controls;
using WindowsAxon.WindowsTools;

namespace WindowsAxon.App;

public sealed partial class MainWindow
{
    private async Task CheckScheduledTasksAsync(CancellationToken cancellationToken)
    {
        var history = new ScheduledTaskHistory(AppInstance.DataFolder);
        using var timer = new PeriodicTimer(TimeSpan.FromMinutes(30));
        string? previousWarning = null;
        string? reportedBookmark = null;

        try
        {
            do
            {
                string? warning;
                try
                {
                    var result = await Task.Run(() => history.Check(cancellationToken), cancellationToken);
                    cancellationToken.ThrowIfCancellationRequested();
                    warning = result.Warning;

                    if (result.Failures.Count > 0 && result.Bookmark != reportedBookmark)
                    {
                        foreach (var failure in result.Failures)
                        {
                            ViewModel.AddEvent(failure.Message);
                        }

                        ScheduledTaskBar.Severity = InfoBarSeverity.Error;
                        ScheduledTaskBar.Message = result.Failures.Count == 1
                            ? result.Failures[0].Message
                            : $"{result.Failures.Count} scheduled task failures. Latest: {result.Failures[^1].Message}";
                        ScheduledTaskBar.IsOpen = true;
                        reportedBookmark = result.Bookmark;
                    }

                    if (result.Bookmark is { } bookmark)
                    {
                        history.SaveBookmark(bookmark);
                    }
                }
                catch (Exception ex) when (ex is COMException or EventLogException or UnauthorizedAccessException or IOException
                                           or SecurityException or XmlException)
                {
                    warning = $"Scheduled task monitoring is limited. {ex.Message}";
                }

                if (warning != previousWarning)
                {
                    if (warning is not null)
                    {
                        ScheduledTaskBar.Severity = InfoBarSeverity.Warning;
                        ScheduledTaskBar.Message = warning;
                        ScheduledTaskBar.IsOpen = true;
                    }
                    else if (ScheduledTaskBar.Severity == InfoBarSeverity.Warning)
                    {
                        ScheduledTaskBar.IsOpen = false;
                    }

                    previousWarning = warning;
                }
            }
            while (await timer.WaitForNextTickAsync(cancellationToken));
        }
        catch (OperationCanceledException) when (cancellationToken.IsCancellationRequested)
        {
            // The window has closed.
        }
    }
}
