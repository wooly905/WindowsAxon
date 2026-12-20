# WindowsAxon

WindowsAxon is a Windows 11 (x64 and ARM64) desktop assistant built with WinUI 3 and .NET 10.
It uses an OpenAI-compatible model endpoint to turn plain-text requests into tool calls.
It can read files, inspect Windows settings, and work with desktop apps and browsers.
Skills provide reusable instructions, and MCP servers add external tools.

## Quick start

1. Download the App executable from [GitHub Releases](https://github.com/wooly905/WindowsAxon/releases).
2. Start an OpenAI-compatible model service.
3. Open the App and set the provider, endpoint URL, model name, and API in **Settings > LLM**.

The default provider is `local` with the URL `http://localhost:11434/v1`.
The provider list also has presets for Nvidia, Google, and Groq.
The default model is `auto`.
Keep `auto` if your endpoint routes requests to a model.
If your endpoint requires a model name, enter the name it serves in **Settings**.
The **API** setting is `Automatic`, `ChatCompletions`, or `Responses`. `Automatic` detects the API that the endpoint supports.

A remote model endpoint receives conversation messages and tool results.
The App keeps its settings, chat history, audit logs, and personal skills under `%LOCALAPPDATA%\WindowsAxon`.
The App stores API keys, the Hub token, the pair key, and MCP header values in Windows Credential Manager.
Only one App runs at a time. A second start opens the window of the running App.

### Run the scheduled task integration tests

Run these tests on a signed-in Windows desktop. In Task Scheduler, select **Enable All Tasks History** before running the suite.

```powershell
dotnet test --project tests/WindowsAxon.Integration.Tests/WindowsAxon.Integration.Tests.csproj
```

The suite opens isolated WindowsAxon.App instances in **Allow all actions** mode. It fails if the App shows an approval prompt. A loopback test model issues tool calls through the chat without an API key. Windows Task Scheduler runs the temporary tasks and supplies the execution history. The suite covers all seven tools, including a real failed run. It removes the test tasks and closes the test windows when it finishes.

The integration project appears under `tests` in `WindowsAxon.slnx`. Run it directly with the command above. Solution-wide builds and tests exclude it. The App talks directly to Task Scheduler in these scenarios.

## Structure and design

```mermaid
flowchart LR
    User --> App["App · WinUI 3"]
    App --> Agent["Agent session"]
    Agent <--> Model["Model endpoint"]
    Agent --> Guard["Tool selection and approval"]
    Guard --> Windows["Windows tools"]
    Guard --> MCP["MCP tools"]
    Guard --> Mesh["Mesh tools"]
    Windows --> ElevatedScriptHost["Elevated Script Host"]
```

| Project | Responsibility |
| --- | --- |
| [WindowsAxon.App](src/WindowsAxon.App) | Hosts the chat UI and builds sessions from the configured model, tools, skills, and network mode. |
| [WindowsAxon.Agent](src/WindowsAxon.Agent) | Runs the agent loop and manages tool selection, approval, audit logs, and model protocols. |
| [WindowsAxon.WindowsTools](src/WindowsAxon.WindowsTools) | Implements tools for Windows, file access, desktop controls, browsers, and scripts. |
| [WindowsAxon.ElevatedScriptHost](src/WindowsAxon.ElevatedScriptHost) | Runs approved scripts that need administrator rights in a separate process. |
| [WindowsAxon.Mesh](src/WindowsAxon.Mesh) | Handles peer discovery, task dispatch, parallel work, MapReduce, file transfer, artifacts, and node log upload. |
| [WindowsAxon.Updates](src/WindowsAxon.Updates) | Checks releases and installs verified updates for the App and Hub. |
| [WindowsAxon.Hub](src/WindowsAxon.Hub) | Relays WebSocket messages in Central Server mode, stores node logs and shared files, and serves the node dashboard. |

### Tool groups

The table counts tools registered in `ToolCatalog` for each network mode. The default `Groups` mode sends base tools and tools activated by a group or skill to the model.

| Group | Standalone | Peer-to-Peer | Central Server | Tool names |
| --- | ---: | ---: | ---: | --- |
| `apps` | 9 | 9 | 9 | `app_find`, `app_launch`, `app_list`, `app_refresh_index`, `windows_update_history`, `windows_update_install`, `windows_update_search`, `winget_install`, `winget_search` |
| `browser` | 12 | 12 | 12 | `browser_back`, `browser_click`, `browser_close`, `browser_find`, `browser_open`, `browser_press`, `browser_read`, `browser_scroll`, `browser_snapshot`, `browser_tab_select`, `browser_tabs`, `browser_type` |
| `desktop_ui` | 15 | 15 | 15 | `paint_add_text`, `paint_draw_free`, `paint_draw_shape`, `paint_new_canvas`, `paint_save`, `ui_click`, `ui_close_window`, `ui_drag`, `ui_focus_window`, `ui_list_windows`, `ui_press_keys`, `ui_read_text`, `ui_screenshot`, `ui_snapshot`, `ui_type` |
| `devices` | 5 | 5 | 5 | `brightness_set`, `power_plan_list`, `power_plan_set`, `volume_get`, `volume_set` |
| `eventlog` | 2 | 2 | 2 | `eventlog_list_logs`, `eventlog_query` |
| `files` | 12 | 15 | 19 | `acl_get`, `acl_set`, `fs_copy`, `fs_create_dir`, `fs_delete`, `fs_find_files`, `fs_list_dir`, `fs_move`, `fs_read_document`, `fs_read_document_outline`, `fs_read_text`, `fs_search_document`<br>Mesh: `mesh_artifact_fetch`, `mesh_artifact_publish`, `mesh_send_file`<br>Central Server: `hub_file_delete`, `hub_file_download`, `hub_file_list`, `hub_file_upload` |
| `network` | 4 | 4 | 4 | `net_dns_lookup`, `net_get_config`, `net_ping`, `net_test_port` |
| `personalize` | 6 | 6 | 6 | `theme_apply`, `theme_get`, `theme_list`, `theme_set_mode`, `wallpaper_get`, `wallpaper_set` |
| `printers` | 5 | 5 | 5 | `print_job_cancel`, `print_queue_list`, `printer_list`, `printer_print_test_page`, `printer_set_default` |
| `registry` | 3 | 3 | 3 | `registry_delete_value`, `registry_read`, `registry_set_value` |
| `schedule_tasks` | 7 | 7 | 7 | `task_create`, `task_delete`, `task_get`, `task_history`, `task_list`, `task_run`, `task_set_enabled` |
| `scripts` | 4 | 4 | 4 | `python_ensure`, `python_install_package`, `script_create`, `script_run` |
| `settings` | 3 | 3 | 3 | `admin_tool_open`, `control_panel_open`, `settings_open` |
| `system` | 6 | 6 | 6 | `disk_get_usage`, `process_list`, `process_stop`, `service_list`, `system_get_info`, `system_get_performance` |
| `utilities` | 5 | 11 | 11 | `calc_evaluate`, `clipboard_get`, `clipboard_set`, `undo_last`, `undo_list`<br>Mesh: `mesh_list_peers`, `mesh_map_reduce`, `mesh_run_on_peer`, `mesh_run_parallel`, `result_get_latest`, `result_publish_latest` |
| `web` | 2 | 2 | 2 | `web_read`, `web_search` |
| **Total** | **100** | **109** | **113** | **113 defined tools** |

Connected MCP servers add `mcp_{server}` groups at runtime, so their tools are not counted here. Agent entry tools such as `enable_tools` and `load_skill` are outside `ToolCatalog`.

The agent checks the approval policy before executing a tool call.
**Settings > Tools** offers **Ask for every action**, **Allow reads**, **Allow actions on this computer**, and **Allow all actions**.
The default **Allow reads** level runs ordinary reads without a prompt.
The agent binds each one-time approval to the specific call and its arguments.
While the agent uses the mouse and keyboard, press `Ctrl+Alt+Q` to stop it.

Scheduled task tools show WindowsAxon tasks by default. Ask to include other tasks when you need to inspect them. Use `task_history` with a full task path to see up to 50 recent execution events. New tasks use the computer's local time and run as the signed-in user. When WindowsAxon manages at least one scheduled task, it checks Task Scheduler history for failures when the app opens and every 30 minutes while it runs. Enable Task Scheduler history to record new runs and receive failure notifications.

## Skills and MCP servers

**Settings > Skills** lists your personal skills and any built-in skills.
You can create, edit, and delete personal skills there. The App saves them in `%LOCALAPPDATA%\WindowsAxon\skills`.
The App ships no built-in skills now. A build packages each skill in the repository `skills` folder as a built-in skill.

**Settings > MCP** adds HTTP or command (stdio) MCP servers and turns each server on or off.
The App includes the Microsoft Learn MCP server by default. [Default servers](src/WindowsAxon.App/default-mcp-servers.json)
The App asks once per app session before it starts a command server.
A server with **Allow tool calls without asking** runs its tools without the approval card.
Changes to skills and MCP servers apply to new chats.

## Network modes

- **Standalone** is the default. Requests run on the current computer.
- **Peer-to-Peer (same LAN)** discovers peers that use the same pair key. Peers communicate over encrypted connections.
- **Central Server** routes messages through `WindowsAxon.Hub`. The Hub relays requests to the target App.

In **Settings > Network**, select a mode and set a name for each computer.
Select an online computer to address a request with `@<name>`.
The left pane also lists every computer that joined before.
A computer that is not online shows in a faded color with a `(disconnected)` suffix.
In Central Server mode, the Hub keeps this list in `known-nodes.json` next to the Hub executable. Set `Hub:KnownNodesPath` to change the path.
In Peer-to-Peer mode, each App keeps this list in `known-peers.json` next to its `settings.json`.
The target computer runs the agent session and sends required approvals back to the caller.

For Central Server mode, start the Hub executable and set **Hub URL** in each App.
Use `ws://<hub-host>:5250/ws` for the default Hub listener.
The same listener serves `/health` and `/version`.
`/version` returns the Hub product version. The App shows it in Network settings after it connects to the Hub.
Set `Hub:Token` or `WINDOWSAXON_HUB_TOKEN` on the Hub and enter the same token in the App to require WebSocket authentication.
The node dashboard uses port `80` by default. Set `Hub:UiPort` to change it.
The dashboard has a **Nodes** tab and a **Node Logs** tab.
The **Nodes** tab and `/api/nodes` have no authentication.

In Central Server mode, each App also sends its audit log, chat history, and warnings to the Hub.
The App keeps unsent records in `logs\hub-outbox` and sends them when the Hub accepts the connection again.
The Hub stores them in `node-logs\<node>\yyyyMMdd.jsonl` next to the Hub executable and deletes files older than 30 days.
Set `Hub:Logs:Path` and `Hub:Logs:RetentionDays` to change these values, or set `Hub:Logs:Enabled` to `false` to turn central logs off.
The **Node Logs** tab and `/api/logs` require the Hub token when a token is set.

In Central Server mode, the Hub also keeps a shared file store.
The agent uses `hub_file_upload`, `hub_file_list`, `hub_file_download`, and `hub_file_delete` to work with it.
Any connected App can upload a file of any size, list the stored files, download any of them, and delete any of them.
Each upload gets its own id, so two files with the same name are both kept.
The Hub writes each file to `hub-files\<id>` next to the Hub executable and keeps it until a node deletes it.
`hub_file_delete` is a dangerous action, because the delete is permanent for every node.
The Hub refuses to delete a file while a node downloads it.
The Hub moves a file into place only after the file and its metadata are on disk.
An interrupted download resumes when the agent downloads the same id to the same folder again.
The file store and `/api/files` on the Hub port require the Hub token. Without a token, the file store is off.
Set `Hub:Files:Path` to change the folder, or set `Hub:Files:Enabled` to `false` to turn the file store off.

The Hub runs in a console or as a Windows service.
To run it as a service, create the service with `sc.exe create WindowsAxon.Hub binPath= "<path>\WindowsAxon.Hub.win-x64.exe" start= auto`.
The Hub checks for a new release every hour and installs it when no message is being relayed.
In a console, the Hub starts the new version as a new process.
As a service, a helper process starts the same service again after the old process exits.
Set `Hub:AutoUpdate` to `false` to turn automatic updates off.

## App updates

The App checks for a new release every hour.
When **Settings > Tools > Automatic updates** is on, the App downloads the release and waits until no request, tool, or dialog is active.
Then it shows a 10-second notice, installs the update, restarts, and reopens the current chat.
Select **Postpone** in the notice to wait one more hour.
When automatic updates are off, an **Update available** bar offers **Update** and **Skip**.

## Build and release

Install the Windows .NET SDK selected by [global.json](global.json).
Run these commands from the repository root.

```powershell
dotnet build WindowsAxon.slnx
dotnet test --solution WindowsAxon.slnx
dotnet run --project src/WindowsAxon.App
```

The CI workflow builds and tests each push and pull request to `main`. [Workflow](.github/workflows/ci.yml)
The repository owner starts the CD workflow manually from `main` after CI passes. [Workflow](.github/workflows/cd.yml)
The CD workflow publishes self-contained Windows executables to a GitHub release.

- `WindowsAxon.App.win-x64.exe`
- `WindowsAxon.App.win-arm64.exe`
- `WindowsAxon.Hub.win-x64.exe`

Each executable is a single file and has a matching `.sha256` checksum file.
The release tag and executable file versions use the same build version. [Version settings](Directory.Build.props)

## Test the network modes on one computer

Each App normally runs as a single instance.
Start it with `--instance <name>` to run more than one App on the same computer.
A named instance keeps its settings, logs, and data in `%LOCALAPPDATA%\WindowsAxon\instances\<name>`.
The name can have 1 to 32 letters, digits, `-`, or `_`.

The scripts in [tests/local-mesh](tests/local-mesh) start a Hub and two App instances, `LocalA` and `LocalB`.
They need PowerShell 7 and a Debug build of the solution.
They also need a model that is configured in your own App settings.

```powershell
dotnet build WindowsAxon.slnx
./tests/local-mesh/Test-LocalMesh.ps1 -Mode CentralServer
./tests/local-mesh/Test-LocalMesh.ps1 -Mode PeerToPeer
```

`Test-LocalMesh.ps1` starts the instances, runs the tests, prints a PASS or FAIL table, and stops the instances.
It types each prompt into the App with UI Automation, so do not use the mouse or keyboard while it runs.
It checks these items in both directions:

- One instance sends an `@<name>` request to the other instance and receives the reply.
- One instance sends a file to the other instance with `mesh_send_file`. The SHA-256 of the received file must match.

Add `-KeepRunning` to keep the instances open after the tests.

To try the instances by hand, start them and stop them with these commands.

```powershell
./tests/local-mesh/Start-LocalMesh.ps1 -Mode CentralServer
./tests/local-mesh/Stop-LocalMesh.ps1
```

In Central Server mode, the Hub listens on `ws://127.0.0.1:5250/ws` and serves its dashboard at `http://127.0.0.1:5251/`.
The Hub keeps its data in `%TEMP%\WindowsAxon-localmesh\hub`.
Add `-RemoveInstanceData` to `Stop-LocalMesh.ps1` to delete the instance folders and the Hub data. Otherwise, the logs stay for inspection.

The scripts do not change your own settings or credentials.
Each instance gets a copy of your `settings.json` with a new network section and no MCP servers.
The scripts copy your model API keys to session-only credentials named `WindowsAxon-localmesh/...`.
They also create a random Hub token and a random pair key. `Stop-LocalMesh.ps1` deletes these credentials.
On the first Peer-to-Peer run, Windows Firewall can ask to allow `WindowsAxon.App.exe`. Allow it, or the instances cannot find each other.
