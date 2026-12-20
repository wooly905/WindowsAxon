using System.Globalization;
using System.Text;
using DocumentFormat.OpenXml.Packaging;
using DocumentFormat.OpenXml;
using UglyToad.PdfPig;
using UglyToad.PdfPig.DocumentLayoutAnalysis.TextExtractor;
using UglyToad.PdfPig.Outline;
using W = DocumentFormat.OpenXml.Wordprocessing;
using P = DocumentFormat.OpenXml.Presentation;
using S = DocumentFormat.OpenXml.Spreadsheet;
using A = DocumentFormat.OpenXml.Drawing;

namespace WindowsAxon.WindowsTools.Documents;

internal static class DocumentParser
{
    public static DocumentIndex Parse(string path, CancellationToken cancellationToken)
    {
        var info = new FileInfo(path);

        if (!info.Extension.Equals(".pdf", StringComparison.OrdinalIgnoreCase))
        {
            using var stream = File.OpenRead(path);
            Span<byte> signature = stackalloc byte[8];

            if (stream.Read(signature) == 8 && signature.SequenceEqual(new byte[] { 0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1 }))
            {
                throw new DocumentEncryptedException("Password-protected or legacy Office files are not supported.");
            }
        }

        var length = info.Length;
        var lastWrite = info.LastWriteTimeUtc;
        var sections = info.Extension.ToLowerInvariant() switch
        {
            ".pdf" => Pdf(path, cancellationToken),
            ".docx" => Word(path, cancellationToken),
            ".pptx" => PowerPoint(path, cancellationToken),
            ".xlsx" => Excel(path, cancellationToken),
            _ => throw new ArgumentException("Only PDF and OpenXml (.docx, .pptx, .xlsx) files are supported.")
        };

        return new DocumentIndex(path, length, lastWrite, sections);
    }

    private static DocumentSection Section(string heading, string text, List<DocumentImage>? images = null) =>
        new(heading, DocumentChunker.Split(text), images ?? [], text.Length);

    private static List<DocumentSection> Pdf(string path, CancellationToken cancellationToken)
    {
        using var document = PdfDocument.Open(path);

        if (document.IsEncrypted)
        {
            throw new DocumentEncryptedException("Encrypted PDF files are not supported.");
        }

        var bookmarks = document.TryGetBookmarks(out var found)
            ? found.GetNodes().OfType<DocumentBookmarkNode>()
                .Where(node => node.PageNumber > 0 && node.PageNumber <= document.NumberOfPages)
                .OrderBy(node => node.PageNumber).ToArray()
            : [];
        var sections = new List<DocumentSection>();
        var text = new StringBuilder();
        var heading = "Document";
        var images = new List<DocumentImage>();
        var hasBookmark = false;

        for (var pageNumber = 1; pageNumber <= document.NumberOfPages; pageNumber++)
        {
            cancellationToken.ThrowIfCancellationRequested();

            if (bookmarks.Length == 0)
            {
                if (text.Length > 0)
                {
                    sections.Add(Section(heading, text.ToString(), images));
                    text.Clear();
                    images = [];
                }
                heading = $"Section {sections.Count + 1}";
            }

            var page = document.GetPage(pageNumber);
            var content = ContentOrderTextExtractor.GetText(page);
            content = string.IsNullOrWhiteSpace(content) ? "(no text layer; scanned image?)" : content;
            var words = page.GetWords().ToArray();
            var wordPositions = new List<(UglyToad.PdfPig.Content.Word Word, int Position)>();
            var searchFrom = 0;

            foreach (var word in words)
            {
                var position = content.IndexOf(word.Text, searchFrom, StringComparison.Ordinal);

                if (position < 0)
                {
                    continue;
                }

                wordPositions.Add((word, position));
                searchFrom = position + word.Text.Length;
            }

            var markers = new List<(int Position, string? Heading, DocumentImage? Image)>();

            foreach (var bookmark in bookmarks.Where(node => node.PageNumber == pageNumber))
            {
                var top = bookmark.Destination.Coordinates.Top;
                var position = top is null ? 0 : wordPositions
                    .Where(word => word.Word.BoundingBox.Top <= top.Value)
                    .Select(word => (int?)word.Position).FirstOrDefault() ?? content.Length;
                markers.Add((position, bookmark.Title, null));
            }

            var imageIndex = 0;

            foreach (var image in page.GetImages())
            {
                var box = image.BoundingBox;
                var nearest = wordPositions.OrderBy(word => Math.Abs(word.Word.BoundingBox.Bottom - box.Top)).FirstOrDefault();
                var markerPosition = nearest.Word is null ? content.Length
                    : nearest.Word.BoundingBox.Bottom >= box.Top ? nearest.Position + nearest.Word.Text.Length : nearest.Position;
                markers.Add((markerPosition, null, new DocumentImage("pdf", pageNumber, imageIndex++)));
            }

            var cursor = 0;

            foreach (var marker in markers.OrderBy(marker => marker.Position).ThenBy(marker => marker.Heading is null ? 1 : 0))
            {
                text.Append(content.AsSpan(cursor, marker.Position - cursor));
                cursor = marker.Position;

                if (marker.Heading is not null)
                {
                    if (text.Length > 0 || hasBookmark)
                    {
                        sections.Add(Section(heading, text.ToString(), images));
                        text.Clear();
                        images = [];
                    }
                    heading = marker.Heading;
                    hasBookmark = true;
                }
                else if (marker.Image is not null)
                {
                    images.Add(marker.Image);
                    text.Append($"\n[image {images.Count}]\n");
                }
            }
            text.AppendLine(content[cursor..]);
        }

        if (text.Length > 0 || hasBookmark)
        {
            sections.Add(Section(heading, text.ToString(), images));
        }

        return sections;
    }

    private static List<DocumentSection> Word(string path, CancellationToken cancellationToken)
    {
        using var document = WordprocessingDocument.Open(path, false);
        var main = document.MainDocumentPart ?? throw new InvalidDataException();
        var body = main.Document?.Body ?? throw new InvalidDataException();
        var sections = new List<DocumentSection>();
        var heading = "Document";
        var text = new StringBuilder();
        var images = new List<DocumentImage>();
        foreach (var child in body.ChildElements)
        {
            cancellationToken.ThrowIfCancellationRequested();
            if (child is W.Paragraph paragraph)
            {
                var style = paragraph.ParagraphProperties?.ParagraphStyleId?.Val?.Value;
                if (style is not null && (style.Equals("Heading1", StringComparison.OrdinalIgnoreCase)
                    || style.Equals("Heading2", StringComparison.OrdinalIgnoreCase)
                    || style.Equals("Heading3", StringComparison.OrdinalIgnoreCase)))
                {
                    if (text.Length > 0)
                    {
                        sections.Add(Section(heading, text.ToString(), images));
                        text.Clear();
                        images = [];
                    }
                    heading = paragraph.InnerText;
                }
                AppendWordContent(paragraph, main, text, images);
                text.AppendLine();
            }
            else if (child is W.Table table)
            {
                foreach (var row in table.Elements<W.TableRow>())
                {
                    var first = true;
                    foreach (var cell in row.Elements<W.TableCell>())
                    {
                        if (!first)
                            text.Append('\t');
                        AppendWordContent(cell, main, text, images);
                        first = false;
                    }
                    text.AppendLine();
                }
            }
        }
        foreach (var part in main.HeaderParts)
        {
            text.AppendLine("Header: " + part.Header?.InnerText);
        }
        foreach (var part in main.FooterParts)
        {
            text.AppendLine("Footer: " + part.Footer?.InnerText);
        }
        if (main.FootnotesPart?.Footnotes is { } footnotes)
        {
            text.AppendLine("Footnotes: " + footnotes.InnerText);
        }
        if (text.Length > 0 || sections.Count == 0)
        {
            sections.Add(Section(heading, text.ToString(), images));
        }
        return sections;
    }

    private static void AppendWordContent(OpenXmlElement root, MainDocumentPart part, StringBuilder text, List<DocumentImage> images)
    {
        foreach (var child in root.ChildElements)
        {
            if (child is W.Drawing)
            {
                AppendImages(child, part, text, images, inline: true);
            }
            else if (child is W.Text value)
            {
                text.Append(value.Text);
            }
            else if (child is W.TabChar)
            {
                text.Append('\t');
            }
            else if (child is W.Break or W.CarriageReturn)
            {
                text.AppendLine();
            }
            else
            {
                AppendWordContent(child, part, text, images);
            }
        }
    }

    private static List<DocumentSection> PowerPoint(string path, CancellationToken cancellationToken)
    {
        using var document = PresentationDocument.Open(path, false);
        var part = document.PresentationPart ?? throw new InvalidDataException();
        var sections = new List<DocumentSection>();
        foreach (var slideId in part.Presentation?.SlideIdList?.Elements<P.SlideId>() ?? [])
        {
            cancellationToken.ThrowIfCancellationRequested();
            var slide = (SlidePart)part.GetPartById(slideId.RelationshipId!);
            var text = new StringBuilder();
            var slideContent = slide.Slide ?? throw new InvalidDataException();
            var images = new List<DocumentImage>();

            if (slideContent.CommonSlideData?.ShapeTree is { } shapeTree)
            {
                AppendSlideContent(shapeTree, slide, text, images);
            }

            if (slide.NotesSlidePart?.NotesSlide is { } notes)
            {
                text.AppendLine("Notes: " + notes.InnerText);
            }

            var shapes = slideContent.Descendants<P.Shape>().ToArray();
            var title = shapes.FirstOrDefault(shape =>
            {
                var type = shape.NonVisualShapeProperties?.ApplicationNonVisualDrawingProperties?.GetFirstChild<P.PlaceholderShape>()?.Type?.Value;
                return type == P.PlaceholderValues.Title || type == P.PlaceholderValues.CenteredTitle;
            });

            var heading = (title ?? shapes.FirstOrDefault())?.TextBody?.InnerText;
            sections.Add(Section(string.IsNullOrWhiteSpace(heading) ? $"Slide {sections.Count + 1}" : heading, text.ToString(), images));
        }

        return sections;
    }

    private static void AppendSlideContent(OpenXmlElement root, SlidePart slide, StringBuilder text, List<DocumentImage> images)
    {
        foreach (var child in root.ChildElements)
        {
            if (child.LocalName == "grpSp")
            {
                AppendSlideContent(child, slide, text, images);
            }
            else if (child.LocalName is "sp" or "graphicFrame" or "pic")
            {
                foreach (var paragraph in child.Descendants<A.Paragraph>())
                {
                    text.AppendLine(paragraph.InnerText);
                }

                AppendImages(child, slide, text, images);
            }
        }
    }

    private static List<DocumentSection> Excel(string path, CancellationToken cancellationToken)
    {
        using var document = SpreadsheetDocument.Open(path, false);
        var workbook = document.WorkbookPart ?? throw new InvalidDataException();
        var shared = workbook.SharedStringTablePart?.SharedStringTable?.Elements<S.SharedStringItem>().Select(item => item.InnerText).ToArray() ?? [];
        var sections = new List<DocumentSection>();
        foreach (var sheet in workbook.Workbook?.Sheets?.Elements<S.Sheet>() ?? [])
        {
            cancellationToken.ThrowIfCancellationRequested();
            var worksheet = (WorksheetPart)workbook.GetPartById(sheet.Id!);
            var images = new List<DocumentImage>();
            var rows = new List<string>();
            var drawings = worksheet.DrawingsPart;
            var anchors = drawings?.WorksheetDrawing?.ChildElements
                .Select(anchor => (Row: AnchorRow(anchor), Anchor: anchor))
                .OrderBy(item => item.Row).ToArray() ?? [];
            var anchorIndex = 0;
            uint previousRow = 0;

            foreach (var row in worksheet.Worksheet?.Descendants<S.Row>() ?? [])
            {
                cancellationToken.ThrowIfCancellationRequested();
                var rowNumber = row.RowIndex?.Value ?? previousRow + 1;
                while (anchorIndex < anchors.Length && anchors[anchorIndex].Row < rowNumber)
                {
                    var marker = new StringBuilder();
                    AppendImages(anchors[anchorIndex++].Anchor, drawings!, marker, images);
                    if (marker.Length > 0)
                    {
                        rows.Add(marker.ToString().TrimEnd('\r', '\n'));
                    }
                }
                var cells = new List<string>();
                foreach (var cell in row.Elements<S.Cell>())
                {
                    var column = Column(cell.CellReference?.Value);
                    while (column > cells.Count)
                    {
                        cells.Add("");
                    }

                    cells.Add(CellValue(cell, shared, workbook));
                }

                var line = new StringBuilder(string.Join('\t', cells));

                while (anchorIndex < anchors.Length && anchors[anchorIndex].Row == rowNumber)
                {
                    line.Append('\t');
                    AppendImages(anchors[anchorIndex++].Anchor, drawings!, line, images, inline: true);
                }
                rows.Add(line.ToString());
                previousRow = rowNumber;
            }

            var header = rows.FirstOrDefault() ?? "";

            while (anchorIndex < anchors.Length)
            {
                var marker = new StringBuilder();
                AppendImages(anchors[anchorIndex++].Anchor, drawings!, marker, images);

                if (marker.Length > 0)
                {
                    rows.Add(marker.ToString().TrimEnd('\r', '\n'));
                }
            }

            var chunks = SheetChunks(rows, header);
            var sheetName = sheet.Name?.Value ?? $"Sheet {sections.Count + 1}";
            sections.Add(new DocumentSection(string.IsNullOrWhiteSpace(header) ? sheetName : $"{sheetName}: {header}", chunks, images,
                rows.Sum(row => row.Length) + Math.Max(0, rows.Count - 1)));
        }
        return sections;
    }

    private static uint AnchorRow(OpenXmlElement anchor)
    {
        var from = anchor.ChildElements.FirstOrDefault(child => child.LocalName == "from");
        var row = from?.ChildElements.FirstOrDefault(child => child.LocalName == "row")?.InnerText;
        return uint.TryParse(row, out var value) && value < uint.MaxValue ? value + 1 : uint.MaxValue;
    }

    private static List<string> SheetChunks(List<string> rows, string header)
    {
        var chunks = new List<string>();
        var text = string.Join('\n', rows);
        var prefixLength = header.Length > 250 && char.IsHighSurrogate(header[249]) && char.IsLowSurrogate(header[250]) ? 249 : 250;
        var prefix = header.Length > 250 ? header[..prefixLength] + "…\n" : header + "\n";

        while (text.Length > 0)
        {
            var currentPrefix = chunks.Count == 0 || header.Length == 0 ? "" : prefix;
            var take = Math.Min(DocumentChunker.MaxChunkLength - currentPrefix.Length, text.Length);

            if (take < text.Length)
            {
                var boundary = text.LastIndexOf('\n', take - 1, take);
                if (boundary > take / 2)
                {
                    take = boundary + 1;
                }
                else if (char.IsHighSurrogate(text[take - 1]) && char.IsLowSurrogate(text[take]))
                {
                    take--;
                }
            }
            chunks.Add(currentPrefix + text[..take]);
            text = text[take..];
        }

        if (chunks.Count == 0)
        {
            chunks.Add("");
        }

        return chunks;
    }

    private static int Column(string? reference)
    {
        var result = 0;
        foreach (var c in reference ?? "")
        {
            if (c is < 'A' or > 'Z')
            {
                break;
            }

            result = result * 26 + c - 'A' + 1;

            if (result > 16384)
            {
                throw new InvalidDataException();
            }
        }

        return Math.Max(0, result - 1);
    }

    private static string CellValue(S.Cell cell, string[] shared, WorkbookPart workbook)
    {
        var value = cell.CellValue?.Text ?? cell.InlineString?.InnerText ?? "";
        if (cell.DataType?.Value == S.CellValues.SharedString && int.TryParse(value, out var index) && index >= 0 && index < shared.Length)
        {
            return shared[index];
        }
        if (cell.StyleIndex is not null && workbook.WorkbookStylesPart?.Stylesheet?.CellFormats is { } formats)
        {
            var format = formats.Elements<S.CellFormat>().ElementAtOrDefault((int)cell.StyleIndex.Value);
            if (format?.NumberFormatId?.Value is >= 14 and <= 22
                && double.TryParse(value, NumberStyles.Float, CultureInfo.InvariantCulture, out var date))
            {
                var offset = workbook.Workbook?.WorkbookProperties?.Date1904?.Value == true ? 1462 : date < 60 ? 1 : 0;
                try
                {
                    return DateTime.FromOADate(date + offset).ToString("yyyy-MM-ddTHH:mm:ss", CultureInfo.InvariantCulture);
                }
                catch (ArgumentException)
                { }
            }
        }
        return value;
    }

    private static void AppendImages(OpenXmlElement root, OpenXmlPart part, StringBuilder text, List<DocumentImage> images, bool inline = false)
    {
        foreach (var blip in root.Descendants<A.Blip>())
        {
            var relationship = blip.Embed?.Value;
            if (relationship is null || !part.TryGetPartById(relationship, out var imagePart) || imagePart is not ImagePart)
            {
                continue;
            }

            var parent = blip.Ancestors().FirstOrDefault(element => element.LocalName is "drawing" or "twoCellAnchor" or "oneCellAnchor" or "absoluteAnchor")
                ?? blip.Ancestors().FirstOrDefault(element => element.LocalName == "pic");
            var description = parent?.Descendants().FirstOrDefault(element => element.LocalName is "docPr" or "cNvPr")?.GetAttribute("descr", "").Value;
            images.Add(new DocumentImage(imagePart.Uri.OriginalString.TrimStart('/')));
            var marker = string.IsNullOrWhiteSpace(description) ? $"[image {images.Count}]" : $"[image {images.Count}: {description}]";

            if (inline)
            {
                text.Append(marker);
            }
            else
            {
                text.AppendLine(marker);
            }
        }
    }
}

internal sealed class DocumentEncryptedException(string message) : Exception(message);
