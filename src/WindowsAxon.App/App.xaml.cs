using System.Diagnostics;
using System.Runtime.InteropServices;
using Microsoft.UI.Xaml;
using WindowsAxon.App.Updates;
using WindowsAxon.Mesh;
using WindowsAxon.WindowsTools;

namespace WindowsAxon.App;

public partial class App : Application
{
    private Window? _window;

    public App() => InitializeComponent();

    protected override void OnLaunched(LaunchActivatedEventArgs args)
    {
        // An update starts the new version with the restore argument before the old process exits.
        var restarting = Environment.GetCommandLineArgs()
            .Contains(ChatSnapshotFile.RestoreArgument, StringComparer.OrdinalIgnoreCase);
        if (!SingleInstance.TryAcquire(AppInstance.MutexName, restarting ? TimeSpan.FromSeconds(30) : TimeSpan.Zero))
        {
            ActivateRunningInstance();
            Exit();

            return;
        }

        WindowsToolSet.ClearAbandonedDocumentCaches(AppInstance.DataFolder);
        _window = new MainWindow();
        _window.Activate();
    }

    /// <summary>Restores and focuses the window of the instance that already runs in this session.</summary>
    private static void ActivateRunningInstance()
    {
        // The process name follows the executable, which an update or deployment can rename.
        using var current = Process.GetCurrentProcess();
        foreach (var process in Process.GetProcessesByName(current.ProcessName))
        {
            using (process)
            {
                if (process.Id == current.Id || process.SessionId != current.SessionId)
                {
                    continue;
                }

                var handle = process.MainWindowHandle;
                if (handle == 0)
                {
                    continue;
                }

                if (IsIconic(handle))
                {
                    ShowWindow(handle, SwRestore);
                }

                // A process the user just started may set the foreground window.
                SetForegroundWindow(handle);

                return;
            }
        }
    }

    private const int SwRestore = 9;

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool IsIconic(nint hWnd);

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool ShowWindow(nint hWnd, int nCmdShow);

    [DllImport("user32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool SetForegroundWindow(nint hWnd);
}
