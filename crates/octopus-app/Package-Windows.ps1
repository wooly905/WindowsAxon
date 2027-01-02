[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('x86_64-pc-windows-msvc', 'aarch64-pc-windows-msvc')]
    [string] $Target,

    [Parameter(Mandatory)]
    [string] $PdfiumDirectory,

    [ValidatePattern('^\d+\.\d+\.\d+$')]
    [string] $Version
)

$ErrorActionPreference = 'Stop'
$pdfium = (Resolve-Path -LiteralPath $PdfiumDirectory).Path
$library = (Resolve-Path -LiteralPath (Join-Path $pdfium 'bin/pdfium.dll')).Path
$license = (Resolve-Path -LiteralPath (Join-Path $pdfium 'LICENSE')).Path
$notices = (Resolve-Path -LiteralPath (Join-Path $pdfium 'licenses')).Path
$stageName = "octopus-package-$([Guid]::NewGuid().ToString('N'))"
$stage = $null
Push-Location $PSScriptRoot
try {
    cargo build --locked --release --target $Target -p octopus-elevated
    if ($LASTEXITCODE -ne 0) { throw "Elevated host build failed with exit code $LASTEXITCODE." }
    $cargo = cargo metadata --locked --no-deps --format-version 1 | ConvertFrom-Json
    if ($LASTEXITCODE -ne 0) { throw "Could not read the Cargo target directory." }
    $elevated = (Resolve-Path -LiteralPath (Join-Path $cargo.target_directory "$Target/release/octopus-elevated.exe")).Path
    # NSIS resolves resource paths from the app drive.
    $stage = New-Item -ItemType Directory -Path "../../target/$stageName" -Force
    $stagedLibrary = Join-Path $stage.FullName 'pdfium.dll'
    $stagedLicense = Join-Path $stage.FullName 'LICENSE'
    $stagedNotices = Join-Path $stage.FullName 'licenses'
    $stagedElevated = Join-Path $stage.FullName 'octopus-elevated.exe'
    Copy-Item -LiteralPath $library -Destination $stagedLibrary
    Copy-Item -LiteralPath $license -Destination $stagedLicense
    Copy-Item -LiteralPath $notices -Destination $stagedNotices -Recurse
    Copy-Item -LiteralPath $elevated -Destination $stagedElevated
    $bundle = @{
        bundle = @{
            resources = @{
                $stagedLibrary = 'pdfium.dll'
                $stagedLicense = 'pdfium-notices/LICENSE'
                $stagedNotices = 'pdfium-notices/licenses'
                $stagedElevated = 'octopus-elevated.exe'
            }
        }
    }
    if ($Version) { $bundle.version = $Version }
    $config = Join-Path $stage.FullName 'bundle.json'
    [System.IO.File]::WriteAllText($config, ($bundle | ConvertTo-Json -Depth 4))
    & npx.cmd --yes '@tauri-apps/cli@2' build --ci --target $Target --bundles nsis --config $config -- --locked
    if ($LASTEXITCODE -ne 0) {
        throw "Tauri build failed with exit code $LASTEXITCODE."
    }
}
finally {
    if ($stage) {
        $targetRoot = (Resolve-Path -LiteralPath '../../target').Path
        $stagedPath = (Resolve-Path -LiteralPath $stage.FullName).Path
        if ($stagedPath -ieq (Join-Path $targetRoot $stageName)) {
            Remove-Item -LiteralPath $stagedPath -Recurse -Force
        }
    }
    Pop-Location
}
