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

    private readonly TextBox _clusterId = new() { Header = "Consensus cluster ID" };
    private readonly TextBox _voterId = new() { Header = "This computer's voter ID" };
    private readonly TextBox _voters = new()
    {
        Header = "Fixed voter IDs (one per line)",
        AcceptsReturn = true,
        MinHeight = 80,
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
        Children.Add(_clusterId);
        Children.Add(_voterId);
        Children.Add(_voters);
        Children.Add(new TextBlock
        {
            Text = "Set all three consensus fields on every voter. Use at least three voters for fault tolerance. Changing membership requires a new cluster ID and clearing the old consensus data on every voter.",
            TextWrapping = TextWrapping.Wrap,
            Opacity = 0.75,
        });
        Children.Add(new TextBlock
        {
            Text = "Computers on the same LAN with the same pair key discover each other automatically and communicate over an encrypted connection.",
            TextWrapping = TextWrapping.Wrap,
            Opacity = 0.75,
        });
    }

    public string PairKey => _pairKey.Password;

    public bool RemovePairKey => _removePairKey.IsChecked == true;

    public MeshConsensusSettings? Consensus =>
        string.IsNullOrWhiteSpace(_clusterId.Text)
        && string.IsNullOrWhiteSpace(_voterId.Text)
        && string.IsNullOrWhiteSpace(_voters.Text)
            ? null
            : new MeshConsensusSettings
            {
                ClusterId = _clusterId.Text.Trim(),
                VoterId = _voterId.Text.Trim(),
                Voters = _voters.Text.Split(['\r', '\n', ','], StringSplitOptions.RemoveEmptyEntries | StringSplitOptions.TrimEntries).ToList(),
            };

    public void RefreshSecretIndicators(MeshSettings current)
    {
        _clusterId.Text = current.Consensus?.ClusterId ?? "";
        _voterId.Text = current.Consensus?.VoterId ?? "";
        _voters.Text = string.Join(Environment.NewLine, current.Consensus?.Voters ?? []);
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
