# SPDX-License-Identifier: GPL-3.0-or-later
<#
.SYNOPSIS
    Builds the release binaries and packages LogiControl-<version>-windows-x64.zip.

.DESCRIPTION
    1. Builds the x64 workspace binaries and provider DLL, and the i686 provider
       DLL, in release mode (unless -SkipBuild).
    2. Checks that every expected artefact exists and has the right PE machine
       type, image kind and (for the DLLs) exactly the two COM exports.
    3. Generates the third-party licence bundle with cargo-about.
    4. Stages the renamed binaries, licence files and README, writes
       manifest.json (version, commit, SHA-256 of every file), and produces the
       zip plus a .sha256 file in the output directory.

    Never runs the binaries, registers anything, writes the registry, or touches
    hardware. Every cargo command runs with LOGICONTROL_FORBID_HID=1.

    The zip is deterministic for given binaries: entries are sorted, use the
    commit time as their timestamp, and manifest.json contains no build time.
    The binaries themselves are not bit-for-bit reproducible.

.PARAMETER Version
    Package version. Default: the workspace version from Cargo.toml. An
    override must still be a valid version; it only changes the package name
    and manifest, not the version compiled into the binaries.

.PARAMETER SkipBuild
    Package binaries that already exist under the target directory instead of
    building them. Fails if any is missing.

.PARAMETER OutputDirectory
    Where the staging folder, zip and checksum go. Default: target\dist.
    Must be outside the repository or under its target directory.

.PARAMETER CargoTargetDirectory
    The cargo target directory. Default: $env:CARGO_TARGET_DIR or target.

.OUTPUTS
    The full path of the zip file.
#>
[CmdletBinding()]
param(
    [string] $Version,
    [switch] $SkipBuild,
    [string] $OutputDirectory,
    [string] $CargoTargetDirectory
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

Import-Module (Join-Path $PSScriptRoot 'LogiControl.Release.psm1') -Force

$repo = Get-RepoRoot
$env:LOGICONTROL_FORBID_HID = '1'

if (-not $CargoTargetDirectory) {
    $CargoTargetDirectory = if ($env:CARGO_TARGET_DIR) { $env:CARGO_TARGET_DIR } else { Join-Path $repo 'target' }
}
$CargoTargetDirectory = [IO.Path]::GetFullPath($CargoTargetDirectory, $repo)
if (-not $OutputDirectory) {
    $OutputDirectory = Join-Path $repo 'target\dist'
}
$OutputDirectory = [IO.Path]::GetFullPath($OutputDirectory, $repo)

# Never write into tracked paths: only under <repo>\target or outside the repo.
$repoPrefix = $repo.TrimEnd('\') + '\'
$targetPrefix = (Join-Path $repo 'target').TrimEnd('\') + '\'
if (($OutputDirectory + '\').StartsWith($repoPrefix, [StringComparison]::OrdinalIgnoreCase) -and
    -not ($OutputDirectory + '\').StartsWith($targetPrefix, [StringComparison]::OrdinalIgnoreCase)) {
    throw "OutputDirectory '$OutputDirectory' is inside the repository but not under target\."
}

$workspaceVersion = Get-WorkspaceVersion
if (-not $Version) { $Version = $workspaceVersion }
# SemVer 2.0 core with optional pre-release/build parts.
if ($Version -notmatch '^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$') {
    throw "'$Version' is not a valid version."
}
if ($Version -ne $workspaceVersion) {
    Write-Warning "Packaging as $Version, but the binaries are built from workspace version $workspaceVersion."
}

$git = Get-GitState
if ($git.Dirty) {
    Write-Warning 'The working tree has uncommitted changes; manifest.json records dirty = true.'
}

$packageName = "LogiControl-$Version-windows-x64"
Write-Host "Packaging $packageName (commit $($git.Commit))" -ForegroundColor Cyan

Push-Location $repo
try {
    # --- Build ---------------------------------------------------------------
    if (-not $SkipBuild) {
        # Embedded in the client as the build id (40 hex digits).
        $env:LOGICONTROL_BUILD_ID = $git.Commit
        $env:CARGO_TARGET_DIR = $CargoTargetDirectory
        try {
            Invoke-Native cargo @('build', '--workspace', '--release', '--locked', '--target', 'x86_64-pc-windows-msvc')
            Invoke-Native cargo @('build', '-p', 'logicontrol-ffb', '--lib', '--release', '--locked', '--target', 'i686-pc-windows-msvc')
        } finally {
            Remove-Item Env:\LOGICONTROL_BUILD_ID -ErrorAction SilentlyContinue
        }
    }

    # --- Verify artefacts ----------------------------------------------------
    $binaries = Get-PackageBinaries
    $missing = @($binaries | Where-Object { -not (Test-Path -LiteralPath (Join-Path $CargoTargetDirectory $_.Source) -PathType Leaf) })
    if ($missing.Count -gt 0) {
        throw "Missing build artefacts (no package was produced):`n$(($missing | ForEach-Object { '  ' + (Join-Path $CargoTargetDirectory $_.Source) }) -join "`n")"
    }
    $peInfo = @{}
    foreach ($binary in $binaries) {
        $source = Join-Path $CargoTargetDirectory $binary.Source
        $peInfo[$binary.Name] = Assert-PackageBinary -Path $source -Machine $binary.Machine -Kind $binary.Kind
        Write-Host ("  ok  {0,-26} {1} {2}" -f $binary.Name, $binary.Machine, $binary.Kind)
    }

    # --- Stage ---------------------------------------------------------------
    New-Item -ItemType Directory -Force -Path $OutputDirectory | Out-Null
    $stage = Join-Path $OutputDirectory $packageName
    $zipPath = Join-Path $OutputDirectory "$packageName.zip"
    $shaPath = "$zipPath.sha256"
    foreach ($old in @($stage, $zipPath, $shaPath)) {
        if (Test-Path -LiteralPath $old) { Remove-Item -LiteralPath $old -Recurse -Force }
    }
    New-Item -ItemType Directory -Path $stage | Out-Null

    foreach ($binary in $binaries) {
        Copy-Item -LiteralPath (Join-Path $CargoTargetDirectory $binary.Source) -Destination (Join-Path $stage $binary.Name)
    }
    foreach ($doc in Get-PackageDocuments) {
        $source = Join-Path $repo $doc.Source
        if (-not (Test-Path -LiteralPath $source -PathType Leaf)) { throw "Missing $source." }
        $destination = Join-Path $stage $doc.Target
        New-Item -ItemType Directory -Force -Path (Split-Path $destination) | Out-Null
        Copy-Item -LiteralPath $source -Destination $destination
    }

    # --- Third-party licence bundle (cargo-about) ----------------------------
    if (-not (Get-Command cargo-about -ErrorAction SilentlyContinue)) {
        throw 'cargo-about is not installed. Install it with: cargo install --locked cargo-about'
    }
    Invoke-Native cargo @('fetch', '--locked')
    $bundle = Join-Path $stage (Get-LicenseBundleName)
    Invoke-Native cargo @('about', 'generate', '--locked', '--fail',
        '--config', (Join-Path $repo 'about.toml'),
        '--output-file', $bundle,
        (Join-Path $repo 'about.hbs'))
    if (-not (Test-Path -LiteralPath $bundle -PathType Leaf) -or (Get-Item -LiteralPath $bundle).Length -lt 1024) {
        throw "cargo-about did not produce a licence bundle at $bundle."
    }

    # --- Manifest ------------------------------------------------------------
    $files = Get-ChildItem -LiteralPath $stage -Recurse -File |
        ForEach-Object {
            $relative = [IO.Path]::GetRelativePath($stage, $_.FullName).Replace('\', '/')
            $entry = [ordered]@{
                path   = $relative
                size   = $_.Length
                sha256 = Get-FileSha256 -Path $_.FullName
            }
            if ($peInfo.ContainsKey($relative)) {
                $entry.machine = $peInfo[$relative].Machine
                $entry.subsystem = $peInfo[$relative].Subsystem
            }
            [pscustomobject]$entry
        }
    # Ordinal order: independent of culture and ICU version.
    $byPath = @{}
    foreach ($file in $files) { $byPath[$file.path] = $file }
    [string[]] $paths = @($byPath.Keys)
    [Array]::Sort($paths, [StringComparer]::Ordinal)
    $files = foreach ($path in $paths) { $byPath[$path] }

    $manifest = [ordered]@{
        name       = 'LogiControl'
        version    = $Version
        platform   = 'windows-x64'
        commit     = $git.Commit
        commitTime = $git.CommitTime.UtcDateTime.ToString('yyyy-MM-ddTHH:mm:ssZ', [Globalization.CultureInfo]::InvariantCulture)
        dirty      = $git.Dirty
        files      = @($files)
    }
    $manifestJson = ($manifest | ConvertTo-Json -Depth 5) -replace "`r`n", "`n"
    [IO.File]::WriteAllText((Join-Path $stage 'manifest.json'), $manifestJson + "`n", [Text.UTF8Encoding]::new($false))

    # --- Zip -----------------------------------------------------------------
    # System.IO.Compression instead of Compress-Archive so that the entry order
    # and timestamps are fixed.
    Add-Type -AssemblyName System.IO.Compression
    $entryTime = $git.CommitTime
    if ($entryTime.Year -lt 1980) { $entryTime = [DateTimeOffset]::new(1980, 1, 1, 0, 0, 0, [TimeSpan]::Zero) }
    $entries = Get-ChildItem -LiteralPath $stage -Recurse -File |
        ForEach-Object { [IO.Path]::GetRelativePath($stage, $_.FullName).Replace('\', '/') }
    $entries = [string[]]@($entries)
    [Array]::Sort($entries, [StringComparer]::Ordinal)
    $stream = [IO.File]::Open($zipPath, [IO.FileMode]::CreateNew)
    try {
        $zip = [IO.Compression.ZipArchive]::new($stream, [IO.Compression.ZipArchiveMode]::Create)
        try {
            foreach ($relative in $entries) {
                $entry = $zip.CreateEntry("$packageName/$relative", [IO.Compression.CompressionLevel]::Optimal)
                $entry.LastWriteTime = $entryTime
                $out = $entry.Open()
                try {
                    $in = [IO.File]::OpenRead((Join-Path $stage $relative))
                    try { $in.CopyTo($out) } finally { $in.Dispose() }
                } finally {
                    $out.Dispose()
                }
            }
        } finally {
            $zip.Dispose()
        }
    } finally {
        $stream.Dispose()
    }

    $zipHash = Get-FileSha256 -Path $zipPath
    # sha256sum format: "<hash>  <file name>".
    [IO.File]::WriteAllText($shaPath, "$zipHash  $packageName.zip`n", [Text.UTF8Encoding]::new($false))
} finally {
    Pop-Location
}

Write-Host ''
Write-Host "Package:  $zipPath" -ForegroundColor Green
Write-Host "SHA-256:  $zipHash"
Write-Host "Size:     $((Get-Item -LiteralPath $zipPath).Length) bytes"
$zipPath
