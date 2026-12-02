# SPDX-License-Identifier: GPL-3.0-or-later
<#
.SYNOPSIS
    Formats, lints and tests the Rust workspace on x64, and the crates linked
    into the provider DLL on x86.

.DESCRIPTION
    Always runs cargo fmt --check, the hardware access guard and the provider
    DLL dependency guard. Then clippy -D warnings and the tests on x64 (whole
    workspace or -Package), and clippy and the tests of the x86 set
    (logicontrol-common, -protocol, -ipc, -ffb and -e2e) on
    i686-pc-windows-msvc. Only the provider DLL ships as 32-bit code.

    Never touches physical hardware: LOGICONTROL_FORBID_HID=1 makes the Win32
    HID backend refuse to enumerate or open devices, and the script verifies
    that only the broker binary can enable that backend at all. The
    dependency guard verifies that the provider DLL links neither serde,
    serde_json nor time.

.PARAMETER SkipX86
    Skip the i686-pc-windows-msvc clippy and tests.

.PARAMETER SkipX64
    Skip the x86_64 clippy and tests. CI runs the x64 and x86 halves as two
    parallel jobs; fmt and both guards always run.

.PARAMETER Package
    Limit clippy and tests to these packages (default: the whole workspace).
#>
[CmdletBinding()]
param(
    [switch] $SkipX86,
    [switch] $SkipX64,
    [string[]] $Package = @()
)

$ErrorActionPreference = 'Stop'
Set-StrictMode -Version Latest

$repo = Resolve-Path (Join-Path $PSScriptRoot '..\..')
Set-Location $repo
$env:LOGICONTROL_FORBID_HID = '1'

function Invoke-Step {
    param([string] $Name, [scriptblock] $Body)
    Write-Host "==> $Name" -ForegroundColor Cyan
    & $Body
    if ($LASTEXITCODE -ne 0) {
        throw "$Name failed with exit code $LASTEXITCODE."
    }
}

[string[]] $scope = if ($Package.Count -gt 0) { $Package | ForEach-Object { '-p'; $_ } } else { @('--workspace') }

# Crates that must also build and pass their tests as 32-bit code, because they
# are linked into the x86 DirectInput provider DLL.
$x86Packages = @('logicontrol-common', 'logicontrol-protocol', 'logicontrol-ipc', 'logicontrol-ffb', 'logicontrol-e2e')

Invoke-Step 'cargo fmt --check' { cargo fmt --all --check }

Invoke-Step 'hardware access guard' {
    # Only logicontrol-broker may enable logicontrol-hid/win32, in its manifest
    # or through a feature of its own.
    $manifests = @(Get-Item Cargo.toml) + @(Get-ChildItem crates -Recurse -Filter Cargo.toml)
    foreach ($manifest in $manifests) {
        if ($manifest.Directory.Name -in @('logicontrol-broker', 'logicontrol-hid')) { continue }
        $text = Get-Content $manifest.FullName -Raw
        if ($text -match '(?s)logicontrol-hid\s*=\s*\{[^}]*"win32"' -or $text -match 'logicontrol-hid\??/win32') {
            throw "$($manifest.FullName) enables logicontrol-hid/win32. Only logicontrol-broker may."
        }
    }
    # No test source outside the HID crate's own backend may name the real backend.
    $hits = Get-ChildItem crates -Recurse -Include *.rs |
        Where-Object {
            $_.FullName -match '\\(tests|examples|benches)\\' -and
            $_.FullName -notmatch '\\logicontrol-hid\\src\\win32'
        } |
        Select-String -Pattern 'logicontrol_hid::win32|hid::win32::' -List
    if ($hits) {
        throw "Tests must not reference the Win32 HID backend:`n$($hits | Out-String)"
    }
    $global:LASTEXITCODE = 0
}

Invoke-Step 'provider DLL dependency guard' {
    # The provider DLL's own (non-dev, non-build) dependency closure, without
    # proc-macro crates and their host-only dependencies, as cargo resolves it
    # for the DLL alone on the 32-bit target. serde, serde_json and time come
    # in only through logicontrol-protocol/control or logicontrol-common/serde,
    # which the DLL must not enable.
    $tree = @(cargo tree -p logicontrol-ffb -e normal,no-proc-macro --target i686-pc-windows-msvc --locked --prefix none)
    if ($LASTEXITCODE -ne 0) { return }
    if (-not ($tree -match '^logicontrol-ffb v')) {
        throw "cargo tree did not list logicontrol-ffb:`n$($tree | Out-String)"
    }
    $banned = @($tree -match '^(serde|serde_json|time) v' | Sort-Object -Unique)
    if ($banned.Count -gt 0) {
        throw "The provider DLL depends on serde, serde_json or time:`n$($banned | Out-String)"
    }
}

if (-not $SkipX64) {
    Invoke-Step 'cargo clippy (x64)' { cargo clippy @scope --all-targets --locked -- -D warnings }
    Invoke-Step 'cargo test (x64)' { cargo test @scope --locked }
}

if (-not $SkipX86) {
    [string[]] $x86Scope = @($x86Packages |
        Where-Object { $Package.Count -eq 0 -or $Package -contains $_ } |
        ForEach-Object { '-p'; $_ })
    if ($x86Scope.Count -gt 0) {
        Invoke-Step 'cargo clippy (x86)' {
            cargo clippy @x86Scope --all-targets --locked --target i686-pc-windows-msvc -- -D warnings
        }
        Invoke-Step 'cargo test (x86)' {
            cargo test @x86Scope --locked --target i686-pc-windows-msvc
        }
    }
}

Write-Host 'All checks passed.' -ForegroundColor Green
