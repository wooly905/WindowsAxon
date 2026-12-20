using DocumentFormat.OpenXml;
using DocumentFormat.OpenXml.Packaging;
using UglyToad.PdfPig.Core;
using UglyToad.PdfPig.Fonts.Standard14Fonts;
using UglyToad.PdfPig.Writer;
using WindowsAxon.WindowsTools.Documents;
using A = DocumentFormat.OpenXml.Drawing;
using P = DocumentFormat.OpenXml.Presentation;
using PIC = DocumentFormat.OpenXml.Drawing.Pictures;
using S = DocumentFormat.OpenXml.Spreadsheet;
using W = DocumentFormat.OpenXml.Wordprocessing;
using WP = DocumentFormat.OpenXml.Drawing.Wordprocessing;
using Xdr = DocumentFormat.OpenXml.Drawing.Spreadsheet;

namespace WindowsAxon.Agent.Tests.Tools;

public class DocumentToolsTests
{
    [Fact]
    public async Task Large_word_document_can_be_outlined_searched_and_read()
    {
        var folder = Path.Combine(Path.GetTempPath(), "windowsaxon-document-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(folder);
        var path = Path.Combine(folder, "large.docx");
        var data = new byte[5_500_000];
        new Random(1234).NextBytes(data);
        using (var document = WordprocessingDocument.Create(path, WordprocessingDocumentType.Document))
        {
            var main = document.AddMainDocumentPart();
            main.Document = new W.Document(new W.Body(
                new W.Paragraph(new W.ParagraphProperties(new W.ParagraphStyleId { Val = "Heading1" }), new W.Run(new W.Text("Large fixture"))),
                new W.Paragraph(new W.Run(new W.Text(Convert.ToBase64String(data)))),
                new W.Paragraph(new W.Run(new W.Text("verifiable target needle")))));
        }
        Assert.True(new FileInfo(path).Length > 5 * 1024 * 1024);
        using var tools = new DocumentTools(folder, () => 16384);
        var ct = TestContext.Current.CancellationToken;
        Assert.Contains("Large fixture", tools.Outline(path, ct));
        var search = tools.Search(path, "verifiable target needle", cancellationToken: ct);
        Assert.Contains("verifiable target needle", search);
        var chunkStart = search.IndexOf("; chunk ", StringComparison.Ordinal) + "; chunk ".Length;
        var chunkEnd = search.IndexOf(';', chunkStart);
        var chunk = int.Parse(search[chunkStart..chunkEnd]);
        var read = await tools.Read(path, section: 1, startChunk: chunk, cancellationToken: ct);
        Assert.Contains("verifiable target needle", read.OfType<TextContent>().First().Text);
    }

    [Fact]
    public async Task Pdf_bookmarks_on_the_same_page_create_separate_sections()
    {
        var folder = Path.Combine(Path.GetTempPath(), "windowsaxon-document-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(folder);
        var path = Path.Combine(folder, "bookmarks.pdf");
        File.WriteAllBytes(path, CreateBookmarkedPdf());
        using var tools = new DocumentTools(folder, () => 16384);
        var ct = TestContext.Current.CancellationToken;
        var outline = tools.Outline(path, ct);
        Assert.Contains("1: Alpha", outline);
        Assert.Contains("2: Beta", outline);
        var first = (await tools.Read(path, section: 1, cancellationToken: ct)).OfType<TextContent>().First().Text;
        var second = (await tools.Read(path, section: 2, cancellationToken: ct)).OfType<TextContent>().First().Text;
        Assert.Contains("alpha content", first);
        Assert.DoesNotContain("beta content", first);
        Assert.Contains("beta content", second);
    }

    private static byte[] CreateBookmarkedPdf()
    {
        var content = "BT /F1 12 Tf 20 250 Td (alpha content) Tj 0 -100 Td (beta content) Tj ET";
        string[] objects = [
            "<< /Type /Catalog /Pages 2 0 R /Outlines 6 0 R >>",
            "<< /Type /Pages /Kids [3 0 R] /Count 1 >>",
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 300] /Resources << /Font << /F1 4 0 R >> >> /Contents 5 0 R >>",
            "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica >>",
            $"<< /Length {content.Length} >>\nstream\n{content}\nendstream",
            "<< /Type /Outlines /First 7 0 R /Last 8 0 R /Count 2 >>",
            "<< /Title (Alpha) /Parent 6 0 R /Next 8 0 R /Dest [3 0 R /XYZ null 270 null] >>",
            "<< /Title (Beta) /Parent 6 0 R /Prev 7 0 R /Dest [3 0 R /XYZ null 170 null] >>"
        ];
        using var stream = new MemoryStream();
        void Write(string text) => stream.Write(System.Text.Encoding.ASCII.GetBytes(text));
        Write("%PDF-1.4\n");
        var offsets = new List<long>();
        for (var i = 0; i < objects.Length; i++)
        {
            offsets.Add(stream.Position);
            Write($"{i + 1} 0 obj\n{objects[i]}\nendobj\n");
        }
        var xref = stream.Position;
        Write($"xref\n0 {objects.Length + 1}\n0000000000 65535 f \n");
        foreach (var offset in offsets) Write($"{offset:0000000000} 00000 n \n");
        Write($"trailer\n<< /Size {objects.Length + 1} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n");
        return stream.ToArray();
    }

    [Fact]
    public void Chunks_preserve_text_and_surrogate_pairs()
    {
        var original = new string('a', 999) + "😀" + new string('文', 2200);
        var chunks = DocumentChunker.Split(original);
        Assert.Equal(original, string.Concat(chunks));
        Assert.All(chunks, chunk => Assert.True(chunk.Length <= 1000));
        Assert.All(chunks, chunk => Assert.False(char.IsHighSurrogate(chunk[^1])));
    }

    [Fact]
    public async Task Pdf_presentation_and_spreadsheet_are_searchable()
    {
        var folder = Path.Combine(Path.GetTempPath(), "windowsaxon-document-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(folder);
        var pdf = Path.Combine(folder, "example.pdf");
        var builder = new PdfDocumentBuilder();
        var font = builder.AddStandard14Font(Standard14Font.Helvetica);
        var firstPage = builder.AddPage(300, 300);
        firstPage.AddText("first page search", 12, new PdfPoint(20, 250), font);
        firstPage.AddPng(Convert.FromBase64String("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC"), new PdfRectangle(20, 20, 80, 80));
        builder.AddPage(300, 300).AddText("second page search", 12, new PdfPoint(20, 250), font);
        File.WriteAllBytes(pdf, builder.Build());

        var pptx = Path.Combine(folder, "example.pptx");
        using (var presentation = PresentationDocument.Create(pptx, PresentationDocumentType.Presentation))
        {
            var part = presentation.AddPresentationPart();
            var slide = part.AddNewPart<SlidePart>();
            var slideImage = slide.AddImagePart(ImagePartType.Png);
            using (var stream = slideImage.GetStream())
                stream.Write(Convert.FromBase64String("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC"));
            slide.Slide = new P.Slide(new P.CommonSlideData(new P.ShapeTree(
                new P.Shape(new P.TextBody(new A.Paragraph(new A.Run(new A.Text("presentation search"))))),
                new P.Picture(new P.NonVisualPictureProperties(new P.NonVisualDrawingProperties { Id = 1U, Name = "picture", Description = "slide illustration" }),
                    new P.BlipFill(new A.Blip { Embed = slide.GetIdOfPart(slideImage) })))));
            slide.AddNewPart<NotesSlidePart>().NotesSlide = new P.NotesSlide(new P.CommonSlideData(new P.ShapeTree(
                new P.Shape(new P.TextBody(new A.Paragraph(new A.Run(new A.Text("speaker notes content"))))))));
            part.Presentation = new P.Presentation(new P.SlideIdList(new P.SlideId { Id = 256U, RelationshipId = part.GetIdOfPart(slide) }));
        }

        var xlsx = Path.Combine(folder, "example.xlsx");
        using (var spreadsheet = SpreadsheetDocument.Create(xlsx, SpreadsheetDocumentType.Workbook))
        {
            var workbook = spreadsheet.AddWorkbookPart();
            var worksheet = workbook.AddNewPart<WorksheetPart>();
            worksheet.Worksheet = new S.Worksheet(new S.SheetData(new S.Row(
                new S.Cell { CellReference = "A1", DataType = S.CellValues.SharedString, CellValue = new S.CellValue("0") },
                new S.Cell { CellReference = "C1", CellValue = new S.CellValue("42") },
                new S.Cell { CellReference = "D1", StyleIndex = 1, CellValue = new S.CellValue("45000") })));
            var drawings = worksheet.AddNewPart<DrawingsPart>();
            var image = drawings.AddImagePart(ImagePartType.Png);
            using (var stream = image.GetStream())
                stream.Write(Convert.FromBase64String("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC"));
            drawings.WorksheetDrawing = new Xdr.WorksheetDrawing(new Xdr.TwoCellAnchor(
                new Xdr.FromMarker(new Xdr.RowId("0")),
                new Xdr.Picture(new Xdr.NonVisualPictureProperties(new Xdr.NonVisualDrawingProperties { Id = 1U, Name = "chart", Description = "sales diagram" }),
                    new Xdr.BlipFill(new A.Blip { Embed = drawings.GetIdOfPart(image) }))));
            worksheet.Worksheet.Append(new S.Drawing { Id = worksheet.GetIdOfPart(drawings) });
            workbook.AddNewPart<SharedStringTablePart>().SharedStringTable = new S.SharedStringTable(new S.SharedStringItem(new S.Text("spreadsheet search")));
            workbook.AddNewPart<WorkbookStylesPart>().Stylesheet = new S.Stylesheet(new S.CellFormats(
                new S.CellFormat { NumberFormatId = 0 }, new S.CellFormat { NumberFormatId = 14 }));
            workbook.Workbook = new S.Workbook(new S.Sheets(new S.Sheet { Name = "Inventory", SheetId = 1, Id = workbook.GetIdOfPart(worksheet) }));
        }

        using var tools = new DocumentTools(folder, () => 16384);
        var ct = TestContext.Current.CancellationToken;
        Assert.Contains("sections: 2", tools.Outline(pdf, ct));
        Assert.Contains("1 images", tools.Outline(pdf, ct));
        Assert.Single((await tools.Read(pdf, includeImages: true, cancellationToken: ct)).OfType<DataContent>());
        Assert.Contains("second page", tools.Search(pdf, "second", cancellationToken: ct));
        Assert.Contains("presentation search", tools.Search(pptx, "presentation", cancellationToken: ct));
        Assert.Contains("speaker notes content", tools.Search(pptx, "speaker notes", cancellationToken: ct));
        Assert.Contains("image 1: slide illustration", tools.Search(pptx, "illustration", cancellationToken: ct));
        Assert.Single((await tools.Read(pptx, includeImages: true, cancellationToken: ct)).OfType<DataContent>());
        Assert.Contains("spreadsheet search\t\t42", tools.Search(xlsx, "spreadsheet", cancellationToken: ct));
        Assert.Contains("2023-03-15", tools.Search(xlsx, "spreadsheet", cancellationToken: ct));
        Assert.Contains("image 1: sales diagram", tools.Search(xlsx, "sales", cancellationToken: ct));
        Assert.Single((await tools.Read(xlsx, includeImages: true, cancellationToken: ct)).OfType<DataContent>());
    }

    [Fact]
    public async Task Word_outline_search_read_and_image_continuation()
    {
        var folder = Path.Combine(Path.GetTempPath(), "windowsaxon-document-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(folder);
        var path = Path.Combine(folder, "example.docx");
        CreateWord(path);
        using var tools = new DocumentTools(folder, () => 8400);

        var outline = tools.Outline(path, TestContext.Current.CancellationToken);
        Assert.Contains("Architecture", outline);
        Assert.Contains("6 images", outline);
        Assert.Contains("image 1: diagram", tools.Search(path, "diagram", cancellationToken: TestContext.Current.CancellationToken));

        var first = await tools.Read(path, section: 1, includeImages: true, cancellationToken: TestContext.Current.CancellationToken);
        Assert.Equal(5, first.OfType<DataContent>().Count());
        Assert.Contains("next startImage=6", first.OfType<TextContent>().First().Text);
        var second = await tools.Read(path, section: 1, includeImages: true, startImage: 6, cancellationToken: TestContext.Current.CancellationToken);
        Assert.Single(second.OfType<DataContent>());
        Assert.Contains("next section=1, startChunk=", first.OfType<TextContent>().First().Text);
        var chunk2 = await tools.Read(path, section: 1, startChunk: 2, cancellationToken: TestContext.Current.CancellationToken);
        Assert.Contains("next section=1, startChunk=", chunk2.OfType<TextContent>().First().Text);
    }

    [Fact]
    public void Cache_refreshes_after_document_changes()
    {
        var folder = Path.Combine(Path.GetTempPath(), "windowsaxon-document-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(folder);
        var path = Path.Combine(folder, "example.docx");
        CreateWord(path);
        using var tools = new DocumentTools(folder, () => 16384);
        Assert.Contains("Architecture", tools.Outline(path, TestContext.Current.CancellationToken));
        using (var doc = WordprocessingDocument.Open(path, true))
        {
            doc.MainDocumentPart!.Document!.Body!.AppendChild(new W.Paragraph(new W.Run(new W.Text("new search phrase"))));
        }
        Assert.Contains("new search phrase", tools.Search(path, "phrase", cancellationToken: TestContext.Current.CancellationToken));
        Assert.Throws<ArgumentException>(() => tools.Outline(Path.ChangeExtension(path, ".txt"), TestContext.Current.CancellationToken));
    }

    [Fact]
    public void Cache_cleanup_keeps_active_conversations_and_original_document()
    {
        var folder = Path.Combine(Path.GetTempPath(), "windowsaxon-document-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(folder);
        var path = Path.Combine(folder, "example.docx");
        CreateWord(path);
        var cacheRoot = Path.Combine(folder, "document-cache");
        var abandoned = Path.Combine(cacheRoot, Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(abandoned);
        File.WriteAllText(Path.Combine(abandoned, "cached.json"), "old content");

        var tools = new DocumentTools(folder, () => 16384);
        tools.Outline(path, TestContext.Current.CancellationToken);
        var active = Directory.GetDirectories(cacheRoot).Single(directory => directory != abandoned);
        DocumentCache.ClearAbandoned(folder);
        Assert.False(Directory.Exists(abandoned));
        Assert.True(Directory.Exists(active));
        tools.Dispose();
        Assert.False(Directory.Exists(active));
        Assert.True(File.Exists(path));
    }

    [Fact]
    public void Spreadsheet_chunks_repeat_the_header()
    {
        var folder = Path.Combine(Path.GetTempPath(), "windowsaxon-document-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(folder);
        var path = Path.Combine(folder, "large.xlsx");
        using (var spreadsheet = SpreadsheetDocument.Create(path, SpreadsheetDocumentType.Workbook))
        {
            var workbook = spreadsheet.AddWorkbookPart();
            var worksheet = workbook.AddNewPart<WorksheetPart>();
            var data = new S.SheetData();
            data.Append(new S.Row(new S.Cell { DataType = S.CellValues.InlineString, InlineString = new S.InlineString(new S.Text("Column heading")) }));
            for (var i = 0; i < 200; i++)
                data.Append(new S.Row(new S.Cell { DataType = S.CellValues.InlineString, InlineString = new S.InlineString(new S.Text($"data row {i}")) }));
            worksheet.Worksheet = new S.Worksheet(data);
            workbook.Workbook = new S.Workbook(new S.Sheets(new S.Sheet { Name = "Data", SheetId = 1, Id = workbook.GetIdOfPart(worksheet) }));
        }
        var section = Assert.Single(DocumentParser.Parse(path, TestContext.Current.CancellationToken).Sections);
        Assert.True(section.Chunks.Count > 1);
        Assert.All(section.Chunks, chunk => Assert.StartsWith("Column heading", chunk));
        Assert.All(section.Chunks, chunk => Assert.True(chunk.Length <= 1000));
    }

    [Fact]
    public void Rejects_protected_legacy_and_corrupt_documents_without_raw_errors()
    {
        var folder = Path.Combine(Path.GetTempPath(), "windowsaxon-document-test-" + Guid.NewGuid().ToString("N"));
        Directory.CreateDirectory(folder);
        var path = Path.Combine(folder, "protected.docx");
        File.WriteAllBytes(path, [0xd0, 0xcf, 0x11, 0xe0, 0xa1, 0xb1, 0x1a, 0xe1]);
        using var tools = new DocumentTools(folder, () => 16384);
        var ct = TestContext.Current.CancellationToken;
        Assert.Contains("Password-protected", Assert.Throws<InvalidDataException>(() => tools.Outline(path, ct)).Message);
        File.WriteAllText(path, "invalid content");
        Assert.Contains("damaged", Assert.Throws<InvalidDataException>(() => tools.Outline(path, ct)).Message);
        var blocked = Path.Combine(folder, ".ssh", "secret.docx");
        Assert.Throws<UnauthorizedAccessException>(() => tools.Outline(blocked, ct));
    }

    private static void CreateWord(string path)
    {
        using var document = WordprocessingDocument.Create(path, WordprocessingDocumentType.Document);
        var main = document.AddMainDocumentPart();
        var image = main.AddImagePart(ImagePartType.Png);
        using (var stream = image.GetStream())
        {
            var png = Convert.FromBase64String("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGP4z8AAAAMBAQDJ/pLvAAAAAElFTkSuQmCC");
            stream.Write(png);
        }
        var body = new W.Body();
        body.Append(new W.Paragraph(new W.ParagraphProperties(new W.ParagraphStyleId { Val = "Heading1" }), new W.Run(new W.Text("Architecture"))));
        for (var i = 0; i < 6; i++)
        {
            var picture = new W.Drawing(new WP.Inline(
                new WP.DocProperties { Id = (uint)i + 1, Name = "image", Description = i == 0 ? "diagram" : "" },
                new A.Graphic(new A.GraphicData(new PIC.Picture(new PIC.BlipFill(new A.Blip { Embed = main.GetIdOfPart(image) }))))));
            body.Append(new W.Paragraph(new W.Run(picture)));
        }
        body.Append(new W.Paragraph(new W.Run(new W.Text(new string('文', 5000)))));
        main.Document = new W.Document(body);
    }
}
