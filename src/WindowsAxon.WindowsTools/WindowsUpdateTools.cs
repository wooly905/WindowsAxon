using System.ComponentModel;
using System.Diagnostics;
using System.Text;
using System.Text.Json;
using WindowsAxon.Agent.Approval;
using WindowsAxon.Agent.Tools;
using Microsoft.Extensions.AI;

namespace WindowsAxon.WindowsTools;

public sealed class WindowsUpdateTools(string dataFolder, string session) : IApprovalRule
{
    private const string SearchScript = """
        $searcher = (New-Object -ComObject Microsoft.Update.Session).CreateUpdateSearcher()
        $result = $searcher.Search("IsInstalled=0 and IsHidden=0")
        ConvertTo-Json -Compress -Depth 3 -InputObject @($result.Updates | ForEach-Object {
            [pscustomobject]@{
                Id = $_.Identity.UpdateID
                Title = $_.Title
                KB = @($_.KBArticleIDs)
                SizeMB = [math]::Round($_.MaxDownloadSize / 1MB, 1)
                Downloaded = $_.IsDownloaded
                Mandatory = $_.IsMandatory
                Severity = $_.MsrcSeverity
                RebootMayBeRequired = $_.InstallationBehavior.RebootBehavior -ne 0
            }
        })
        """;

    private const string HistoryScript = """
        $searcher = (New-Object -ComObject Microsoft.Update.Session).CreateUpdateSearcher()
        $total = $searcher.GetTotalHistoryCount()
        $items = if ($total -gt 0) { $searcher.QueryHistory(0, [math]::Min($total, __COUNT__)) } else { @() }
        $results = @{ 0 = 'NotStarted'; 1 = 'InProgress'; 2 = 'Succeeded'; 3 = 'SucceededWithErrors'; 4 = 'Failed'; 5 = 'Aborted' }
        ConvertTo-Json -Compress -InputObject @($items | Where-Object { $_.Title } | ForEach-Object {
            [pscustomobject]@{
                Date = $_.Date.ToString('o')
                Title = $_.Title
                Operation = if ($_.Operation -eq 2) { 'Uninstall' } else { 'Install' }
                Result = $results[[int]$_.ResultCode]
                HResult = '0x{0:X8}' -f $_.HResult
            }
        })
        """;

    // Runs elevated. Only validated GUIDs, a bool, and the output path are inserted.
    private const string InstallScript = """
        $ErrorActionPreference = 'Stop'
        $out = '__OUT__'
        $results = @{ 0 = 'NotStarted'; 1 = 'InProgress'; 2 = 'Succeeded'; 3 = 'SucceededWithErrors'; 4 = 'Failed'; 5 = 'Aborted' }
        function Write-Result($value) {
            [IO.File]::WriteAllText("$out.tmp", (ConvertTo-Json -Compress -Depth 4 -InputObject $value), [Text.Encoding]::UTF8)
            Move-Item -LiteralPath "$out.tmp" -Destination $out -Force
        }
        try {
            $ids = @(__IDS__)
            $downloadOnly = __DOWNLOAD_ONLY__
            $session = New-Object -ComObject Microsoft.Update.Session
            $session.ClientApplicationID = 'WindowsAxon'
            $found = $session.CreateUpdateSearcher().Search("IsInstalled=0 and IsHidden=0").Updates
            $updates = New-Object -ComObject Microsoft.Update.UpdateColl
            foreach ($update in $found) {
                if ($ids -contains $update.Identity.UpdateID) {
                    if (-not $update.EulaAccepted) { $update.AcceptEula() }
                    [void]$updates.Add($update)
                }
            }
            $rows = @{}
            foreach ($update in $updates) {
                $rows[$update.Identity.UpdateID] = [ordered]@{ Id = $update.Identity.UpdateID; Title = $update.Title; Download = 'NotStarted'; Install = 'NotStarted' }
            }
            $missing = @($ids | Where-Object { -not $rows.ContainsKey($_) })
            $reboot = $false
            if ($updates.Count -gt 0) {
                $downloader = $session.CreateUpdateDownloader()
                $downloader.Updates = $updates
                $download = $downloader.Download()
                $ready = New-Object -ComObject Microsoft.Update.UpdateColl
                for ($i = 0; $i -lt $updates.Count; $i++) {
                    $rows[$updates.Item($i).Identity.UpdateID].Download = $results[[int]$download.GetUpdateResult($i).ResultCode]
                    if ($updates.Item($i).IsDownloaded) { [void]$ready.Add($updates.Item($i)) }
                }
                if (-not $downloadOnly -and $ready.Count -gt 0) {
                    $installer = $session.CreateUpdateInstaller()
                    $installer.Updates = $ready
                    $install = $installer.Install()
                    for ($i = 0; $i -lt $ready.Count; $i++) {
                        $rows[$ready.Item($i).Identity.UpdateID].Install = $results[[int]$install.GetUpdateResult($i).ResultCode]
                    }
                    $reboot = $install.RebootRequired
                }
            }
            Write-Result ([ordered]@{ Updates = @($rows.Values); NotApplicable = $missing; RebootRequired = $reboot })
        } catch {
            Write-Result ([ordered]@{ Error = "$_" })
            exit 1
        }
        """;

    // Titles from the last search. Install accepts only these IDs so the approval card can name each update.
    private volatile Dictionary<string, string> _lastSearch = new(StringComparer.OrdinalIgnoreCase);

    internal Func<ProcessStartInfo, Process?> LaunchElevated { get; init; } = Process.Start;

    private string Folder => Path.Combine(dataFolder, "work", session, "windows-update");

    [Tool("windows_update_search",
          "apps",
          "Scan Windows Update online for updates that are not installed and not hidden. Returns ID, title, KB numbers, size, downloaded, mandatory, severity, and reboot flags. Does not download or install.",
          timeoutSeconds: 300)]
    public async Task<string> Search(CancellationToken cancellationToken)
    {
        var json = await RunPowerShell(SearchScript, cancellationToken);
        return Remember(json) == 0 ? "No applicable updates found." : json;
    }

    internal int Remember(string searchJson)
    {
        using var document = JsonDocument.Parse(searchJson);
        _lastSearch = document.RootElement.EnumerateArray()
            .ToDictionary(update => update.GetProperty("Id").GetString()!,
                          update => update.GetProperty("Title").GetString() ?? "",
                          StringComparer.OrdinalIgnoreCase);
        return _lastSearch.Count;
    }

    [Tool("windows_update_history",
          "apps",
          "Read the newest Windows Update history entries (1-100): date, title, operation, result, and HRESULT.",
          timeoutSeconds: 60)]
    public Task<string> History(CancellationToken cancellationToken, int count = 20)
    {
        if (count is < 1 or > 100)
        {
            throw new ArgumentException("count must be 1-100.");
        }

        return RunPowerShell(HistoryScript.Replace("__COUNT__", count.ToString(System.Globalization.CultureInfo.InvariantCulture)),
                             cancellationToken);
    }

    [Tool("windows_update_install",
          "apps",
          "Download and install Windows updates by ID from the last windows_update_search. downloadOnly true downloads without installing. Accepts update license terms. Runs Windows PowerShell with administrator rights; Windows asks the user to approve. Never restarts Windows; reports when a restart is required. No undo.",
          RiskLevel.Danger,
          policyDriven: true,
          timeoutSeconds: 3600)]
    public async Task<string> Install(string[] ids, CancellationToken cancellationToken, bool downloadOnly = false)
    {
        var updates = Validate(ids);
        ScriptTools.CheckPowerShellPolicy();
        Directory.CreateDirectory(Folder);
        var output = Path.Combine(Folder, $"install-{Guid.NewGuid():N}.json");
        var script = InstallScript
            .Replace("__OUT__", output.Replace("'", "''"))
            .Replace("__IDS__", string.Join(",", updates.Select(id => $"'{id}'")))
            .Replace("__DOWNLOAD_ONLY__", downloadOnly ? "$true" : "$false");
        var start = new ProcessStartInfo(Path.Combine(Environment.SystemDirectory, "WindowsPowerShell", "v1.0", "powershell.exe"))
        {
            UseShellExecute = true,
            Verb = "runas",
            WindowStyle = ProcessWindowStyle.Hidden
        };
        foreach (var argument in new[] { "-NoProfile", "-NonInteractive", "-EncodedCommand", Convert.ToBase64String(Encoding.Unicode.GetBytes(script)) })
        {
            start.ArgumentList.Add(argument);
        }

        Process? process;
        try
        {
            process = LaunchElevated(start);
        }
        catch (Win32Exception error) when (error.NativeErrorCode == 1223)
        {
            throw new UnauthorizedAccessException("The user denied the Windows administrator prompt. No updates were downloaded or installed.");
        }

        using (process)
        {
            try
            {
                while (!File.Exists(output))
                {
                    if (HasExited(process) && !File.Exists(output))
                    {
                        throw new InvalidOperationException("The elevated Windows Update process exited without a result.");
                    }

                    await Task.Delay(1000, cancellationToken);
                }
            }
            catch (OperationCanceledException)
            {
                throw new OperationCanceledException("Stopped waiting. The elevated Windows Update process may still be downloading or installing; check Settings > Windows Update.");
            }
        }

        return await File.ReadAllTextAsync(output, CancellationToken.None);
    }

    private string[] Validate(string[]? ids)
    {
        if (ids is not { Length: > 0 })
        {
            throw new ArgumentException("Pass at least one update ID from windows_update_search.");
        }

        var known = _lastSearch;
        var updates = ids.Select(id => Guid.TryParse(id, out var guid) ? guid.ToString("D") : throw new ArgumentException($"Not an update ID: {id}"))
            .Distinct(StringComparer.OrdinalIgnoreCase)
            .ToArray();
        var unknown = updates.Where(id => !known.ContainsKey(id)).ToArray();
        if (unknown.Length > 0)
        {
            throw new ArgumentException($"Run windows_update_search first. Not in the last search: {string.Join(", ", unknown)}");
        }

        return updates;
    }

    private static Task<string> RunPowerShell(string script, CancellationToken cancellationToken)
    {
        ScriptTools.CheckPowerShellPolicy();
        return WindowsCommand.RunAsync("powershell.exe",
                                       ["-NoProfile", "-NonInteractive", "-Command", "-"],
                                       cancellationToken,
                                       "[Console]::OutputEncoding=[Text.Encoding]::UTF8\n$ErrorActionPreference='Stop'\n" + script + "\n\n");
    }

    private static bool HasExited(Process? process)
    {
        try
        {
            return process?.HasExited == true;
        }
        catch (Exception error) when (error is InvalidOperationException or Win32Exception)
        {
            // Without access to the elevated process, rely on the output file alone.
            return false;
        }
    }

    public bool AppliesTo(string toolName) => toolName == "windows_update_install";

    // UAC can be configured to elevate without prompting, so the card is the only approval that is always shown.
    public bool AlwaysAsks(FunctionCallContent call) => AppliesTo(call.Name);

    public ApprovalDecision Decide(FunctionCallContent call)
    {
        var arguments = call.Arguments;
        var ids = arguments?.TryGetValue("ids", out var value) == true ? Strings(value) : [];
        var downloadOnly = arguments?.TryGetValue("downloadOnly", out var flag) == true
            && flag is true or JsonElement { ValueKind: JsonValueKind.True } or "true" or "True";
        var known = _lastSearch;
        var lines = ids.Select(id => $"- {(known.TryGetValue(id, out var title) ? title : "(not in the last search)")} [{id}]");
        return new(ApprovalOutcome.Ask,
                   false,
                   $"{(downloadOnly ? "Download" : "Download and install")} {ids.Length} Windows update(s) with administrator rights. Accepts update license terms. Windows will ask the user to approve Windows PowerShell, unless UAC is set to elevate without prompting. No undo.\n{string.Join("\n", lines)}");
    }

    private static string[] Strings(object? value) => value switch
    {
        JsonElement { ValueKind: JsonValueKind.Array } array => [.. array.EnumerateArray().Select(item => item.ToString())],
        string text => [text],
        IEnumerable<object?> items => [.. items.Select(item => item?.ToString() ?? "")],
        _ => []
    };
}
