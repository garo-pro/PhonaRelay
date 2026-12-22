# Packages the Windows client into one archive:
#   phonarelay-client-<label>-windows-x86_64.zip  executable + engine + pronunciation data
#
# Usage: scripts/package-client.ps1 -Label 1.2.3 -Binary target\release\phonarelay-client.exe `
#          -Engine dist\engine\bin -Out dist\release
param(
    [Parameter(Mandatory)] [string] $Label,
    [Parameter(Mandatory)] [string] $Binary,
    [Parameter(Mandatory)] [string] $Engine,
    [Parameter(Mandatory)] [string] $Out
)
$ErrorActionPreference = "Stop"

$temp = if ($env:RUNNER_TEMP) { $env:RUNNER_TEMP } else { [IO.Path]::GetTempPath() }
$core = Join-Path $temp "phonarelay-package"
if (Test-Path $core) { Remove-Item -Recurse -Force $core }
New-Item -ItemType Directory -Force $core, $Out | Out-Null

Copy-Item $Binary (Join-Path $core "phonarelay-client.exe")
Copy-Item -Recurse (Join-Path $Engine "*") $core
Copy-Item LICENSE, THIRD-PARTY-NOTICES.md $core
# The native engine uses the shared Visual C++ runtime; ship it next to the
# executable (app-local deployment) so no redistributable has to be installed.
foreach ($dll in "msvcp140.dll", "msvcp140_1.dll", "vcruntime140.dll", "vcruntime140_1.dll") {
    Copy-Item (Join-Path $env:SystemRoot "System32\$dll") $core
}

# Not Compress-Archive: Windows PowerShell writes backslashes into the archive's paths.
Add-Type -AssemblyName System.IO.Compression, System.IO.Compression.FileSystem
$archive = Join-Path (Resolve-Path $Out).Path "phonarelay-client-$Label-windows-x86_64.zip"
if (Test-Path $archive) { Remove-Item -Force $archive }
$zip = [IO.Compression.ZipFile]::Open($archive, "Create")
try {
    foreach ($file in Get-ChildItem $core -Recurse -File) {
        $name = $file.FullName.Substring($core.Length + 1).Replace("\", "/")
        [void][IO.Compression.ZipFileExtensions]::CreateEntryFromFile($zip, $file.FullName, $name, "Optimal")
    }
} finally {
    $zip.Dispose()
}
Get-Item $archive
