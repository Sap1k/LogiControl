# SPDX-License-Identifier: GPL-3.0-or-later
<#
.SYNOPSIS
    Checks a packaged LogiControl zip without hardware and without registering
    anything.

.DESCRIPTION
    1. Verifies the .sha256 file next to the zip.
    2. Extracts the zip into a fresh folder under the output directory.
    3. Checks that the package contains exactly the expected files and that
       manifest.json lists every one of them with the right size and SHA-256.
    4. Checks the PE machine type and image kind of every binary, and that both
       provider DLLs export exactly DllGetClassObject and DllCanUnloadNow.
    5. Starts each executable with --version (and LOGICONTROL_FORBID_HID=1, a
       private IPC instance name) and requires it to exit by itself within a
       timeout and without crashing. If it exits with 0, its output must
       contain the package version.

    The provider DLLs are only read, never loaded, and nothing is registered.
    LogiControl.Setup.exe is started only with --version: a registration tool
    must not change the system for that argument.

.PARAMETER Package
    Path to LogiControl-<version>-windows-x64.zip.

.PARAMETER TimeoutSeconds
    How long each executable may run before it is killed and the test fails.
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory)] [string] $Package,
    [int] $TimeoutSeconds = 20
)

Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'

Import-Module (Join-Path $PSScriptRoot 'LogiControl.Release.psm1') -Force

$Package = (Resolve-Path -LiteralPath $Package).Path
$packageName = [IO.Path]::GetFileNameWithoutExtension($Package)
if ($packageName -notmatch '^LogiControl-(?<version>.+)-windows-x64$') {
    throw "Unexpected package name '$packageName'."
}
$version = $Matches.version
$failures = [Collections.Generic.List[string]]::new()

function Add-Failure([string] $Message) {
    $failures.Add($Message)
    if ($env:GITHUB_ACTIONS -eq 'true') { Write-Host "::error::$Message" } else { Write-Host "FAIL $Message" -ForegroundColor Red }
}
function Add-Warning([string] $Message) {
    if ($env:GITHUB_ACTIONS -eq 'true') { Write-Host "::warning::$Message" } else { Write-Warning $Message }
}

# --- Checksum file --------------------------------------------------------------
$shaFile = "$Package.sha256"
if (-not (Test-Path -LiteralPath $shaFile -PathType Leaf)) {
    Add-Failure "Missing checksum file $shaFile."
} else {
    $expected = ((Get-Content -LiteralPath $shaFile -Raw).Trim() -split '\s+')
    $actual = Get-FileSha256 -Path $Package
    if ($expected.Count -ne 2 -or $expected[0] -ne $actual -or $expected[1] -ne [IO.Path]::GetFileName($Package)) {
        Add-Failure "Checksum file does not match: '$($expected -join ' ')' vs '$actual  $([IO.Path]::GetFileName($Package))'."
    }
}

# --- Extract --------------------------------------------------------------------
$extractRoot = Join-Path (Split-Path $Package) "smoke-$packageName"
if (Test-Path -LiteralPath $extractRoot) { Remove-Item -LiteralPath $extractRoot -Recurse -Force }
Expand-Archive -LiteralPath $Package -DestinationPath $extractRoot
$root = Join-Path $extractRoot $packageName
if (-not (Test-Path -LiteralPath $root -PathType Container)) {
    throw "The zip does not contain the top-level folder $packageName/."
}
$topLevel = @(Get-ChildItem -LiteralPath $extractRoot -Force)
if ($topLevel.Count -ne 1) {
    Add-Failure "The zip has $($topLevel.Count) top-level entries; expected only $packageName/."
}

# --- File set and manifest ------------------------------------------------------
$binaries = Get-PackageBinaries
$expectedFiles = @($binaries.Name) + @((Get-PackageDocuments).Target) + @((Get-LicenseBundleName), 'manifest.json') |
    Sort-Object -CaseSensitive
$actualFiles = @(Get-ChildItem -LiteralPath $root -Recurse -File |
    ForEach-Object { [IO.Path]::GetRelativePath($root, $_.FullName).Replace('\', '/') } |
    Sort-Object -CaseSensitive)
$diff = Compare-Object -ReferenceObject $expectedFiles -DifferenceObject $actualFiles -CaseSensitive
foreach ($d in @($diff)) {
    if ($d.SideIndicator -eq '<=') { Add-Failure "Missing from package: $($d.InputObject)" }
    else { Add-Failure "Unexpected file in package: $($d.InputObject)" }
}

$manifest = Get-Content -LiteralPath (Join-Path $root 'manifest.json') -Raw | ConvertFrom-Json
if ($manifest.version -ne $version) { Add-Failure "manifest.json version $($manifest.version) does not match the package name ($version)." }
if ($manifest.commit -notmatch '^[0-9a-f]{40}$') { Add-Failure "manifest.json commit '$($manifest.commit)' is not a full commit id." }
if ($manifest.dirty) { Add-Warning 'manifest.json says the package was built from a dirty working tree.' }
$listed = @($manifest.files | ForEach-Object { $_.path } | Sort-Object -CaseSensitive)
$unlisted = @($actualFiles | Where-Object { $_ -ne 'manifest.json' -and $listed -cnotcontains $_ })
foreach ($u in $unlisted) { Add-Failure "manifest.json does not list $u." }
foreach ($entry in $manifest.files) {
    $path = Join-Path $root $entry.path
    if (-not (Test-Path -LiteralPath $path -PathType Leaf)) { Add-Failure "manifest.json lists missing file $($entry.path)."; continue }
    $item = Get-Item -LiteralPath $path
    if ($item.Length -ne $entry.size) { Add-Failure "$($entry.path): size $($item.Length) != manifest $($entry.size)." }
    if ((Get-FileSha256 -Path $path) -ne $entry.sha256) { Add-Failure "$($entry.path): SHA-256 does not match manifest.json." }
}

# --- PE headers and exports -----------------------------------------------------
foreach ($binary in $binaries) {
    $path = Join-Path $root $binary.Name
    if (-not (Test-Path -LiteralPath $path)) { continue }
    try {
        $info = Assert-PackageBinary -Path $path -Machine $binary.Machine -Kind $binary.Kind
        $detail = if ($binary.Kind -eq 'dll') { "exports $($info.Exports -join ', ')" } else { "subsystem $($info.Subsystem)" }
        Write-Host ("  ok  {0,-26} {1} {2}, {3}" -f $binary.Name, $info.Machine, $binary.Kind, $detail)
    } catch {
        Add-Failure $_.Exception.Message
    }
}

# --- Start the executables ------------------------------------------------------
# NTSTATUS-style exit codes (0xC0000135 missing DLL, 0xC0000005 access violation,
# 0xC0000409 fail-fast, ...) come back as negative Int32 values. 101 is a Rust
# panic.
foreach ($binary in @($binaries | Where-Object Kind -eq 'exe')) {
    $path = Join-Path $root $binary.Name
    if (-not (Test-Path -LiteralPath $path)) { continue }
    $psi = [Diagnostics.ProcessStartInfo]::new($path)
    $psi.ArgumentList.Add('--version')
    $psi.UseShellExecute = $false
    $psi.CreateNoWindow = $true
    $psi.RedirectStandardOutput = $true
    $psi.RedirectStandardError = $true
    $psi.RedirectStandardInput = $true
    $psi.WorkingDirectory = $root
    $psi.Environment['LOGICONTROL_FORBID_HID'] = '1'
    $psi.Environment['LOGICONTROL_IPC_INSTANCE'] = "smoke-$PID-$([guid]::NewGuid().ToString('N'))"
    try {
        $process = [Diagnostics.Process]::Start($psi)
    } catch {
        Add-Failure "$($binary.Name) could not be started: $($_.Exception.Message)"
        continue
    }
    $process.StandardInput.Close()
    $stdoutTask = $process.StandardOutput.ReadToEndAsync()
    $stderrTask = $process.StandardError.ReadToEndAsync()
    if (-not $process.WaitForExit($TimeoutSeconds * 1000)) {
        $process.Kill($true)
        $process.WaitForExit()
        Add-Failure "$($binary.Name) --version did not exit within $TimeoutSeconds s and was killed."
        continue
    }
    $process.WaitForExit()
    $output = ($stdoutTask.Result + $stderrTask.Result).Trim()
    $code = $process.ExitCode
    $firstLine = ($output -split "`r?`n")[0]
    if ($code -lt 0 -or $code -eq 101) {
        Add-Failure ("{0} --version crashed with exit code {1} (0x{2:X8}). Output: {3}" -f $binary.Name, $code, $code, $output)
    } elseif ($code -eq 0) {
        if ($output -notmatch [regex]::Escape($version)) {
            Add-Failure "$($binary.Name) --version exited with 0 but did not print version $version. Output: $output"
        } else {
            Write-Host ("  ok  {0,-26} --version: {1}" -f $binary.Name, $firstLine)
        }
    } else {
        # The binaries do not all implement --version yet; starting and exiting
        # cleanly still proves that the image loads (static CRT, imports).
        Add-Warning "$($binary.Name) --version exited with $code (no --version support yet?). Output: $firstLine"
    }
}

Remove-Item -LiteralPath $extractRoot -Recurse -Force

if ($failures.Count -gt 0) {
    throw "Smoke test failed with $($failures.Count) problem(s)."
}
Write-Host "Smoke test passed for $packageName." -ForegroundColor Green
