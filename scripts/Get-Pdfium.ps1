[CmdletBinding()]
param(
    [Parameter(Mandatory)]
    [ValidateSet('x64', 'arm64')]
    [string] $Architecture,
    [Parameter(Mandatory)]
    [string] $Destination
)

$ErrorActionPreference = 'Stop'
$digests = @{
    x64 = '9a964261760cff52570aabf038ab346d3a5034dd8b30d0d5fe8861235d356b8b'
    arm64 = 'd394ba61991fb53f4d87f70988035f337d9e73f2bd2c3c1b966df8c43fcabb05'
}
$folder = New-Item -ItemType Directory -Path $Destination -Force
$archive = Join-Path $folder.FullName 'pdfium.tgz'
$url = "https://github.com/bblanchon/pdfium-binaries/releases/download/chromium/8125/pdfium-win-$Architecture.tgz"
Invoke-WebRequest -Uri $url -OutFile $archive
if ((Get-FileHash -LiteralPath $archive -Algorithm SHA256).Hash -ine $digests[$Architecture]) {
    throw "PDFium $Architecture archive checksum mismatch."
}
tar.exe -xzf $archive -C $folder.FullName
if ($LASTEXITCODE -ne 0) { throw 'Could not extract PDFium.' }
Resolve-Path -LiteralPath (Join-Path $folder.FullName 'bin/pdfium.dll') | Out-Null
