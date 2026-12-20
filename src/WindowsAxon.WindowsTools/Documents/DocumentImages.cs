using System.IO.Compression;
using Microsoft.Extensions.AI;
using UglyToad.PdfPig;
using Windows.Graphics.Imaging;
using Windows.Storage.Streams;

namespace WindowsAxon.WindowsTools.Documents;

internal static class DocumentImages
{
    public static async Task<(List<DataContent> Images, int Skipped, int Next)> ReadAsync(
        string path, IReadOnlyList<DocumentImage> images, int start, CancellationToken cancellationToken)
    {
        var result = new List<DataContent>();
        var skipped = 0;
        var index = start - 1;
        using var pdf = Path.GetExtension(path).Equals(".pdf", StringComparison.OrdinalIgnoreCase) ? PdfDocument.Open(path) : null;
        using var zip = pdf is null ? ZipFile.OpenRead(path) : null;
        for (; index < images.Count && result.Count < 5; index++)
        {
            cancellationToken.ThrowIfCancellationRequested();
            try
            {
                var reference = images[index];
                byte[] bytes;
                if (pdf is not null)
                {
                    var image = pdf.GetPage(reference.Page).GetImages().ElementAt(reference.Index);
                    var raw = image.RawBytes.ToArray();
                    if (raw.Length >= 2 && raw[0] == 0xff && raw[1] == 0xd8)
                    {
                        bytes = raw;
                    }
                    else if (!image.TryGetPng(out bytes!))
                    {
                        skipped++;
                        continue;
                    }
                }
                else
                {
                    var extension = Path.GetExtension(reference.Location);
                    if (extension.Equals(".emf", StringComparison.OrdinalIgnoreCase) || extension.Equals(".wmf", StringComparison.OrdinalIgnoreCase))
                    {
                        skipped++;
                        continue;
                    }
                    var entry = zip!.GetEntry(reference.Location) ?? throw new InvalidDataException();
                    using var source = entry.Open();
                    using var buffer = new MemoryStream();
                    await source.CopyToAsync(buffer, cancellationToken);
                    bytes = buffer.ToArray();
                }
                result.Add(new DataContent(await PngAsync(bytes), "image/png"));
            }
            catch (OperationCanceledException)
            {
                throw;
            }
            catch (Exception)
            {
                skipped++;
            }
        }
        return (result, skipped, index < images.Count ? index + 1 : 0);
    }

    private static async Task<byte[]> PngAsync(byte[] bytes)
    {
        using var input = new InMemoryRandomAccessStream();
        using (var writer = new DataWriter(input.GetOutputStreamAt(0)))
        {
            writer.WriteBytes(bytes);
            await writer.StoreAsync();
            await writer.FlushAsync();
        }
        var decoder = await BitmapDecoder.CreateAsync(input);
        var scale = Math.Min(1.0, 1568.0 / Math.Max(decoder.PixelWidth, decoder.PixelHeight));
        var transform = new BitmapTransform
        {
            ScaledWidth = Math.Max(1, (uint)Math.Round(decoder.PixelWidth * scale)),
            ScaledHeight = Math.Max(1, (uint)Math.Round(decoder.PixelHeight * scale)),
            InterpolationMode = BitmapInterpolationMode.Fant
        };
        var pixels = await decoder.GetPixelDataAsync(BitmapPixelFormat.Bgra8,
                                                     BitmapAlphaMode.Straight,
                                                     transform,
                                                     ExifOrientationMode.RespectExifOrientation,
                                                     ColorManagementMode.DoNotColorManage);
        using var output = new InMemoryRandomAccessStream();
        var encoder = await BitmapEncoder.CreateAsync(BitmapEncoder.PngEncoderId, output);
        encoder.SetPixelData(BitmapPixelFormat.Bgra8,
                             BitmapAlphaMode.Straight,
                             transform.ScaledWidth,
                             transform.ScaledHeight,
                             96,
                             96,
                             pixels.DetachPixelData());

        await encoder.FlushAsync();
        var png = new byte[output.Size];
        using var reader = new DataReader(output.GetInputStreamAt(0));
        await reader.LoadAsync((uint)png.Length);
        reader.ReadBytes(png);

        return png;
    }
}
