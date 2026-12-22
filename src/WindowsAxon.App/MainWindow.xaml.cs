using System.Diagnostics;
using System.Text.Json;
using Microsoft.Extensions.AI;
using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using Microsoft.UI.Xaml.Input;
using Windows.System;
using Windows.UI.Core;
using WindowsAxon.Agent;
using WindowsAxon.Agent.Approval;
using WindowsAxon.Agent.Selection;
using WindowsAxon.App.Updates;
using WindowsAxon.Updates;
using WindowsAxon.WindowsTools;

namespace WindowsAxon.App;

public sealed partial class MainWindow : Window, IApprovalPrompter, IStepLimitPrompter
{
    private readonly DesktopChatService _service;
    private readonly SemaphoreSlim _promptLock = new(1, 1);
    private ContentDialog? _activeDialog;
    private TaskCompletionSource<ContentDialogResult>? _promptCompletion;
    private static readonly TimeSpan UpdateCheckDelay = TimeSpan.FromSeconds(30);
    private static readonly TimeSpan UpdateCheckInterval = TimeSpan.FromHours(1);
    private static readonly TimeSpan AutoUpdateNotice = TimeSpan.FromSeconds(10);
    private static readonly TimeSpan AutoUpdatePostpone = TimeSpan.FromHours(1);
    private static readonly TimeSpan StaleChatSnapshotAge = TimeSpan.FromDays(1);
    private static readonly HttpClient UpdateHttp = new() { Timeout = TimeSpan.FromMinutes(10) };
    private readonly CancellationTokenSource _closing = new();
    private readonly UpdateState _updateState = new(UpdateState.DefaultPath);
    private readonly ChatSnapshotFile _chatSnapshot = new(ChatSnapshotFile.DefaultPath);
    private readonly DispatcherTimer _pruneTimer = new() { Interval = TimeSpan.FromMinutes(5) };
    private ReleaseInfo? _availableUpdate;
    private DateTimeOffset _autoUpdatePostponedUntil;
    private bool _autoUpdatePostponed;
    private bool _updating;

    public ChatViewModel ViewModel
    {
        get;
    }

    public MainWindow()
    {
        _service = new DesktopChatService(this, this);
        var snapshot = TakeChatSnapshot();
        if (snapshot?.RemoteAgents is { } remoteAgents)
        {
            // Before the mesh starts, so the first task from another computer continues its session.
            _service.RestoreRemoteAgents(remoteAgents);
        }

        ViewModel = new ChatViewModel(_service);
        _service.EmergencyStopRequested += () => DispatcherQueue.TryEnqueue(() => ViewModel.SendCommand.Cancel());
        _service.InputActiveChanged += active => DispatcherQueue.TryEnqueue(() => InputBanner.Visibility = active ? Visibility.Visible : Visibility.Collapsed);
        _service.ToolStarted += (tool, summary) => DispatcherQueue.TryEnqueue(() => ViewModel.ShowTool(tool, summary));
        _service.ToolFailed += (tool, error) => DispatcherQueue.TryEnqueue(() => ViewModel.ShowToolFailed(tool, error));
        _service.Notice += message => DispatcherQueue.TryEnqueue(() => ViewModel.AddEvent(message));
        _service.PeersChanged += peers => DispatcherQueue.TryEnqueue(() => RefreshOnlinePeers(peers));
        _service.MeshStateChanged += (_, _) => DispatcherQueue.TryEnqueue(RefreshMeshStatus);
        _service.RemoteTaskActivityChanged += () => DispatcherQueue.TryEnqueue(ViewModel.RefreshIncomingActivity);
        _service.RemoteRequestReceived += (caller, prompt) => DispatcherQueue.TryEnqueue(() => ViewModel.ShowRemoteRequest(caller, prompt));
        _service.RemoteToolStarted += (caller, tool, summary) => DispatcherQueue.TryEnqueue(() => ViewModel.ShowRemoteTool(caller, tool, summary));
        _service.RemoteToolFailed += (caller, tool, error) => DispatcherQueue.TryEnqueue(() => ViewModel.ShowRemoteToolFailed(caller, tool, error));
        _service.RemoteResponseSent += (caller, status, text) => DispatcherQueue.TryEnqueue(() => ViewModel.ShowRemoteResponse(caller, status, text));
        _service.FileReceived += info => DispatcherQueue.TryEnqueue(() => ViewModel.ShowRemoteFileReceived(info.CallerNode,
                                                                                                           info.FileName,
                                                                                                           info.SizeBytes,
                                                                                                           info.SavedPath));
        _service.FileReceiveFailed += failure => DispatcherQueue.TryEnqueue(() => ViewModel.ShowRemoteFileFailed(failure.CallerNode,
                                                                                                                 failure.FileName,
                                                                                                                 failure.SizeBytes,
                                                                                                                 failure.Error));
        // Deferred so the list is not rebuilt inside its own ItemClick handler.
        ViewModel.UnreadChanged += () => DispatcherQueue.TryEnqueue(() => RefreshOnlinePeers(_service.OnlinePeers));
        ViewModel.PropertyChanged += (_, e) =>
        {
            if (e.PropertyName == nameof(ChatViewModel.ActivePeer))
            {
                DispatcherQueue.TryEnqueue(() => RefreshOnlinePeers(_service.OnlinePeers));
            }
            else if (e.PropertyName == nameof(ChatViewModel.IsBusy) && !ViewModel.IsBusy)
            {
                // Deferred so the x:Bind IsEnabled update re-enables the TextBox first.
                DispatcherQueue.TryEnqueue(() => CommandInput.Focus(FocusState.Programmatic));
            }
        };
        try
        {
            _service.LoadSettings();
            _service.StartMesh();
        }
        catch (Exception)
        {
            ViewModel.Status = "Could not load settings. Open Settings to configure the model.";
        }

        InitializeComponent();
        InitializeTerminal();
        RestoreChat(snapshot);
        RefreshOnlinePeers(_service.OnlinePeers);
        RefreshMeshStatus();
        _service.PruneExpiredArtifacts();
        _pruneTimer.Tick += (_, _) =>
        {
            ViewModel.PruneExpired();
            _service.PruneExpiredArtifacts();
            _service.PruneExpiredRemoteSessions();
        };
        _pruneTimer.Start();
        AppWindow.Resize(new global::Windows.Graphics.SizeInt32(1000, 900));
        AppWindow.SetIcon(Path.Combine(AppContext.BaseDirectory, "Assets", "WindowsAxon.ico"));

        if (Environment.ProcessPath is { } executable)
        {
            FileVersionText.Text = FileVersionInfo.GetVersionInfo(executable).FileVersion ?? string.Empty;
            UpdateInstaller.CleanupOld(executable);
        }

        _ = CheckForUpdatesAsync(_closing.Token);
        _ = CheckScheduledTasksAsync(_closing.Token);
        Closed += (_, _) =>
        {
            _pruneTimer.Stop();
            _closing.Cancel();
            CancelTerminalCommand();
            ViewModel.SendCommand.Cancel();
            _activeDialog?.Hide();
            _promptCompletion?.TrySetCanceled();
            _service.Dispose();
            ChildProcesses.CloseAll(ChildGrace, ChildKillWait);
        };
    }

    public Visibility ReplyVisibility(bool awaitingReply) => awaitingReply ? Visibility.Visible : Visibility.Collapsed;

    public Visibility BusyVisibility(bool isBusy) => isBusy ? Visibility.Visible : Visibility.Collapsed;

    public Visibility IdleVisibility(bool isBusy) => isBusy ? Visibility.Collapsed : Visibility.Visible;

    private static Version CurrentVersion => typeof(MainWindow).Assembly.GetName().Version ?? new Version(0, 0, 0);

    /// <summary>True when an update can restart the app: no request, remote request, approval, or dialog is open.</summary>
    private static readonly TimeSpan ChildGrace = TimeSpan.FromSeconds(3);
    private static readonly TimeSpan ChildKillWait = TimeSpan.FromSeconds(5);

    // An elevated helper, such as a stopped script that is still ending, cannot be stopped from here; wait for it.
    private bool IsIdleForUpdate => !ViewModel.IsBusy
        && !_terminalRunning
        && !_service.IsRemoteTaskRunning
        && _promptCompletion is null
        && _activeDialog is null
        && !ChildProcesses.HasUnstoppable();

    /// <summary>Reads the chat that the previous process saved before it installed an update.</summary>
    private ChatSnapshot? TakeChatSnapshot()
    {
        if (Environment.GetCommandLineArgs().Contains(ChatSnapshotFile.RestoreArgument, StringComparer.OrdinalIgnoreCase))
        {
            return _chatSnapshot.Take();
        }

        _chatSnapshot.DeleteIfOlderThan(StaleChatSnapshotAge);

        return null;
    }

    /// <summary>Shows the chat that the previous process saved before it installed an update.</summary>
    private void RestoreChat(ChatSnapshot? snapshot)
    {
        if (snapshot is null)
        {
            return;
        }

        ViewModel.Restore(snapshot);

        if (snapshot.LocalAgent is { } agent)
        {
            _service.RestoreLocalAgent(agent);
        }

        ViewModel.AddEvent($"Updated to WindowsAxon {UpdateChecker.Normalize(CurrentVersion)}. Your chat was restored.");
    }

    private async Task CheckForUpdatesAsync(CancellationToken cancellationToken)
    {
        try
        {
            await Task.Delay(UpdateCheckDelay, cancellationToken);

            while (true)
            {
                if (Environment.ProcessPath is { } executable)
                {
                    UpdateInstaller.CleanupOld(executable);
                }

                if (!_updating)
                {
                    await CheckForUpdateOnceAsync(cancellationToken);
                }

                await Task.Delay(UpdateCheckInterval, cancellationToken);
            }
        }
        catch (OperationCanceledException)
        {
        }
    }

    private async Task CheckForUpdateOnceAsync(CancellationToken cancellationToken)
    {
        ReleaseInfo? latest;
        using (var timeout = CancellationTokenSource.CreateLinkedTokenSource(cancellationToken))
        {
            timeout.CancelAfter(TimeSpan.FromSeconds(30));
            try
            {
                latest = await new UpdateChecker(UpdateHttp).GetLatestAsync(timeout.Token);
            }
            catch (OperationCanceledException) when (!cancellationToken.IsCancellationRequested)
            {
                return;
            }
        }

        if (latest is null || !UpdateChecker.ShouldPrompt(CurrentVersion, latest, _updateState.LoadSkippedVersion()))
        {
            return;
        }

        if (CanAutoUpdate && DateTimeOffset.Now >= _autoUpdatePostponedUntil)
        {
            _availableUpdate = latest;
            _ = AutoUpdateAsync(latest);

            return;
        }

        // The bar already offers this version, possibly with an error. Keep what it shows.
        if (UpdateBar.IsOpen && _availableUpdate?.Version == latest.Version)
        {
            return;
        }

        _availableUpdate = latest;
        UpdateBar.Severity = InfoBarSeverity.Informational;
        UpdateActions.Visibility = Visibility.Visible;
        UpdateBar.Message = $"WindowsAxon {latest.Version} is available (you have {UpdateChecker.Normalize(CurrentVersion)}).";
        UpdateBar.IsOpen = true;
    }

    private bool CanAutoUpdate => _updateState.LoadAutoUpdate()
        && Environment.ProcessPath is { } executable
        && UpdateInstaller.IsSingleFile(executable)
        && UpdateInstaller.IsAppHostFor(executable, "WindowsAxon.App");

    /// <summary>Starts an automatic update when the user turns it on while an update is offered.</summary>
    private void AutoUpdateChanged()
    {
        if (_availableUpdate is { } release && !_updating && UpdateBar.IsOpen && CanAutoUpdate)
        {
            _ = AutoUpdateAsync(release);
        }
    }

    /// <summary>Downloads the release, waits until the app is idle, shows a notice, then installs and restarts.</summary>
    private async Task AutoUpdateAsync(ReleaseInfo release)
    {
        if (_updating || Environment.ProcessPath is not { } executable)
        {
            return;
        }

        _updating = true;
        UpdateBar.IsOpen = false;
        try
        {
            var downloaded = await new UpdateInstaller(UpdateHttp).DownloadAsync(release,
                                                                                 Path.Combine(Path.GetTempPath(),
                                                                                              "WindowsAxon-update"),
                                                                                 _closing.Token);

            while (true)
            {
                while (!IsIdleForUpdate)
                {
                    await Task.Delay(TimeSpan.FromSeconds(2), _closing.Token);
                }

                if (!_updateState.LoadAutoUpdate())
                {
                    ShowUpdateBar(release);

                    return;
                }

                if (await ShowAutoUpdateNoticeAsync(release) && await InstallAndRestartAsync(executable, downloaded))
                {
                    return;
                }

                if (_autoUpdatePostponed)
                {
                    _autoUpdatePostponedUntil = DateTimeOffset.Now + AutoUpdatePostpone;
                    ShowUpdateBar(release);

                    return;
                }
            }
        }
        catch (OperationCanceledException) when (_closing.IsCancellationRequested)
        {
        }
        catch (Exception)
        {
            AutoUpdateTip.IsOpen = false;
            UpdateBar.Severity = InfoBarSeverity.Error;
            UpdateBar.Message = $"Could not install WindowsAxon {release.Version} automatically. Select Update to try again.";
            UpdateActions.Visibility = Visibility.Visible;
            UpdateBar.IsOpen = true;
        }
        finally
        {
            _updating = false;
        }
    }

    /// <summary>Counts down while the app stays idle. Returns false when a request starts or the user postpones.</summary>
    private async Task<bool> ShowAutoUpdateNoticeAsync(ReleaseInfo release)
    {
        _autoUpdatePostponed = false;
        AutoUpdateTip.CloseButtonContent = "Postpone";
        for (var seconds = (int)AutoUpdateNotice.TotalSeconds; seconds > 0; seconds--)
        {
            if (_autoUpdatePostponed)
            {
                return false;
            }

            if (!IsIdleForUpdate)
            {
                AutoUpdateTip.IsOpen = false;

                return false;
            }

            AutoUpdateTip.Subtitle = $"WindowsAxon {release.Version} is ready. The app restarts in {seconds} seconds and reopens your current chat.";
            AutoUpdateTip.IsOpen = true;
            await Task.Delay(TimeSpan.FromSeconds(1), _closing.Token);
        }

        if (_autoUpdatePostponed)
        {
            return false;
        }

        AutoUpdateTip.CloseButtonContent = null;
        AutoUpdateTip.Subtitle = $"Installing WindowsAxon {release.Version}...";

        return IsIdleForUpdate;
    }

    private void AutoUpdateTip_Closed(TeachingTip sender, TeachingTipClosedEventArgs args)
    {
        if (args.Reason != TeachingTipCloseReason.Programmatic)
        {
            _autoUpdatePostponed = true;
        }
    }

    private void ShowUpdateBar(ReleaseInfo release)
    {
        AutoUpdateTip.IsOpen = false;
        UpdateBar.Severity = InfoBarSeverity.Informational;
        UpdateBar.Message = $"WindowsAxon {release.Version} is available (you have {UpdateChecker.Normalize(CurrentVersion)}).";
        UpdateActions.Visibility = Visibility.Visible;
        UpdateBar.IsOpen = true;
    }

    /// <summary>
    /// Saves the open chat, replaces the executable, and starts the new version, which restores the chat.
    /// Returns false when a request started while the chat was saved.
    /// </summary>
    private async Task<bool> InstallAndRestartAsync(string executable, string downloaded)
    {
        var agent = await _service.SaveLocalAgentAsync(_closing.Token);
        var remoteAgents = await _service.SaveRemoteAgentsAsync(_closing.Token);

        if (!IsIdleForUpdate)
        {
            AutoUpdateTip.IsOpen = false;

            return false;
        }

        // Runs synchronously on the UI thread after the idle check, so no request can start before Close().
        _chatSnapshot.Save(ViewModel.CreateSnapshot(agent, remoteAgents));
        try
        {
            // The new version starts only after every helper process of this version has exited.
            _service.Dispose();
            if (ChildProcesses.CloseAll(ChildGrace, ChildKillWait) is { Count: > 0 } remaining)
            {
                throw new InvalidOperationException($"Child processes are still running: {string.Join(", ", remaining)}.");
            }

            var arguments = Environment.GetCommandLineArgs()
                .Skip(1)
                .Where(a => !string.Equals(a, ChatSnapshotFile.RestoreArgument, StringComparison.OrdinalIgnoreCase))
                .Append(ChatSnapshotFile.RestoreArgument)
                .ToList();
            // Detach the new version so that the Closed handler does not stop it as a helper child process.
            UpdateInstaller.Install(executable, downloaded, path =>
            {
                using var process = UpdateInstaller.Launch(path, arguments);
                ChildProcesses.Detach(process);
            });
        }
        catch
        {
            _chatSnapshot.Delete();
            if (agent is { } saved)
            {
                _service.RestoreLocalAgent(saved);
            }

            _service.RestoreRemoteAgents(remoteAgents);
            _service.StartMesh();
            throw;
        }

        Close();

        return true;
    }

    private async void UpdateNow_Click(object sender, RoutedEventArgs e)
    {
        if (_availableUpdate is not { } release || _updating || ViewModel.IsBusy)
        {
            return;
        }

        _updating = true;
        UpdateActions.Visibility = Visibility.Collapsed;
        UpdateBar.Severity = InfoBarSeverity.Informational;
        UpdateBar.Message = $"Downloading WindowsAxon {release.Version}...";
        try
        {
            if (Environment.ProcessPath is not { } executable
                || !UpdateInstaller.IsSingleFile(executable)
                || !UpdateInstaller.IsAppHostFor(executable, "WindowsAxon.App"))
            {
                OpenReleasePage(release);
                UpdateBar.Message = "This copy cannot update itself. The release page was opened so you can download the update.";
                return;
            }

            var downloaded = await new UpdateInstaller(UpdateHttp).DownloadAsync(release,
                                                                                 Path.Combine(Path.GetTempPath(),
                                                                                              "WindowsAxon-update"),
                                                                                 _closing.Token);

            if (!IsIdleForUpdate)
            {
                UpdateBar.Message = $"WindowsAxon {release.Version} is downloaded and will install when the current request finishes.";
            }

            do
            {
                while (!IsIdleForUpdate)
                {
                    await Task.Delay(500, _closing.Token);
                }
            }
            while (!await InstallAndRestartAsync(executable, downloaded));
        }
        catch (OperationCanceledException) when (_closing.IsCancellationRequested)
        {
        }
        catch (Exception)
        {
            UpdateBar.Severity = InfoBarSeverity.Error;
            UpdateBar.Message = "Could not install the update. The release page was opened so you can download it manually.";
            UpdateActions.Visibility = Visibility.Visible;
            OpenReleasePage(release);
        }
        finally
        {
            _updating = false;
        }
    }

    private void SkipUpdate_Click(object sender, RoutedEventArgs e)
    {
        if (_availableUpdate is { } release)
        {
            try
            {
                _updateState.SaveSkippedVersion(release.Version);
            }
            catch (Exception ex) when (ex is IOException or UnauthorizedAccessException)
            {
            }
        }

        UpdateBar.IsOpen = false;
    }

    private const string CopyGlyph = "";
    private const string CheckGlyph = "";

    private async void CopyMessage_Click(object sender, RoutedEventArgs e)
    {
        if (sender is not Button { DataContext: ChatMessageView message, Content: FontIcon icon })
        {
            return;
        }

        var package = new global::Windows.ApplicationModel.DataTransfer.DataPackage();
        package.SetText(message.Text);
        try
        {
            global::Windows.ApplicationModel.DataTransfer.Clipboard.SetContent(package);
        }
        catch (System.Runtime.InteropServices.COMException)
        {
            ViewModel.AddEvent("Could not copy the message: another app is using the clipboard.");
            return;
        }

        // Another click within 2 seconds restarts the timer; only the newest click restores the copy icon.
        var click = new object();
        icon.Tag = click;
        icon.Glyph = CheckGlyph;
        icon.Foreground = (Microsoft.UI.Xaml.Media.Brush)Application.Current.Resources["SystemFillColorSuccessBrush"];
        await Task.Delay(TimeSpan.FromSeconds(2));
        if (ReferenceEquals(icon.Tag, click))
        {
            icon.Glyph = CopyGlyph;
            icon.Foreground = (Microsoft.UI.Xaml.Media.Brush)Application.Current.Resources["TextFillColorSecondaryBrush"];
        }
    }

    private static void OpenReleasePage(ReleaseInfo release)
    {
        try
        {
            using var process = System.Diagnostics.Process.Start(new System.Diagnostics.ProcessStartInfo(release.PageUrl.AbsoluteUri)
            {
                UseShellExecute = true
            });
            ChildProcesses.Detach(process);
        }
        catch (Exception ex) when (ex is System.ComponentModel.Win32Exception or InvalidOperationException)
        {
        }
    }

    private void ConversationContent_SizeChanged(object sender, SizeChangedEventArgs e) =>
        DispatcherQueue.TryEnqueue(Microsoft.UI.Dispatching.DispatcherQueuePriority.Low,
                                   () =>
            ConversationScroll.ChangeView(null, ConversationScroll.ScrollableHeight, null, disableAnimation: true));

    private async void Attach_Click(object sender, RoutedEventArgs e)
    {
        var picker = new Microsoft.Windows.Storage.Pickers.FileOpenPicker(AppWindow.Id);
        picker.FileTypeFilter.Add("*");
        var file = await picker.PickSingleFileAsync();
        if (file is not null)
        {
            InsertInput($"\"{file.Path}\"");
        }
    }

    private void InsertInput(string text)
    {
        var start = Math.Min(CommandInput.SelectionStart, CommandInput.Text.Length);
        var before = start > 0 && !char.IsWhiteSpace(CommandInput.Text[start - 1]) ? " " : "";
        CommandInput.Text = CommandInput.Text.Insert(start, before + text);
        CommandInput.SelectionStart = start + before.Length + text.Length;
        CommandInput.Focus(FocusState.Programmatic);
    }

    private void CommandInput_PreviewKeyDown(object sender, KeyRoutedEventArgs e)
    {
        var shift = Microsoft.UI.Input.InputKeyboardSource.GetKeyStateForCurrentThread(VirtualKey.Shift)
            .HasFlag(CoreVirtualKeyStates.Down);
        if (e.Key != VirtualKey.Enter || shift)
        {
            return;
        }

        e.Handled = true;
        if (ViewModel.SendCommand.CanExecute(null))
        {
            ViewModel.SendCommand.Execute(null);
        }
    }

    public Task<ApprovalAnswer> AskAsync(FunctionCallContent call,
                                         ApprovalDecision decision,
                                         CancellationToken cancellationToken)
    {
        if (DispatcherQueue.HasThreadAccess)
        {
            return AskOnUiThreadAsync(call, decision, cancellationToken);
        }

        var tcs = new TaskCompletionSource<ApprovalAnswer>(TaskCreationOptions.RunContinuationsAsynchronously);
        if (!DispatcherQueue.TryEnqueue(async () =>
            {
                try
                {
                    tcs.TrySetResult(await AskOnUiThreadAsync(call, decision, cancellationToken));
                }
                catch (OperationCanceledException ex)
                {
                    tcs.TrySetCanceled(ex.CancellationToken);
                }
                catch (Exception ex)
                {
                    tcs.TrySetException(ex);
                }
            }))
        {
            tcs.TrySetResult(ApprovalAnswer.Deny);
        }

        return tcs.Task;
    }

    private async Task<ApprovalAnswer> AskOnUiThreadAsync(FunctionCallContent call,
                                                          ApprovalDecision decision,
                                                          CancellationToken cancellationToken)
    {
        var arguments = JsonSerializer.Serialize(call.Arguments, new JsonSerializerOptions { WriteIndented = true });
        var result = await ShowPromptAsync("Allow this action?",
                                           $"Action: {call.Name}\n{decision.Note}\n{arguments}",
                                           "Allow",
                                           decision.AllowForConversation ? "Allow this read again in this conversation" : "",
                                           "Deny",
                                           cancellationToken);
        ViewModel.AddEvent(result switch
        {
            ContentDialogResult.Primary => $"Allowed {call.Name}",
            ContentDialogResult.Secondary => $"Allowed {call.Name} for this conversation",
            _ => $"Denied {call.Name}",
        });

        return result switch
        {
            ContentDialogResult.Primary => ApprovalAnswer.Allow,
            ContentDialogResult.Secondary => ApprovalAnswer.AllowForConversation,
            _ => ApprovalAnswer.Deny,
        };
    }

    public async Task<bool> AskToContinueAsync(int stepsUsed, CancellationToken cancellationToken)
    {
        var result = await ShowPromptAsync($"WindowsAxon has used {stepsUsed} steps",
                                           "Continue for 10 more steps?",
                                           "Continue",
                                           "",
                                           "Finish now",
                                           cancellationToken);
        return result == ContentDialogResult.Primary;
    }

    private async Task<ContentDialogResult> ShowPromptAsync(string title,
                                                            string text,
                                                            string primary,
                                                            string secondary,
                                                            string close,
                                                            CancellationToken cancellationToken)
    {
        await _promptLock.WaitAsync(cancellationToken);
        try
        {
            cancellationToken.ThrowIfCancellationRequested();
            var completion = new TaskCompletionSource<ContentDialogResult>(TaskCreationOptions.RunContinuationsAsynchronously);
            _promptCompletion = completion;
            PromptTitle.Text = title;
            PromptText.Text = text;
            PromptPrimary.Content = primary;
            PromptSecondary.Content = secondary;
            PromptSecondary.Visibility = string.IsNullOrEmpty(secondary) ? Visibility.Collapsed : Visibility.Visible;
            PromptClose.Content = close;
            PromptPanel.Visibility = Visibility.Visible;
            PromptClose.Focus(FocusState.Programmatic);
            using var registration = cancellationToken.Register(() => completion.TrySetCanceled(cancellationToken));
            try
            {
                return await completion.Task;
            }
            finally
            {
                PromptPanel.Visibility = Visibility.Collapsed;
                _promptCompletion = null;
            }
        }
        finally
        {
            _promptLock.Release();
        }
    }

    private void Prompt_Click(object sender, RoutedEventArgs e) =>
        _promptCompletion?.TrySetResult(Enum.Parse<ContentDialogResult>(((Button)sender).Tag.ToString()!));

    private async Task<ContentDialogResult> ShowDialogAsync(ContentDialog dialog, CancellationToken cancellationToken)
    {
        cancellationToken.ThrowIfCancellationRequested();
        dialog.XamlRoot = Root.XamlRoot;
        _activeDialog = dialog;
        using var registration = cancellationToken.Register(() => DispatcherQueue.TryEnqueue(dialog.Hide));
        try
        {
            var result = await dialog.ShowAsync();
            cancellationToken.ThrowIfCancellationRequested();
            return result;
        }
        finally
        {
            _activeDialog = null;
        }
    }
}
