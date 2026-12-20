using System.Text;
using Microsoft.Extensions.AI;
using WindowsAxon.Agent.Tools;

namespace WindowsAxon.WindowsTools.Documents;

internal sealed class DocumentTools(string dataFolder, Func<int> contextWindow) : IDisposable
{
    private readonly Lazy<DocumentCache> _cache = new(() => new DocumentCache(dataFolder));

    [Tool(
        "fs_read_document_outline",
        "files",
        "Show numbered sections, headings, lengths and image counts in a PDF, DOCX, PPTX or XLSX. Call this first, then search or read. For a whole-document summary, delegate section ranges and combine the summaries.",
        policyDriven: true,
        timeoutSeconds: 120)]
    public string Outline(string path, CancellationToken cancellationToken = default)
    {
        var document = Load(path, cancellationToken);
        var output = new StringBuilder($"Type: {Path.GetExtension(document.Path)}; sections: {document.Sections.Count}; characters: {document.Sections.Sum(s => s.Length)}\n");
        var shown = 0;
        foreach (var section in document.Sections.Take(200))
        {
            var heading = section.Heading.Length > 160 ? section.Heading[..160] : section.Heading;
            var line = $"{shown + 1}: {heading} ({section.Length} characters, {section.ImageCount} images)\n";

            if (output.Length + line.Length > 5800)
            {
                break;
            }

            output.Append(line);
            shown++;
        }

        if (shown < document.Sections.Count)
        {
            output.AppendLine($"{document.Sections.Count - shown} more sections.");
        }

        return output.ToString();
    }

    [Tool(
        "fs_search_document",
        "files",
        "Search document chunks by keywords. Returns section numbers and headings. Call outline first; then read relevant sections. For a whole-document summary, delegate section ranges and combine the summaries.",
        policyDriven: true,
        timeoutSeconds: 120)]
    public string Search(string path, string query, int top = 5, CancellationToken cancellationToken = default)
    {
        var document = Load(path, cancellationToken);
        var chunks = document.Sections.SelectMany((section, index) => section.Chunks.Select((text, chunk) => (section, index, text, chunk))).ToArray();
        var results = Bm25Index.Search(chunks.Select(chunk => chunk.text).ToArray(), query, top);

        if (results.Count == 0)
        {
            return "No matches. Try different keywords or read the outline.";
        }

        var output = new StringBuilder();
        foreach (var result in results)
        {
            var chunk = chunks[result.Index];
            var heading = chunk.section.Heading.Length > 160 ? chunk.section.Heading[..160] : chunk.section.Heading;
            var entry = $"Section {chunk.index + 1}: {heading}; chunk {chunk.chunk + 1}; score {result.Score:F3}\n{chunk.text}\n";

            if (output.Length + entry.Length > 5900)
            {
                output.AppendLine("More results omitted; narrow the search.");
                break;
            }

            output.Append(entry);
        }

        return output.ToString();
    }

    [Tool(
        "fs_read_document",
        "files",
        "Read numbered document sections after outline or search. Use startChunk to continue. Set includeImages when the answer may be in a figure; use startImage to continue images. Only the latest tool result's images reach the model. For a whole-document summary, delegate ranges and combine summaries.",
        policyDriven: true,
        timeoutSeconds: 120)]
    public async Task<AIContent[]> Read(string path, int section = 1, int count = 1, int startChunk = 1, bool includeImages = false, int startImage = 1, CancellationToken cancellationToken = default)
    {
        var document = Load(path, cancellationToken);
        if (section < 1 || section > document.Sections.Count || count < 1 || startChunk < 1 || startImage < 1)
        {
            throw new ArgumentException("Invalid section, count, startChunk or startImage.");
        }

        if (startChunk > document.Sections[section - 1].Chunks.Count)
        {
            throw new ArgumentException("Invalid startChunk.");
        }

        var budget = (contextWindow() - 6000) / 2;
        if (budget < 1200)
        {
            throw new ArgumentException("Context window is too small to read document chunks.");
        }

        var output = new StringBuilder();
        var imageReferences = new List<DocumentImage>();
        var end = Math.Min((long)section - 1 + count, document.Sections.Count);
        int? nextSection = null, nextChunk = null;

        for (var i = section - 1; i < end; i++)
        {
            cancellationToken.ThrowIfCancellationRequested();
            var item = document.Sections[i];
            var from = i == section - 1 ? startChunk - 1 : 0;
            var heading = item.Heading.Length > 160 ? item.Heading[..160] : item.Heading;
            var header = $"--- section {i + 1}: {heading} ---\n";
            var remaining = string.Concat(item.Chunks.Skip(from));

            if (output.Length > 0 && Tokens(output.ToString()) + Tokens(header + remaining) > budget)
            {
                nextSection = i + 1;
                nextChunk = from + 1;
                break;
            }

            output.Append(header);
            imageReferences.AddRange(item.Images);

            for (var j = from; j < item.Chunks.Count; j++)
            {
                if (Tokens(output.ToString()) + Tokens(item.Chunks[j]) > budget && j > from)
                {
                    nextSection = i + 1;
                    nextChunk = j + 1;
                    break;
                }
                output.Append(item.Chunks[j]);
            }

            if (nextSection is not null)
            {
                break;
            }
        }

        if (nextSection is not null)
        {
            output.AppendLine($"\nnext section={nextSection}, startChunk={nextChunk}");
        }

        if (!includeImages)
        {
            return [new TextContent(output.ToString())];
        }

        List<DataContent> images;
        int skipped, next;

        try
        {
            (images, skipped, next) = await DocumentImages.ReadAsync(document.Path, imageReferences, startImage, cancellationToken);
        }
        catch (OperationCanceledException)
        {
            throw;
        }
        catch (Exception)
        {
            throw new InvalidDataException("Cannot read the document images. The document may have changed or be damaged.");
        }

        output.Append($"\nImages: {images.Count} attached, {skipped} skipped");

        if (next > 0)
        {
            output.Append($"; next startImage={next}");
        }

        return [new TextContent(output.ToString()), .. images];
    }

    private static int Tokens(string text)
    {
        var cjk = text.Count(c => c is >= '\u2e80' and <= '\u9fff' or >= '\uac00' and <= '\ud7af');
        return cjk + (text.Length - cjk + 3) / 4;
    }

    private DocumentIndex Load(string path, CancellationToken cancellationToken)
    {
        try
        {
            return _cache.Value.Get(path, cancellationToken);
        }
        catch (OperationCanceledException)
        {
            throw;
        }
        catch (UnauthorizedAccessException)
        {
            throw new UnauthorizedAccessException("This document cannot be accessed.");
        }
        catch (FileNotFoundException)
        {
            throw new FileNotFoundException("Document not found.");
        }
        catch (DocumentEncryptedException ex)
        {
            throw new InvalidDataException(ex.Message);
        }
        catch (UglyToad.PdfPig.Exceptions.PdfDocumentEncryptedException)
        {
            throw new InvalidDataException("Encrypted PDF files are not supported.");
        }
        catch (ArgumentException)
        {
            throw new ArgumentException("Invalid document path or unsupported format. Only PDF and OpenXml (.docx, .pptx, .xlsx) files are supported.");
        }
        catch (Exception)
        {
            throw new InvalidDataException("Cannot read the document. It may be damaged, encrypted or password-protected.");
        }
    }

    public void Dispose()
    {
        if (_cache.IsValueCreated)
        {
            _cache.Value.Dispose();
        }
    }
}
