<#
.SYNOPSIS
PrintDog v4 driver — DEVELOPER install (test signing).

.DESCRIPTION
For day-to-day Filter development. Steps:
  1. Verify admin + Windows version (>= 10).
  2. Build the filter cdylib (cargo build -p printdog-filter).
  3. Stage driver files (DLL + INF + manifest) into a working dir.
  4. Run inf2cat to produce PrintDog.cat from PrintDog.inf.
  5. Create / re-use a self-signed test cert in Cert:\CurrentUser\My
     and install it into TrustedPublisher + Root so Windows trusts it.
  6. Sign the DLL and the .cat with that cert (signtool).
  7. (One-time) Enable Windows test signing mode — REBOOT REQUIRED.
  8. pnputil /add-driver INF /install.
  9. Add-Printer "PrintDog V4" pointing at the installed driver.

This script is for DEV machines you control. P4 will replace it with an
EV-cert + WHQL workflow that runs unattended on customer machines.

.PARAMETER Configuration
cargo build profile. Defaults to "release".

.PARAMETER PrinterName
Display name for the installed printer. Defaults to "PrintDog V4".

.PARAMETER DriverName
v4 driver model name as declared in PrintDog.inf. Must match the INF.

.PARAMETER PortName
Local port for the printer. We use a synthetic name; the daemon's pipe
is the real sink.

.PARAMETER SkipBuild
Skip cargo build (assume the DLL is already at target/release/).

.PARAMETER SkipTestSigning
Don't enable test signing mode. Useful if it's already on or you're
running in a VM with secure boot off.
#>
param(
    [string]$Configuration = "release",
    [string]$PrinterName   = "PrintDog V4",
    [string]$DriverName    = "PrintDog Virtual Printer",
    [string]$PortName      = "PRINTDOGV4PORT",
    [switch]$SkipBuild,
    [switch]$SkipTestSigning
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

# -----------------------------------------------------------------------
# Pre-flight
# -----------------------------------------------------------------------

function Assert-Admin {
    $current = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($current)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "v4_dev_install.ps1 must run elevated (right-click PowerShell → Run as Administrator)."
    }
}

function Find-Tool([string]$name) {
    $cmd = Get-Command $name -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }

    # Fall back to Windows Kits paths.
    $kit = "C:\Program Files (x86)\Windows Kits\10\bin"
    if (Test-Path $kit) {
        $hit = Get-ChildItem $kit -Recurse -Filter "$name.exe" -ErrorAction SilentlyContinue |
            Where-Object { $_.FullName -match "x64" } |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($hit) { return $hit.FullName }
    }
    throw "Required tool not found: $name. Install Windows SDK / WDK and ensure signtool / inf2cat are on PATH."
}

Assert-Admin
# Resolve repo root. Two layouts are supported:
#   - dev / repo:  scripts\v4_dev_install.ps1  (sibling: target\, driver\)
#   - distribution: scripts\v4_dev_install.ps1 inside printdog-windows\
#                  (sibling: driver\printdog_filter.dll, driver\inf\, ...)
$Repo       = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$DriverInf  = Join-Path $Repo "driver\inf\PrintDog.inf"
$DriverFiles = @(
    "PrintDog.inf",
    "PrintDog-PDC.xml",
    "PrintDog-manifest.ini",
    "PrintDog-pipelineconfig.xml"
)
$Stage      = Join-Path $Repo "target\v4-staging"

# Locate the filter DLL: dist layout first, repo cargo target second.
$DllSource = $null
foreach ($candidate in @(
    (Join-Path $Repo "driver\printdog_filter.dll"),
    (Join-Path $Repo "target\$Configuration\printdog_filter.dll")
)) {
    if (Test-Path $candidate) { $DllSource = $candidate; break }
}

# Locate pdfium.dll (PDF backend the filter binds to at runtime). Same
# two-layout search. Missing pdfium is non-fatal: install proceeds and the
# filter falls back to the stub passthrough backend, but the daemon will
# receive raw XPS bytes instead of a real PDF until pdfium.dll is supplied.
$PdfiumSource = $null
foreach ($candidate in @(
    (Join-Path $Repo "driver\pdfium.dll"),
    (Join-Path $Repo "target\$Configuration\pdfium.dll")
)) {
    if (Test-Path $candidate) { $PdfiumSource = $candidate; break }
}

foreach ($file in $DriverFiles) {
    $path = Join-Path $Repo "driver\inf\$file"
    if (-not (Test-Path $path)) { throw "Missing driver file: $path" }
}
# In dist layout we cannot cargo build (no source); enforce SkipBuild.
$IsDist = Test-Path (Join-Path $Repo "driver\printdog_filter.dll")
if ($IsDist -and -not $SkipBuild) {
    Write-Host "Distribution layout detected (driver\printdog_filter.dll exists). Forcing -SkipBuild."
    $SkipBuild = $true
}

# -----------------------------------------------------------------------
# 1. Build
# -----------------------------------------------------------------------

if (-not $SkipBuild) {
    Write-Host "==> cargo build -p printdog-filter --$Configuration"
    Push-Location $Repo
    try {
        $cargoArgs = @("build", "-p", "printdog-filter")
        if ($Configuration -eq "release") { $cargoArgs += "--release" }
        & cargo @cargoArgs
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }
    } finally {
        Pop-Location
    }
}
if (-not $DllSource -or -not (Test-Path $DllSource)) {
    throw "Filter DLL not found. Looked in:`n  driver\printdog_filter.dll (dist)`n  target\$Configuration\printdog_filter.dll (repo)`nBuild it (cargo build --release -p printdog-filter) or run from the dist zip."
}

# -----------------------------------------------------------------------
# 2. Stage driver files
# -----------------------------------------------------------------------

if (Test-Path $Stage) { Remove-Item $Stage -Recurse -Force }
New-Item -ItemType Directory -Force -Path $Stage | Out-Null
Copy-Item $DllSource (Join-Path $Stage "printdog_filter.dll")
foreach ($file in $DriverFiles) {
    Copy-Item (Join-Path $Repo "driver\inf\$file") (Join-Path $Stage $file)
}

# pdfium.dll is referenced from PrintDog.inf [PrintDog.CopyFiles]. If we
# don't stage it pnputil will reject the package with "file not found".
# Two recovery paths:
#   1. dev mode → run scripts\fetch_pdfium.ps1 to populate target\release\
#   2. accept stub backend → set PRINTDOG_FILTER_PDF_BACKEND=stub on the
#      daemon side; we still need to keep the INF consistent though, so we
#      drop a tiny placeholder DLL is NOT ok here — the only safe thing is
#      to require pdfium.dll for install.
if (-not $PdfiumSource) {
    $fetchHint = Join-Path $Repo "scripts\fetch_pdfium.ps1"
    throw @"
pdfium.dll not found. Looked in:
  driver\pdfium.dll (dist layout)
  target\$Configuration\pdfium.dll (repo layout)

The v4 driver INF references pdfium.dll, so install cannot proceed without
it. To fetch it for development:

  pwsh -File "$fetchHint"

For a release dist, ensure scripts\package-windows.ps1 picks it up from
target\release\pdfium.dll before re-running this script.
"@
}
Copy-Item $PdfiumSource (Join-Path $Stage "pdfium.dll")
Write-Host "==> Staged driver package at $Stage"

# -----------------------------------------------------------------------
# 3. Run inf2cat → PrintDog.cat
# -----------------------------------------------------------------------

$Inf2Cat = Find-Tool "inf2cat"
Write-Host "==> inf2cat /driver:$Stage /os:10_X64,Server10_X64"
& $Inf2Cat /driver:$Stage /os:10_X64,Server10_X64
if ($LASTEXITCODE -ne 0) { throw "inf2cat failed ($LASTEXITCODE)" }

$CatFile = Join-Path $Stage "PrintDog.cat"
if (-not (Test-Path $CatFile)) { throw "inf2cat did not produce $CatFile" }

# -----------------------------------------------------------------------
# 4. Self-signed test cert
# -----------------------------------------------------------------------

$CertSubject = "CN=PrintDog Test Signing Cert"
$cert = Get-ChildItem Cert:\CurrentUser\My |
    Where-Object { $_.Subject -eq $CertSubject } |
    Sort-Object NotAfter -Descending |
    Select-Object -First 1

if (-not $cert) {
    Write-Host "==> Creating self-signed cert: $CertSubject"
    $cert = New-SelfSignedCertificate `
        -Subject $CertSubject `
        -CertStoreLocation "Cert:\CurrentUser\My" `
        -Type CodeSigningCert `
        -KeyUsage DigitalSignature `
        -NotAfter (Get-Date).AddYears(2)
}

# Install into LocalMachine\TrustedPublisher and \Root so the OS will load
# the signed driver.
foreach ($store in @("Root", "TrustedPublisher")) {
    $machineStore = Get-Item "Cert:\LocalMachine\$store"
    $machineStore.Open([System.Security.Cryptography.X509Certificates.OpenFlags]::ReadWrite)
    if (-not ($machineStore.Certificates | Where-Object Thumbprint -eq $cert.Thumbprint)) {
        Write-Host "==> Installing cert into LocalMachine\$store"
        $machineStore.Add($cert)
    }
    $machineStore.Close()
}

# -----------------------------------------------------------------------
# 5. Sign DLL + CAT
# -----------------------------------------------------------------------

$SignTool = Find-Tool "signtool"

function Invoke-CodeSign([string]$Label, [string]$Path) {
    Write-Host "==> signtool sign $Label"
    & $SignTool sign /sha1 $cert.Thumbprint /fd SHA256 /td SHA256 /tr "http://timestamp.digicert.com" $Path
    if ($LASTEXITCODE -eq 0) { return }

    Write-Warning "signtool timestamped signing failed for $Label; retrying without timestamp for dev test-signing."
    & $SignTool sign /sha1 $cert.Thumbprint /fd SHA256 $Path
    if ($LASTEXITCODE -ne 0) { throw "signtool $Label failed" }
}

Invoke-CodeSign "DLL" (Join-Path $Stage "printdog_filter.dll")
Invoke-CodeSign "CAT" $CatFile

# -----------------------------------------------------------------------
# 6. Test signing mode
# -----------------------------------------------------------------------

if (-not $SkipTestSigning) {
    $current = bcdedit /enum '{current}' | Select-String "testsigning"
    if (-not ($current -and $current.ToString() -match "Yes")) {
        Write-Host "==> Enabling Windows test signing mode (REBOOT REQUIRED before printing works)"
        & bcdedit /set testsigning on | Out-Host
    } else {
        Write-Host "==> Test signing already enabled"
    }
}

# -----------------------------------------------------------------------
# 7. pnputil install + Add-Printer
# -----------------------------------------------------------------------

Write-Host "==> pnputil /add-driver $Stage\PrintDog.inf /install"
$pnpOutput = & pnputil.exe /add-driver (Join-Path $Stage "PrintDog.inf") /install 2>&1
$pnpOutput | Out-Host
if ($LASTEXITCODE -ne 0) {
    throw "pnputil failed with exit code $LASTEXITCODE. Inspect output above; common causes: cert not trusted, INF syntax, test signing not enabled (reboot needed)."
}

$publishedInf = $null
foreach ($line in $pnpOutput) {
    if ($line -match 'Published\s*Name\s*:\s*(\S+)') {
        $publishedInf = $Matches[1]
        break
    }
}
if (-not $publishedInf) {
    throw "Could not determine the published INF name from pnputil output."
}

if (-not (Get-PrinterDriver -Name $DriverName -ErrorAction SilentlyContinue)) {
    $publishedInfPath = Join-Path $env:WINDIR "INF\$publishedInf"
    Write-Host "==> Add-PrinterDriver -Name $DriverName -InfPath $publishedInfPath"
    Add-PrinterDriver -Name $DriverName -InfPath $publishedInfPath
}

# Synthetic local port. The actual sink is the daemon's named pipe; the
# port exists only because Windows requires every printer to have one.
if (-not (Get-PrinterPort -Name $PortName -ErrorAction SilentlyContinue)) {
    Write-Host "==> Adding port $PortName"
    Add-PrinterPort -Name $PortName
}

if (Get-Printer -Name $PrinterName -ErrorAction SilentlyContinue) {
    Write-Host "==> Removing existing $PrinterName"
    Remove-Printer -Name $PrinterName
}

Write-Host "==> Add-Printer -Name $PrinterName -DriverName $DriverName -PortName $PortName"
Add-Printer -Name $PrinterName -DriverName $DriverName -PortName $PortName

Write-Host ""
Write-Host "INSTALL COMPLETE."
Write-Host "Printer:   $PrinterName"
Write-Host "Driver:    $DriverName"
Write-Host "Port:      $PortName"
Write-Host "Pipe:      \\.\pipe\printdog\spool\v1 (daemon must run with [pipe].enabled = true)"
Write-Host ""
Write-Host "Next:"
Write-Host "  1. Start the daemon (printdog serve --config printdog.toml)"
Write-Host "  2. Print to '$PrinterName' from Notepad"
Write-Host "  3. printdog jobs --limit 5    # verify the daemon got the job"
