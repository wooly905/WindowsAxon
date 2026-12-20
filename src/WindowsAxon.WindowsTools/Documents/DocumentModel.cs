namespace WindowsAxon.WindowsTools.Documents;

internal sealed record DocumentIndex(string Path, long Length, DateTime LastWriteTimeUtc, List<DocumentSection> Sections);

internal sealed record DocumentImage(string Location, int Page = 0, int Index = 0);

internal sealed record DocumentSection(string Heading, List<string> Chunks, List<DocumentImage> Images, int Length)
{
    public int ImageCount => Images.Count;
}

internal static class DocumentChunker
{
    public const int MaxChunkLength = 1000;

    public static List<string> Split(string text)
    {
        var chunks = new List<string>();

        while (text.Length > MaxChunkLength)
        {
            var length = text.LastIndexOf('\n', MaxChunkLength - 1, MaxChunkLength);

            if (length < MaxChunkLength / 2)
            {
                length = MaxChunkLength;

                if (char.IsHighSurrogate(text[length - 1]) && char.IsLowSurrogate(text[length]))
                {
                    length--;
                }
            }
            else
            {
                length++;
            }

            chunks.Add(text[..length]);
            text = text[length..];
        }

        if (text.Length > 0 || chunks.Count == 0)
        {
            chunks.Add(text);
        }

        return chunks;
    }
}
