using WindowsAxon.App;

namespace WindowsAxon.Agent.Tests.Settings;

public sealed class AppInstanceTests
{
    [Fact]
    public void ParseName_returns_null_without_the_argument()
    {
        Assert.Null(AppInstance.ParseName(["WindowsAxon.App.exe", "--config", "settings.json"]));
    }

    [Theory]
    [InlineData("--instance", "A")]
    [InlineData("--INSTANCE", "hub-node_2")]
    public void ParseName_returns_the_name_after_the_argument(string argument, string name)
    {
        Assert.Equal(name, AppInstance.ParseName(["WindowsAxon.App.exe", argument, name]));
    }

    [Theory]
    [InlineData("..\\evil")]
    [InlineData("a b")]
    [InlineData("")]
    [InlineData("name-longer-than-thirty-two-chars")]
    public void ParseName_rejects_names_that_are_unsafe_for_paths_and_mutexes(string name)
    {
        Assert.Throws<ArgumentException>(() => AppInstance.ParseName(["WindowsAxon.App.exe", "--instance", name]));
    }

    [Fact]
    public void ParseName_rejects_the_argument_without_a_name()
    {
        Assert.Throws<ArgumentException>(() => AppInstance.ParseName(["WindowsAxon.App.exe", "--instance"]));
    }

    [Fact]
    public void Default_instance_keeps_the_original_folder_and_lock()
    {
        // The test process has no --instance argument.
        var root = Path.Combine(Environment.GetFolderPath(Environment.SpecialFolder.LocalApplicationData), "WindowsAxon");

        Assert.Null(AppInstance.Name);
        Assert.Equal(root, AppInstance.DataFolder);
        Assert.Equal("WindowsAxon.App", AppInstance.MutexName);
    }
}
