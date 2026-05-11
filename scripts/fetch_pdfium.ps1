<#
.SYNOPSIS
Fetch the prebuilt pdfium.dll required by printdog-filter at runtime.

.DESCRIPTION
The Filter binds to pdfium dynamically via `Pdfium::bind_to_system_library()`
(driver/filter/src/pdf/pdfium.rs). pdfium.dll must be reachable on the OS
DLL search path — in production it is installed alongside printdog_filter.dll
inside the v4 driver package; in dev it sits at target/<Configuration>/pdfium.dll
so cargo test / cargo run pick it up.

Source: https://github.com/bblanchon/pdfium-binaries/releases (chromium-tracking
prebuilds). The script downloads the pdfium-windows-x64 archive, extracts
pdfium.dll, and copies it into target/<Configuration>/. A SHA256 may be
supplied via -Sha256 to pin against a known-good build; without it the
script trusts the GitHub release artifact.

To upgrade the pinned version: bump $DefaultReleaseTag below, run this script
once on a trusted machine to compute the new SHA256, and commit both.

.PARAMETER ReleaseTag
GitHub release tag in bblanchon/pdfium-binaries. Defaults to a known-good
chromium build pinned in this script. Use "latest" to fetch the newest.

.PARAMETER Configuration
cargo profile dir (debug / release). Defaults to release. Output ends up at
target/<Configuration>/pdfium.dll.

.PARAMETER Sha256
Expected SHA256 of pdfium.dll (after extraction). Recommended; leave empty
to skip verification.

.PARAMETER Force
Overwrite an existing pdfium.dll. Default behavior is skip-if-present so
re-running is cheap.

.PARAMETER OutputDir
Override the destination directory. Defaults to target/<Configuration>/
relative to the repo root. Useful for staging into a dist tree.

.EXAMPLE
.\scripts\fetch_pdfium.ps1
Downloads the pinned release into target/release/pdfium.dll.

.EXAMPLE
.\scripts\fetch_pdfium.ps1 -ReleaseTag latest -Force
Re-fetches the latest GitHub release, replacing any existing dll.
#>
param(
    [string]$ReleaseTag    = "",
    [string]$Configuration = "release",
    [string]$Sha256        = "",
    [switch]$Force,
    [string]$OutputDir     = ""
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

# Pinned chromium-tracking release. Keep this aligned with the default
# pdfium-render 0.8.x binding surface (currently `pdfium_7543` in
# pdfium-render 0.8.37). Bump together with pdfium-render in
# driver/filter/Cargo.toml, then re-run with -Force on a trusted machine to
# refresh the recorded SHA256.
$DefaultReleaseTag = "chromium/7543"

# Repo root = parent of this script's directory.
$Repo = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path

if (-not $ReleaseTag) { $ReleaseTag = $DefaultReleaseTag }

if (-not $OutputDir) {
    $OutputDir = Join-Path $Repo "target\$Configuration"
}
if (-not (Test-Path $OutputDir)) {
    New-Item -ItemType Directory -Force -Path $OutputDir | Out-Null
}
$OutputDll = Join-Path $OutputDir "pdfium.dll"

if ((Test-Path $OutputDll) -and -not $Force) {
    Write-Host "pdfium.dll already present at $OutputDll (use -Force to overwrite)"
    exit 0
}

# Resolve release tag → tarball URL. "latest" hits the redirect endpoint;
# anything else is treated as an exact tag.
if ($ReleaseTag -eq "latest") {
    $ApiUrl = "https://api.github.com/repos/bblanchon/pdfium-binaries/releases/latest"
} else {
    $EncodedTag = [System.Uri]::EscapeDataString($ReleaseTag)
    $ApiUrl = "https://api.github.com/repos/bblanchon/pdfium-binaries/releases/tags/$EncodedTag"
}

Write-Host "==> Querying $ApiUrl"
try {
    $Release = Invoke-RestMethod -Uri $ApiUrl -Headers @{ "User-Agent" = "printdog-fetch-pdfium" }
} catch {
    throw "Failed to query GitHub release '$ReleaseTag': $($_.Exception.Message). " +
          "If you are behind a proxy, set HTTPS_PROXY before running."
}

# bblanchon ships per-platform tgz archives. Names look like:
#   pdfium-win-x64.tgz   (newer)
#   pdfium-windows-x64.tgz (older)
$Asset = $Release.assets |
    Where-Object { $_.name -in @("pdfium-win-x64.tgz", "pdfium-windows-x64.tgz") } |
    Select-Object -First 1
if (-not $Asset) {
    throw "Release '$ReleaseTag' has no Windows x64 asset (pdfium-win-x64.tgz / pdfium-windows-x64.tgz). " +
          "Pick a different tag with -ReleaseTag or open the release page to find the right asset."
}

$AssetUrl  = $Asset.browser_download_url
$AssetName = $Asset.name
Write-Host "==> Downloading $AssetName from $AssetUrl"

$TempDir = Join-Path $env:TEMP ("printdog-pdfium-" + [Guid]::NewGuid().ToString("N").Substring(0, 8))
New-Item -ItemType Directory -Force -Path $TempDir | Out-Null
try {
    $Tarball = Join-Path $TempDir $AssetName
    Invoke-WebRequest -Uri $AssetUrl -OutFile $Tarball -UseBasicParsing -Headers @{
        "User-Agent" = "printdog-fetch-pdfium"
    }

    Write-Host "==> Extracting $Tarball"
    # Windows 10 1803+ ships tar.exe. tar handles .tgz natively.
    $tar = Get-Command tar -ErrorAction SilentlyContinue
    if (-not $tar) {
        throw "tar.exe not found on PATH. Windows 10 1803+ ships tar; on older OS install one or unzip manually."
    }
    & tar -xzf $Tarball -C $TempDir
    if ($LASTEXITCODE -ne 0) { throw "tar extraction failed ($LASTEXITCODE)" }

    # Layout inside the archive: bin/pdfium.dll
    $DllInArchive = Get-ChildItem -Path $TempDir -Recurse -Filter pdfium.dll |
        Select-Object -First 1
    if (-not $DllInArchive) {
        throw "Extracted archive does not contain pdfium.dll. Archive structure may have changed; inspect $TempDir manually."
    }

    if ($Sha256) {
        $actual = (Get-FileHash -Algorithm SHA256 -LiteralPath $DllInArchive.FullName).Hash
        if ($actual -ne $Sha256.ToUpper()) {
            throw "pdfium.dll SHA256 mismatch. Expected $Sha256, got $actual. Refusing to install untrusted binary."
        }
        Write-Host "==> SHA256 verified: $actual"
    }

    Copy-Item -LiteralPath $DllInArchive.FullName -Destination $OutputDll -Force
    Write-Host ""
    Write-Host "pdfium.dll installed: $OutputDll"
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $OutputDll).Hash
    Write-Host "SHA256:               $hash"
    Write-Host ""
    Write-Host "Pin this hash by re-running with -Sha256 $hash to detect upstream tampering on subsequent fetches."
} finally {
    if (Test-Path $TempDir) {
        Remove-Item -LiteralPath $TempDir -Recurse -Force -ErrorAction SilentlyContinue
    }
}
