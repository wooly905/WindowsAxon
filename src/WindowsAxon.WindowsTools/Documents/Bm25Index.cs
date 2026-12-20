using System.Text.RegularExpressions;

namespace WindowsAxon.WindowsTools.Documents;

internal static partial class Bm25Index
{
    private const double K1 = 1.2;
    private const double B = 0.75;

    public static IReadOnlyList<(int Index, double Score)> Search(IReadOnlyList<string> chunks, string query, int top)
    {
        var terms = Tokenize(query).Distinct(StringComparer.Ordinal).ToArray();
        if (terms.Length == 0 || chunks.Count == 0)
        {
            return [];
        }

        var documents = chunks.Select(Tokenize).ToArray();
        var average = documents.Average(tokens => tokens.Count);
        if (average == 0)
        {
            return [];
        }

        var frequencies = terms.ToDictionary(term => term, term => documents.Count(tokens => tokens.Contains(term)));
        return documents.Select((tokens, index) =>
        {
            var score = 0.0;
            foreach (var term in terms)
            {
                var count = tokens.Count(token => token == term);
                if (count == 0)
                {
                    continue;
                }

                var idf = Math.Log(1 + (chunks.Count - frequencies[term] + 0.5) / (frequencies[term] + 0.5));
                score += idf * count * (K1 + 1) / (count + K1 * (1 - B + B * tokens.Count / average));
            }

            return (Index: index, Score: score);
        }).Where(result => result.Score > 0)
            .OrderByDescending(result => result.Score)
            .ThenBy(result => result.Index)
            .Take(Math.Clamp(top, 1, 10))
            .ToArray();
    }

    internal static List<string> Tokenize(string text)
    {
        var result = new List<string>();
        foreach (Match match in Words().Matches(text.ToLowerInvariant()))
        {
            var value = match.Value;
            if (Cjk().IsMatch(value))
            {
                var runes = value.EnumerateRunes().ToArray();
                if (runes.Length == 1)
                {
                    result.Add(value);
                }
                else
                {
                    for (var i = 0; i < runes.Length - 1; i++)
                    {
                        result.Add(string.Concat(runes[i].ToString(), runes[i + 1].ToString()));
                    }
                }
            }
            else
            {
                result.Add(value);
            }
        }

        return result;
    }

    [GeneratedRegex(@"[\p{IsCJKUnifiedIdeographs}\p{IsCJKUnifiedIdeographsExtensionA}\p{IsHiragana}\p{IsKatakana}\p{IsHangulSyllables}\p{IsHangulJamo}]+|[\p{L}\p{N}]+")]
    private static partial Regex Words();

    [GeneratedRegex(@"^[\p{IsCJKUnifiedIdeographs}\p{IsCJKUnifiedIdeographsExtensionA}\p{IsHiragana}\p{IsKatakana}\p{IsHangulSyllables}\p{IsHangulJamo}]")]
    private static partial Regex Cjk();
}
