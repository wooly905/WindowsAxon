using System.Text.RegularExpressions;

namespace WindowsAxon.App;

/// <summary>
/// The optional <c>--instance &lt;name&gt;</c> argument. Each named instance has its own data folder and
/// single-instance lock, so several copies can run on one computer for development and testing.
/// Without the argument, the paths and the lock are the same as before.
/// </summary>
internal static partial class AppInstance
{
    public const string Argument = "--instance";

    private const string DefaultMutexName = "WindowsAxon.App";

    private static readonly string RootFolder = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData),
                                                             "WindowsAxon");

    /// <summary>The instance name, or null for the default instance.</summary>
    public static string? Name { get; } = ParseName(Environment.GetCommandLineArgs());

    /// <summary>%LOCALAPPDATA%\WindowsAxon, or %LOCALAPPDATA%\WindowsAxon\instances\&lt;name&gt; for a named instance.</summary>
    public static string DataFolder => Name is null ? RootFolder : Path.Combine(RootFolder, "instances", Name);

    public static string MutexName => Name is null ? DefaultMutexName : $"{DefaultMutexName}.{Name}";

    internal static string? ParseName(IReadOnlyList<string> args)
    {
        ArgumentNullException.ThrowIfNull(args);

        var index = args.ToList().FindIndex(a => string.Equals(a, Argument, StringComparison.OrdinalIgnoreCase));

        if (index < 0)
        {
            return null;
        }

        var name = index + 1 < args.Count ? args[index + 1] : "";

        // The name becomes part of a folder path and a mutex name.
        if (!ValidName().IsMatch(name))
        {
            throw new ArgumentException($"{Argument} needs a name of 1 to 32 letters, digits, '-' or '_'.");
        }

        return name;
    }

    [GeneratedRegex("^[A-Za-z0-9_-]{1,32}$")]
    private static partial Regex ValidName();
}
