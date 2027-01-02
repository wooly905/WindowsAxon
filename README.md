# Octopus

Octopus is a Windows desktop assistant built with Rust and Tauri 2. It connects to an OpenAI-compatible model and runs approved tools on the current computer or another computer on the network. Chat, PowerShell, Skills and MCP are available from the desktop app.

## Get started

1. Download the installer for Windows x64 or ARM64 from [GitHub Releases](https://github.com/wooly905/WindowsAxon/releases).
2. Open Octopus and go to **Settings → Models**. Enter the Base URL, API, model and API key for your model service.
3. Open **Settings → Networking** to connect other computers.

The default URL is the local model endpoint at `http://localhost:11434/v1`. The default model is `auto`. Existing installations use `%LOCALAPPDATA%\WindowsAxon` for settings, chat history and personal skills. API keys and network credentials are stored in Windows Credential Manager.

### Networking

- **Central Server** connects each desktop to a Hub URL such as `ws://192.168.1.10:5250/ws`. Use the same Hub token on the server and clients.
- **Peer-to-Peer** discovers computers on the same LAN. Enter the same pair key on each computer.
- Select an online computer to chat with it. Use `mesh_send_file` through chat to send a file after approval. Incoming files go to the receiving profile's `received` folder by default.

## Workspace

- [octopus-app](crates/octopus-app) runs the Tauri desktop, chat sessions and tool approvals.
- [octopus-core](crates/octopus-core) handles model protocols, agent steps, MCP, settings and updates.
- [octopus-tools](crates/octopus-tools) provides Windows tools, browser automation and file handling.
- [octopus-mesh](crates/octopus-mesh) handles discovery, peer RPC, file streams and Raft.
- [octopus-hub](crates/octopus-hub) provides Hub routing, an admin page and shared file storage.
- [octopus-elevated](crates/octopus-elevated) runs approved scripts that need administrator permissions.

## Build and test

Install current stable Rust, the Visual Studio C++ Build Tools with a Windows SDK, Node.js 24 and WebView2. Run these commands from the repository root on Windows.

```powershell
cargo fmt --all --check
./scripts/Get-Pdfium.ps1 -Architecture x64 -Destination target/pdfium-x64
$env:AXON_TEST_PDFIUM = (Resolve-Path 'target/pdfium-x64/bin/pdfium.dll').Path
cargo test --workspace --locked
cargo build --locked --release --target x86_64-pc-windows-msvc -p octopus-app -p octopus-hub --features octopus-app/custom-protocol
```

Use the following commands on a signed-in Windows desktop to exercise the WebView and file transfer with isolated test profiles.

```powershell
$release = 'target/x86_64-pc-windows-msvc/release'
node crates/octopus-app/tests/smoke.mjs "$release/octopus-app.exe" --desktop-extras
node crates/octopus-app/tests/mesh-transfer.mjs CentralServer "$release/octopus-app.exe" "$release/octopus-hub.exe"
node crates/octopus-app/tests/mesh-transfer.mjs PeerToPeer "$release/octopus-app.exe" "$release/octopus-hub.exe"
node crates/octopus-app/tests/mesh-transfer.mjs Raft "$release/octopus-app.exe" "$release/octopus-hub.exe"
```

## Windows releases

CI tests the Windows x64 workspace and checks ARM64. CD requires a successful CI run on the selected `main` commit. It builds NSIS installers and Hub executables for x64 and ARM64, with a SHA-256 checksum for each asset. CD runs the desktop and Mesh tests against the x64 binaries before publishing the assets to a GitHub release tagged `rust-v<version>`.

The release version is `<major.minor>.<run number>`. `Version.txt` holds `major.minor`, and the CD run number is the patch number. Edit `Version.txt` to start a new minor version.

The main assets are `Octopus.App.win-x64-setup.exe`, `Octopus.App.win-arm64-setup.exe` and the matching `Octopus.Hub.win-*.exe` builds. The release also carries installer aliases for existing Rust app updates.

To build the x64 installer locally, use the PDFium files downloaded for the tests.

```powershell
./crates/octopus-app/Package-Windows.ps1 -Target x86_64-pc-windows-msvc -PdfiumDirectory target/pdfium-x64
```
