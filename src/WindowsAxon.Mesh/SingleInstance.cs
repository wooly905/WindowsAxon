namespace WindowsAxon.Mesh;

/// <summary>Allows one process per name on the computer, across all user sessions.</summary>
public static class SingleInstance
{
    // Kept alive for the process lifetime; Windows releases the mutex when the process exits.
    private static Mutex? _mutex;

    /// <summary>
    /// Returns true when this process holds the name. Waits up to <paramref name="wait"/> for a previous
    /// process to exit, which covers the update restart where the new process starts before the old one ends.
    /// </summary>
    public static bool TryAcquire(string name, TimeSpan wait)
    {
        Mutex mutex;
        try
        {
            mutex = new Mutex(false, $@"Global\{name}");
        }
        catch (UnauthorizedAccessException)
        {
            // Another account (for example the Hub service under LocalSystem) owns the mutex.
            return false;
        }

        bool acquired;
        try
        {
            acquired = mutex.WaitOne(wait);
        }
        catch (AbandonedMutexException)
        {
            // The previous owner exited without releasing it; this process owns it now.
            acquired = true;
        }

        if (!acquired)
        {
            mutex.Dispose();

            return false;
        }

        _mutex = mutex;

        return true;
    }
}
