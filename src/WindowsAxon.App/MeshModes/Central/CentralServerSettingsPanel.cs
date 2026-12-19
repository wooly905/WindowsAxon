using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using WindowsAxon.Agent.Settings;

namespace WindowsAxon.App.MeshModes.Central;

/// <summary>Network settings controls shown only in Central Server mode.</summary>
internal sealed class CentralServerSettingsPanel : StackPanel
{
    private readonly TextBox _hubUrl = new()
    {
        Header = "Hub URL",
        PlaceholderText = "ws://192.168.1.10:5250/ws or wss://hub.example.com/ws",
    };

    private readonly PasswordBox _token = new()
    {
        Header = "Hub token",
        PasswordRevealMode = PasswordRevealMode.Hidden,
    };

    private readonly CheckBox _removeToken = new()
    {
        Content = "Remove saved hub token",
    };

    private readonly TextBlock _hubVersion = new()
    {
        TextWrapping = TextWrapping.Wrap,
        Opacity = 0.75,
        Visibility = Visibility.Collapsed,
    };

    public CentralServerSettingsPanel(string hubUrl)
    {
        Spacing = 10;
        _hubUrl.Text = hubUrl;
        _removeToken.Checked += (_, _) =>
        {
            _token.Password = "";
            _token.IsEnabled = false;
        };
        _removeToken.Unchecked += (_, _) => _token.IsEnabled = true;

        Children.Add(_hubUrl);
        Children.Add(_token);
        Children.Add(_removeToken);
        Children.Add(_hubVersion);
    }

    public string HubUrl => _hubUrl.Text;

    public string Token => _token.Password;

    public bool RemoveToken => _removeToken.IsChecked == true;

    public void RefreshSecretIndicators(MeshSettings current)
    {
        _token.PlaceholderText = string.IsNullOrEmpty(current.Token)
            ? "Optional"
            : "Leave blank to keep saved token";
        _removeToken.Visibility = string.IsNullOrEmpty(current.Token) ? Visibility.Collapsed : Visibility.Visible;
    }

    public void ClearSecrets()
    {
        _token.Password = "";
        _removeToken.IsChecked = false;
    }

    public void ShowHubVersion(string? version)
    {
        _hubVersion.Text = $"Hub version: {version ?? "unknown"}";
        _hubVersion.Visibility = Visibility.Visible;
    }

    public void HideHubVersion() => _hubVersion.Visibility = Visibility.Collapsed;
}
