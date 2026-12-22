using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Input;
using Windows.System;

namespace WindowsAxon.App;

public sealed partial class MainWindow
{
    private CancellationTokenSource? _terminalRunCancellation;
    private bool _terminalRunning;

    private void InitializeTerminal()
    {
        _service.TerminalBuffer.Changed += () => DispatcherQueue.TryEnqueue(RefreshTerminalOutput);
        TerminalStatusText.Text = _service.TerminalWorkingDirectory;
        RefreshTerminalOutput();
    }

    private void RefreshTerminalOutput()
    {
        TerminalOutputText.Text = _service.TerminalBuffer.Read();
        DispatcherQueue.TryEnqueue(Microsoft.UI.Dispatching.DispatcherQueuePriority.Low,
                                   () => TerminalOutputScroll.ChangeView(null,
                                                                         TerminalOutputScroll.ScrollableHeight,
                                                                         null,
                                                                         disableAnimation: true));
    }

    private void TerminalToggle_Click(object sender, RoutedEventArgs e)
    {
        var opening = TerminalPanel.Visibility != Visibility.Visible;
        TerminalPanel.Visibility = opening ? Visibility.Visible : Visibility.Collapsed;

        if (opening)
        {
            RefreshTerminalOutput();
            TerminalInput.Focus(FocusState.Programmatic);
        }
    }

    private void TerminalClose_Click(object sender, RoutedEventArgs e)
    {
        TerminalPanel.Visibility = Visibility.Collapsed;
    }

    private void TerminalClear_Click(object sender, RoutedEventArgs e)
    {
        _service.TerminalBuffer.Clear();
    }

    private void TerminalStop_Click(object sender, RoutedEventArgs e)
    {
        CancelTerminalCommand();
    }

    private void TerminalInput_PreviewKeyDown(object sender, KeyRoutedEventArgs e)
    {
        if (e.Key != VirtualKey.Enter)
        {
            return;
        }

        e.Handled = true;
        _ = RunTerminalInputAsync();
    }

    private void TerminalRun_Click(object sender, RoutedEventArgs e)
    {
        _ = RunTerminalInputAsync();
    }

    private async Task RunTerminalInputAsync()
    {
        if (_terminalRunning)
        {
            return;
        }

        var command = TerminalInput.Text.Trim();

        if (string.IsNullOrWhiteSpace(command))
        {
            return;
        }

        TerminalInput.Text = "";
        _terminalRunning = true;
        TerminalInput.IsEnabled = false;
        TerminalRunButton.IsEnabled = false;
        TerminalStopButton.Visibility = Visibility.Visible;
        TerminalStatusText.Text = "Running...";

        using var commandCancellation = CancellationTokenSource.CreateLinkedTokenSource(_closing.Token);
        _terminalRunCancellation = commandCancellation;

        try
        {
            await _service.RunTerminalCommandAsync(command, commandCancellation.Token);
        }
        catch (OperationCanceledException)
        {
            // Cancellation status is recorded by CommandTools.ExecuteInteractiveAsync.
        }
        catch (TimeoutException)
        {
            // Timeout status is recorded by CommandTools.ExecuteInteractiveAsync.
        }
        catch (Exception ex)
        {
            _service.TerminalBuffer.AppendStatus($"[error] {ex.Message}");
        }
        finally
        {
            if (ReferenceEquals(_terminalRunCancellation, commandCancellation))
            {
                _terminalRunCancellation = null;
            }

            _terminalRunning = false;
            TerminalInput.IsEnabled = true;
            TerminalRunButton.IsEnabled = true;
            TerminalStopButton.Visibility = Visibility.Collapsed;
            TerminalStatusText.Text = _service.TerminalWorkingDirectory;

            if (TerminalPanel.Visibility == Visibility.Visible)
            {
                TerminalInput.Focus(FocusState.Programmatic);
            }
        }
    }

    private void CancelTerminalCommand()
    {
        try
        {
            _terminalRunCancellation?.Cancel();
        }
        catch (ObjectDisposedException)
        {
            // The command already completed and disposed its token source.
        }
    }
}
