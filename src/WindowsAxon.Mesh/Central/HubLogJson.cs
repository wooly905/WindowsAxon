using System.Text.Encodings.Web;
using System.Text.Json;

namespace WindowsAxon.Mesh.Central;

/// <summary>JSON settings and helpers shared by the node log spool and the hub log store.</summary>
public static class HubLogJson
{
    /// <summary>
    /// Keeps non-ASCII text, such as Chinese chat text, readable in the JSONL files.
    /// The files are never embedded in HTML, so relaxed escaping is safe here.
    /// </summary>
    public static readonly JsonSerializerOptions Options = new(MeshEnvelope.JsonOptions)
    {
        Encoder = JavaScriptEncoder.UnsafeRelaxedJsonEscaping,
    };

    /// <summary>Parses one JSONL line, or returns null for a blank or damaged line.</summary>
    public static T? TryParseLine<T>(string line) where T : class
    {
        if (string.IsNullOrWhiteSpace(line))
        {
            return null;
        }

        try
        {
            return JsonSerializer.Deserialize<T>(line, Options);
        }
        catch (JsonException)
        {
            // A crash can leave a partial last line.
            return null;
        }
    }

    /// <summary>True when a property name, or a decoded value in the element, contains the text.</summary>
    public static bool ContainsText(JsonElement element, string text)
    {
        ArgumentNullException.ThrowIfNull(text);

        switch (element.ValueKind)
        {
            case JsonValueKind.Object:
                foreach (var property in element.EnumerateObject())
                {
                    if (property.Name.Contains(text, StringComparison.OrdinalIgnoreCase)
                        || ContainsText(property.Value, text))
                    {
                        return true;
                    }
                }

                return false;

            case JsonValueKind.Array:
                foreach (var item in element.EnumerateArray())
                {
                    if (ContainsText(item, text))
                    {
                        return true;
                    }
                }

                return false;

            case JsonValueKind.String:
                return element.GetString()!.Contains(text, StringComparison.OrdinalIgnoreCase);

            case JsonValueKind.Undefined:
                return false;

            default:
                return element.GetRawText().Contains(text, StringComparison.OrdinalIgnoreCase);
        }
    }
}
