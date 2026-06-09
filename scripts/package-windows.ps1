param(
    [switch]$SkipBuild,
    [string]$Configuration = "release"
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$Repo = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$DistRoot = Join-Path $Repo "target\dist"
$Stage = Join-Path $DistRoot "printdog-windows"
$Zip = Join-Path $DistRoot "printdog-windows.zip"

function Assert-UnderRepoTarget([string]$Path) {
    $full = [System.IO.Path]::GetFullPath($Path)
    $target = [System.IO.Path]::GetFullPath((Join-Path $Repo "target"))
    if (-not $full.StartsWith($target, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "Refusing to modify path outside repo target: $full"
    }
    return $full
}

function Copy-PackageFile([string]$Source, [string]$Destination) {
    if (-not (Test-Path $Source)) {
        throw "Missing package source: $Source"
    }
    Copy-Item -LiteralPath $Source -Destination $Destination -Force
}

if (-not $SkipBuild) {
    cargo fmt --all -- --check
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    cargo test --workspace -- --nocapture
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    cargo build --release --bins
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
    # The v4 filter is excluded from `default-members` so an explicit -p is
    # required. Bundling it makes the dist self-contained for `v4_dev_install.ps1`.
    cargo build --release -p printdog-filter
    if ($LASTEXITCODE -ne 0) { exit $LASTEXITCODE }
}

$Stage = Assert-UnderRepoTarget $Stage
$Zip = Assert-UnderRepoTarget $Zip

if (Test-Path $Stage) {
    Remove-Item -LiteralPath $Stage -Recurse -Force
}
New-Item -ItemType Directory -Force -Path $Stage | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $Stage "docs") | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $Stage "driver\inf") | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $Stage "scripts") | Out-Null

$exe = Join-Path $Repo "target\$Configuration\printdog.exe"
$logsExe = Join-Path $Repo "target\$Configuration\printdog-logs.exe"
Copy-PackageFile $exe (Join-Path $Stage "printdog.exe")
Copy-PackageFile $logsExe (Join-Path $Stage "printdog-logs.exe")
Copy-PackageFile (Join-Path $Repo "packaging\windows\install.ps1") (Join-Path $Stage "install.ps1")
Copy-PackageFile (Join-Path $Repo "packaging\windows\uninstall.ps1") (Join-Path $Stage "uninstall.ps1")
Copy-PackageFile (Join-Path $Repo "packaging\windows\print-test.ps1") (Join-Path $Stage "print-test.ps1")
Copy-PackageFile (Join-Path $Repo "packaging\windows\default-printer-bench.ps1") (Join-Path $Stage "default-printer-bench.ps1")
Copy-PackageFile (Join-Path $Repo "packaging\windows\README.md") (Join-Path $Stage "README.md")
Copy-PackageFile (Join-Path $Repo "printdog.example.toml") (Join-Path $Stage "printdog.example.toml")
Copy-PackageFile (Join-Path $Repo "docs\DEPLOYMENT.md") (Join-Path $Stage "docs\DEPLOYMENT.md")
Copy-PackageFile (Join-Path $Repo "docs\WINDOWS_PRODUCTION_TEST.md") (Join-Path $Stage "docs\WINDOWS_PRODUCTION_TEST.md")
Copy-PackageFile (Join-Path $Repo "docs\PERFORMANCE_LOGS.md") (Join-Path $Stage "docs\PERFORMANCE_LOGS.md")
Copy-PackageFile (Join-Path $Repo "docs\V4_DRIVER_ARCHITECTURE.md") (Join-Path $Stage "docs\V4_DRIVER_ARCHITECTURE.md")
Copy-PackageFile (Join-Path $Repo "docs\V4_TROUBLESHOOTING.md") (Join-Path $Stage "docs\V4_TROUBLESHOOTING.md")

# v4 driver tree (filter dll + INF + manifest + dev install scripts)
Copy-PackageFile (Join-Path $Repo "target\$Configuration\printdog_filter.dll") (Join-Path $Stage "driver\printdog_filter.dll")
Copy-PackageFile (Join-Path $Repo "driver\inf\PrintDog.inf") (Join-Path $Stage "driver\inf\PrintDog.inf")
Copy-PackageFile (Join-Path $Repo "driver\inf\PrintDog-PDC.xml") (Join-Path $Stage "driver\inf\PrintDog-PDC.xml")
Copy-PackageFile (Join-Path $Repo "driver\inf\PrintDog-manifest.ini") (Join-Path $Stage "driver\inf\PrintDog-manifest.ini")
Copy-PackageFile (Join-Path $Repo "driver\inf\PrintDog-pipelineconfig.xml") (Join-Path $Stage "driver\inf\PrintDog-pipelineconfig.xml")
Copy-PackageFile (Join-Path $Repo "driver\README.md") (Join-Path $Stage "driver\README.md")
Copy-PackageFile (Join-Path $Repo "scripts\v4_dev_install.ps1") (Join-Path $Stage "scripts\v4_dev_install.ps1")
Copy-PackageFile (Join-Path $Repo "scripts\v4_dev_uninstall.ps1") (Join-Path $Stage "scripts\v4_dev_uninstall.ps1")
Copy-PackageFile (Join-Path $Repo "scripts\v4_purge_queue.ps1") (Join-Path $Stage "scripts\v4_purge_queue.ps1")
Copy-PackageFile (Join-Path $Repo "scripts\v4_mock_filter.ps1") (Join-Path $Stage "scripts\v4_mock_filter.ps1")
Copy-PackageFile (Join-Path $Repo "scripts\fetch_pdfium.ps1") (Join-Path $Stage "scripts\fetch_pdfium.ps1")

# pdfium.dll: required at runtime by printdog_filter.dll (PDF backend).
# Copy it next to the filter DLL when present. If absent, emit a clear
# warning telling the operator how to fetch it; install path can still
# proceed by falling back to the stub backend (PRINTDOG_FILTER_PDF_BACKEND=stub).
$PdfiumSource = Join-Path $Repo "target\$Configuration\pdfium.dll"
if (Test-Path $PdfiumSource) {
    Copy-PackageFile $PdfiumSource (Join-Path $Stage "driver\pdfium.dll")
    $hash = (Get-FileHash -Algorithm SHA256 -LiteralPath $PdfiumSource).Hash
    Write-Host "Bundled pdfium.dll: $PdfiumSource"
    Write-Host "  SHA256: $hash"
} else {
    Write-Warning "pdfium.dll missing at $PdfiumSource. The dist will install but the v4 filter will fall back to the stub (raw XPS) backend until pdfium.dll is supplied. Run scripts\fetch_pdfium.ps1 before re-running this script."
}

if (Test-Path $Zip) {
    Remove-Item -LiteralPath $Zip -Force
}
Compress-Archive -Path (Join-Path $Stage "*") -DestinationPath $Zip -Force

Write-Host "Package created:"
Write-Host "  $Zip"
Write-Host "Stage directory:"
Write-Host "  $Stage"
