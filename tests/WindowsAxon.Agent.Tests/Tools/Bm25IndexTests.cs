using WindowsAxon.WindowsTools.Documents;

namespace WindowsAxon.Agent.Tests.Tools;

public class Bm25IndexTests
{
    [Fact]
    public void Search_ranks_matching_english_and_chinese_chunks()
    {
        string[] chunks = ["Windows search engine", "文件搜尋功能", "文件搜尋功能提供搜尋"];

        Assert.Equal(0, Bm25Index.Search(chunks, "WINDOWS", 5)[0].Index);
        var chinese = Bm25Index.Search(chunks, "文件搜尋", 5);
        Assert.Equal(2, chinese.Count);
        Assert.All(chinese, match => Assert.True(match.Score > 0));
        Assert.True(chinese[0].Score >= chinese[1].Score);
    }

    [Fact]
    public void Search_limits_results_and_excludes_non_matches()
    {
        var chunks = Enumerable.Repeat("matching words", 20).Append("other text").ToArray();

        Assert.Equal(10, Bm25Index.Search(chunks, "matching", 20).Count);
        Assert.Empty(Bm25Index.Search(chunks, "absent", 5));
    }
}
