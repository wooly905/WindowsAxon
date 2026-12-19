using Microsoft.UI.Xaml;
using Microsoft.UI.Xaml.Controls;
using WindowsAxon.Agent.Settings;

namespace WindowsAxon.App.MeshModes.PeerToPeer;

/// <summary>Network settings controls shown only in Peer-to-Peer mode.</summary>
internal sealed class PeerToPeerSettingsPanel : StackPanel
{
    private readonly PasswordBox _pairKey = new()
    {
        Header = "Pair key",
        PasswordRevealMode = PasswordRevealMode.Peek,
    };

    private readonly CheckBox _removePairKey = new()
    {
        Content = "Remove saved pair key",
    };

    public PeerToPeerSettingsPanel()
    {
        Spacing = 10;
        _removePairKey.Checked += (_, _) =>
        {
            _pairKey.Password = "";
            _pairKey.IsEnabled = false;
        };
        _removePairKey.Unchecked += (_, _) => _pairKey.IsEnabled = true;

        Children.Add(_pairKey);
        Children.Add(_removePairKey);
        Children.Add(new TextBlock
        {
            Text = "Computers on the same LAN with the same pair key discover each other automatically and communicate over an encrypted connection.",
            TextWrapping = TextWrapping.Wrap,
            Opacity = 0.75,
        });
    }

    public string PairKey => _pairKey.Password;

    public bool RemovePairKey => _removePairKey.IsChecked == true;

    public void RefreshSecretIndicators(MeshSettings current)
    {
        _pairKey.PlaceholderText = string.IsNullOrEmpty(current.PairKey)
            ? "Enter the same pair key on every computer in this LAN"
            : "Leave blank to keep saved pair key";
        _removePairKey.Visibility = string.IsNullOrEmpty(current.PairKey) ? Visibility.Collapsed : Visibility.Visible;
    }

    public void ClearSecrets()
    {
        _pairKey.Password = "";
        _removePairKey.IsChecked = false;
    }
}
