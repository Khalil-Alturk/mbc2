#Requires -Version 5.1
<#
.SYNOPSIS
Locate mbc2-cli on PATH or download the latest official Windows release binary.
Prints the resolved path to mbc2-cli.exe on stdout; status logs go to stderr.
#>
param(
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
$ProgressPreference = 'SilentlyContinue'

function Log([string]$msg) {
    [Console]::Error.WriteLine("[mbc2] $msg")
}

if (-not $Force) {
    $cmd = Get-Command mbc2-cli -ErrorAction SilentlyContinue
    if ($cmd) {
        Write-Output $cmd.Source
        exit 0
    }
}

$installDir = Join-Path $env:LOCALAPPDATA "mbc2\bin"
$binPath = Join-Path $installDir "mbc2-cli.exe"

if ((-not $Force) -and (Test-Path $binPath)) {
    Write-Output $binPath
    exit 0
}

$arch = $env:PROCESSOR_ARCHITECTURE
if ($arch -ne "AMD64") {
    Log "No prebuilt Windows binary for architecture '$arch'."
    Log "Build from source: cargo install --git https://github.com/Khalil-Alturk/mbc2 --bin mbc2-cli"
    exit 1
}

$asset = "mbc2-windows-x86_64.zip"
$baseUrl = "https://github.com/Khalil-Alturk/mbc2/releases/latest/download"
$tmpDir = Join-Path ([System.IO.Path]::GetTempPath()) ("mbc2-install-" + [System.Guid]::NewGuid().ToString("N"))

try {
    New-Item -ItemType Directory -Force -Path $tmpDir | Out-Null
    $archivePath = Join-Path $tmpDir $asset
    $sumsPath = Join-Path $tmpDir "SHA256SUMS.txt"

    Log "Downloading $asset from latest release..."
    Invoke-WebRequest -Uri "$baseUrl/$asset" -OutFile $archivePath -UseBasicParsing
    Invoke-WebRequest -Uri "$baseUrl/SHA256SUMS.txt" -OutFile $sumsPath -UseBasicParsing

    $expected = $null
    foreach ($line in (Get-Content $sumsPath)) {
        if ($line -match '^([0-9a-fA-F]{64})\s+\*?(.+)$' -and $Matches[2].Trim() -eq $asset) {
            $expected = $Matches[1].ToLowerInvariant()
            break
        }
    }
    if (-not $expected) {
        throw "Could not find $asset in SHA256SUMS.txt"
    }

    $actual = (Get-FileHash -Algorithm SHA256 -Path $archivePath).Hash.ToLowerInvariant()
    if ($actual -ne $expected) {
        throw "SHA-256 mismatch for $asset (expected $expected, got $actual)"
    }
    Log "SHA-256 verified."

    $extractDir = Join-Path $tmpDir "extract"
    Expand-Archive -Path $archivePath -DestinationPath $extractDir -Force

    $foundCli = Get-ChildItem -Path $extractDir -Recurse -Filter "mbc2-cli.exe" | Select-Object -First 1
    if (-not $foundCli) {
        throw "mbc2-cli.exe not found inside $asset"
    }

    New-Item -ItemType Directory -Force -Path $installDir | Out-Null
    Copy-Item -Path $foundCli.FullName -Destination $binPath -Force

    $foundGui = Get-ChildItem -Path $extractDir -Recurse -Filter "mbc2.exe" | Select-Object -First 1
    if ($foundGui) {
        Copy-Item -Path $foundGui.FullName -Destination (Join-Path $installDir "mbc2.exe") -Force
    }

    Log "Installed to $installDir"
    Write-Output $binPath
}
finally {
    if (Test-Path $tmpDir) {
        Remove-Item -Recurse -Force $tmpDir -ErrorAction SilentlyContinue
    }
}
