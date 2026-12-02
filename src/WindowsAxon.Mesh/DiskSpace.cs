namespace WindowsAxon.Mesh;

internal static class DiskSpace
{
    /// <summary>Throws IOException when the volume holding <paramref name="folder"/> has less than <paramref name="requiredBytes"/> free.</summary>
    public static void EnsureFree(string folder, long requiredBytes)
    {
        long freeBytes;
        try
        {
            freeBytes = new DriveInfo(folder).AvailableFreeSpace;
        }
        catch (ArgumentException)
        {
            // UNC paths have no DriveInfo; let the write itself report a full disk.
            return;
        }

        if (requiredBytes > freeBytes)
        {
            throw new IOException($"Not enough disk space in '{folder}': {requiredBytes:N0} bytes needed, {freeBytes:N0} bytes free.");
        }
    }
}
