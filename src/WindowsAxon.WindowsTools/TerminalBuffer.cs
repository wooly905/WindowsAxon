namespace WindowsAxon.WindowsTools;

/// <summary>Thread-safe capped line buffer shared between the built-in terminal UI and command tools.</summary>
public sealed class TerminalBuffer
{
    public const int DefaultMaxLines = 500;

    private readonly object _gate = new();
    private readonly Queue<string> _lines = new();
    private readonly int _maxLines;

    public TerminalBuffer(int maxLines = DefaultMaxLines)
    {
        if (maxLines <= 0)
        {
            throw new ArgumentOutOfRangeException(nameof(maxLines), "Must be greater than zero.");
        }

        _maxLines = maxLines;
    }

    public event Action? Changed;

    public int MaxLines => _maxLines;

    public void AppendCommand(string source,
                              string command,
                              string workingDirectory,
                              CommandOutput output)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(source);
        ArgumentException.ThrowIfNullOrWhiteSpace(command);
        ArgumentException.ThrowIfNullOrWhiteSpace(workingDirectory);
        ArgumentNullException.ThrowIfNull(output);

        var entryLines = new List<string>
        {
            $"[{source}] {workingDirectory}> {command}",
        };

        AppendTextLines(entryLines, output.StandardOutput, null);

        if (output.OutputTruncated)
        {
            entryLines.Add("(stdout truncated)");
        }

        AppendTextLines(entryLines, output.StandardError, "[stderr] ");

        if (output.ErrorTruncated)
        {
            entryLines.Add("[stderr] (stderr truncated)");
        }

        if (output.ExitCode != 0)
        {
            entryLines.Add($"[exit code: {output.ExitCode}]");
        }

        AppendLines(entryLines);
    }

    public void AppendStatus(string message)
    {
        ArgumentException.ThrowIfNullOrWhiteSpace(message);
        AppendLines(SplitLines(message));
    }

    public string Read(int? lines = null)
    {
        if (lines is <= 0)
        {
            throw new ArgumentOutOfRangeException(nameof(lines), "Must be greater than zero.");
        }

        lock (_gate)
        {
            if (_lines.Count == 0)
            {
                return "";
            }

            if (lines is null || lines.Value >= _lines.Count)
            {
                return string.Join(Environment.NewLine, _lines);
            }

            return string.Join(Environment.NewLine, _lines.Skip(_lines.Count - lines.Value));
        }
    }

    public void Clear()
    {
        var cleared = false;

        lock (_gate)
        {
            if (_lines.Count > 0)
            {
                _lines.Clear();
                cleared = true;
            }
        }

        if (cleared)
        {
            Changed?.Invoke();
        }
    }

    private void AppendLines(IEnumerable<string> lines)
    {
        var added = false;

        lock (_gate)
        {
            foreach (var line in lines)
            {
                _lines.Enqueue(line);
                added = true;

                while (_lines.Count > _maxLines)
                {
                    _lines.Dequeue();
                }
            }
        }

        if (added)
        {
            Changed?.Invoke();
        }
    }

    private static void AppendTextLines(List<string> destination, string text, string? prefix)
    {
        if (string.IsNullOrEmpty(text))
        {
            return;
        }

        foreach (var line in SplitLines(text))
        {
            destination.Add(prefix is null ? line : prefix + line);
        }
    }

    private static IEnumerable<string> SplitLines(string text)
    {
        var normalized = text.Replace("\r\n", "\n", StringComparison.Ordinal).Replace('\r', '\n');

        if (normalized.EndsWith('\n'))
        {
            normalized = normalized[..^1];
        }

        return normalized.Split('\n');
    }
}
