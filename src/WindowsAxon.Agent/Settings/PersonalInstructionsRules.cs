using System.Text;

namespace WindowsAxon.Agent.Settings;

public static class PersonalInstructionsRules
{
    public const int MaxWeightedLength = 2000;

    /// <summary>Computes the weighted length of text: CJK characters count as 2, other characters count as 1.</summary>
    public static int WeightedLength(string? text)
    {
        if (string.IsNullOrEmpty(text))
        {
            return 0;
        }

        var total = 0;

        foreach (var rune in text.EnumerateRunes())
        {
            total += RuneWeight(rune);
        }

        return total;
    }

    /// <summary>Truncates text from the end so its weighted length does not exceed the limit.</summary>
    public static string Truncate(string text, int maxWeightedLength = MaxWeightedLength)
    {
        ArgumentNullException.ThrowIfNull(text);

        if (maxWeightedLength < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(maxWeightedLength));
        }

        var total = 0;
        var length = 0;

        foreach (var rune in text.EnumerateRunes())
        {
            var weight = RuneWeight(rune);

            if (total + weight > maxWeightedLength)
            {
                return text[..length];
            }

            total += weight;
            length += rune.Utf16SequenceLength;
        }

        return text;
    }

    /// <summary>Clips only the newly inserted slice of an edit so existing text outside the edit is preserved.</summary>
    public static (string Text, int CaretIndex) ClampEdit(string previousText,
                                                          string nextText,
                                                          int maxWeightedLength = MaxWeightedLength,
                                                          int? selectionStart = null)
    {
        ArgumentNullException.ThrowIfNull(previousText);
        ArgumentNullException.ThrowIfNull(nextText);

        if (maxWeightedLength < 0)
        {
            throw new ArgumentOutOfRangeException(nameof(maxWeightedLength));
        }

        if (WeightedLength(nextText) <= maxWeightedLength)
        {
            return (nextText, nextText.Length);
        }

        if (WeightedLength(previousText) > maxWeightedLength)
        {
            var fallback = Truncate(nextText, maxWeightedLength);

            return (fallback, fallback.Length);
        }

        var prefixLimit = Math.Min(previousText.Length, nextText.Length);
        var prefixLength = 0;

        while (prefixLength < prefixLimit && previousText[prefixLength] == nextText[prefixLength])
        {
            prefixLength++;
        }

        if (selectionStart is >= 0 && prefixLength > selectionStart.Value)
        {
            prefixLength = selectionStart.Value;
        }

        if (prefixLength > 0 && char.IsHighSurrogate(previousText[prefixLength - 1]))
        {
            prefixLength--;
        }

        var suffixLimit = Math.Min(previousText.Length - prefixLength, nextText.Length - prefixLength);
        var suffixLength = 0;

        while (suffixLength < suffixLimit
               && previousText[previousText.Length - 1 - suffixLength] == nextText[nextText.Length - 1 - suffixLength])
        {
            suffixLength++;
        }

        if (suffixLength > 0 && char.IsLowSurrogate(previousText[previousText.Length - suffixLength]))
        {
            suffixLength--;
        }

        var prefix = nextText[..prefixLength];
        var suffix = nextText[(nextText.Length - suffixLength)..];
        var inserted = nextText[prefixLength..(nextText.Length - suffixLength)];
        var remainingBudget = Math.Max(0, maxWeightedLength - WeightedLength(prefix) - WeightedLength(suffix));
        var clippedInserted = Truncate(inserted, remainingBudget);

        return (prefix + clippedInserted + suffix, prefixLength + clippedInserted.Length);
    }

    /// <summary>Trims text, converts blank text to null, and validates the weighted length limit.</summary>
    public static string? NormalizeAndValidate(string? text)
    {
        var normalized = Normalize(text);

        if (normalized is null)
        {
            return null;
        }

        if (WeightedLength(normalized) > MaxWeightedLength)
        {
            throw new ArgumentException($"Personal instructions cannot exceed {MaxWeightedLength} weighted characters (CJK characters count as 2).",
                                        nameof(text));
        }

        return normalized;
    }

    /// <summary>Trims text, converts blank text to null, and truncates text that exceeds the weighted length limit.</summary>
    public static string? NormalizeAndTruncate(string? text)
    {
        var normalized = Normalize(text);

        if (normalized is null)
        {
            return null;
        }

        return Truncate(normalized);
    }

    private static string? Normalize(string? text)
    {
        if (string.IsNullOrWhiteSpace(text))
        {
            return null;
        }

        return text.Replace("\r\n", "\n", StringComparison.Ordinal)
            .Replace('\r', '\n')
            .Trim();
    }

    private static int RuneWeight(Rune rune) => IsCjk(rune) ? 2 : 1;

    private static bool IsCjk(Rune rune)
    {
        var value = rune.Value;

        return value is (>= 0x2E80 and <= 0x2FDF)
            or (>= 0x3000 and <= 0x33FF)
            or (>= 0x3400 and <= 0x4DBF)
            or (>= 0x4E00 and <= 0x9FFF)
            or (>= 0xAC00 and <= 0xD7AF)
            or (>= 0xF900 and <= 0xFAFF)
            or (>= 0xFE10 and <= 0xFE1F)
            or (>= 0xFE30 and <= 0xFE4F)
            or (>= 0xFF00 and <= 0xFF60)
            or (>= 0xFFE0 and <= 0xFFE6)
            or (>= 0x20000 and <= 0x323AF);
    }
}
