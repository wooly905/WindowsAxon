using System.Collections.Concurrent;
using System.ComponentModel;
using System.Diagnostics;
using System.Runtime.InteropServices;

namespace WindowsAxon.WindowsTools;

/// <summary>
/// Finds and stops the helper processes this app started: MCP servers, Playwright drivers, research browsers,
/// commands and script hosts. Processes the user keeps, such as the visible browser, are detached and stay running.
/// </summary>
public static class ChildProcesses
{
    private const uint SnapProcess = 0x2;
    private const uint ProcessTerminate = 0x1;
    private const uint ProcessQueryLimitedInformation = 0x1000;

    private static readonly ConcurrentDictionary<int, byte> Detached = new();

    /// <summary>Marks a process that the user keeps after the app exits, with the processes it starts.</summary>
    public static void Detach(Process? process)
    {
        if (process is not null)
        {
            Detached[process.Id] = 0;
        }
    }

    /// <summary>Returns the IDs of the running descendants of this process, without detached ones.</summary>
    public static IReadOnlyList<int> Find()
    {
        var children = Snapshot().ToLookup(entry => entry.Parent, entry => entry.Id);
        var found = new List<int>();
        var visited = new HashSet<int> { Environment.ProcessId };
        var pending = new Stack<(int Id, long? Created)>();
        pending.Push((Environment.ProcessId, CreationTime(Environment.ProcessId)));
        while (pending.TryPop(out var parent))
        {
            foreach (var id in children[parent.Id])
            {
                if (Detached.ContainsKey(id) || !visited.Add(id))
                {
                    continue;
                }

                // A process older than its parent ID is an orphan whose real parent exited and whose ID was reused.
                var created = CreationTime(id);
                if (created < parent.Created)
                {
                    continue;
                }

                found.Add(id);
                pending.Push((id, created));
            }
        }

        return found;
    }

    /// <summary>True when a descendant runs that this process cannot stop, such as an elevated script host.</summary>
    public static bool HasUnstoppable()
    {
        foreach (var id in Find())
        {
            var handle = OpenProcess(ProcessTerminate, false, id);
            if (handle == 0)
            {
                return true;
            }

            CloseHandle(handle);
        }

        return false;
    }

    /// <summary>
    /// Waits for the descendants to exit, stops the ones still running after <paramref name="grace"/>,
    /// and returns the IDs that still run after <paramref name="killWait"/>.
    /// </summary>
    public static IReadOnlyList<int> CloseAll(TimeSpan grace, TimeSpan killWait)
    {
        var remaining = WaitForExit(grace);
        foreach (var id in remaining)
        {
            try
            {
                using var process = Process.GetProcessById(id);
                process.Kill(entireProcessTree: true);
            }
            catch (Exception ex) when (ex is ArgumentException or InvalidOperationException or Win32Exception)
            {
                // The process exited, or it runs elevated and this process may not stop it.
            }
        }

        return remaining.Count == 0 ? remaining : WaitForExit(killWait);
    }

    private static IReadOnlyList<int> WaitForExit(TimeSpan timeout)
    {
        var start = Stopwatch.GetTimestamp();
        var remaining = Find();
        while (remaining.Count > 0 && Stopwatch.GetElapsedTime(start) < timeout)
        {
            Thread.Sleep(100);
            remaining = Find();
        }

        return remaining;
    }

    private static List<(int Id, int Parent)> Snapshot()
    {
        var snapshot = CreateToolhelp32Snapshot(SnapProcess, 0);
        if (snapshot == -1)
        {
            throw new Win32Exception(Marshal.GetLastWin32Error());
        }

        try
        {
            var entries = new List<(int Id, int Parent)>();
            var entry = new ProcessEntry { Size = (uint)Marshal.SizeOf<ProcessEntry>() };
            for (var ok = Process32FirstW(snapshot, ref entry); ok; ok = Process32NextW(snapshot, ref entry))
            {
                entries.Add(((int)entry.ProcessId, (int)entry.ParentProcessId));
            }

            return entries;
        }
        finally
        {
            CloseHandle(snapshot);
        }
    }

    /// <summary>Returns the creation time, or null when the process exited or denies the query.</summary>
    private static long? CreationTime(int processId)
    {
        var handle = OpenProcess(ProcessQueryLimitedInformation, false, processId);
        if (handle == 0)
        {
            return null;
        }

        try
        {
            return GetProcessTimes(handle, out var created, out _, out _, out _) ? created : null;
        }
        finally
        {
            CloseHandle(handle);
        }
    }

    [StructLayout(LayoutKind.Sequential, CharSet = CharSet.Unicode)]
    private struct ProcessEntry
    {
        public uint Size;
        public uint Usage;
        public uint ProcessId;
        public nuint DefaultHeapId;
        public uint ModuleId;
        public uint Threads;
        public uint ParentProcessId;
        public int PriorityClassBase;
        public uint Flags;

        [MarshalAs(UnmanagedType.ByValTStr, SizeConst = 260)]
        public string ExeFile;
    }

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern nint CreateToolhelp32Snapshot(uint flags, uint processId);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool Process32FirstW(nint snapshot, ref ProcessEntry entry);

    [DllImport("kernel32.dll", CharSet = CharSet.Unicode, SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool Process32NextW(nint snapshot, ref ProcessEntry entry);

    [DllImport("kernel32.dll", SetLastError = true)]
    private static extern nint OpenProcess(uint access, bool inheritHandle, int processId);

    [DllImport("kernel32.dll", SetLastError = true)]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool GetProcessTimes(nint process, out long creation, out long exit, out long kernel, out long user);

    [DllImport("kernel32.dll")]
    [return: MarshalAs(UnmanagedType.Bool)]
    private static extern bool CloseHandle(nint handle);
}
