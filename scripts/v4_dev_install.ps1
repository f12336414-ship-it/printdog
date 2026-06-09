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

.PARAMETER InstallDir
Where the daemon binary, config, and logs live. Default C:\printdog
matches packaging\windows\install.ps1 so a single install location works
whether the host came from an older service install or the v4 path.

.PARAMETER SkipDaemonAutoStart
Skip the entire daemon staging + Windows service block. The driver is
still installed; the user manages `printdog serve` by hand.

.PARAMETER ForceConfig
Overwrite an existing $InstallDir\printdog.toml. Default off so a
re-run of v4_dev_install.ps1 doesn't wipe a hand-edited config.

.PARAMETER StageMupdf
Stage mutool.exe and set PRINTDOG_MUPDF_EXE for legacy XPS-backend testing.
Default off because the v4 production test path uses Windows PDFRenderFilter.dll
before printdog_filter.dll, so normal jobs arrive as PDF and bypass XPS backends.

.PARAMETER PreSigned
Install from a pre-signed package: skip inf2cat + signtool and import the
public cert shipped at driver\PrintDog-cert.cer instead. Auto-enabled when
driver\PrintDog.cat and driver\PrintDog-cert.cer both exist. The package
must also include driver\PrintDog-signing-manifest.json; the installer
verifies it before copying the catalog so a stale PrintDog.cat cannot be
reused with newer INF/DLL files. Lets a clean machine without the Windows
WDK install the driver.

.PARAMETER NoOpenAdmin
Do not open the local admin web page after a successful daemon install.

.PARAMETER EnableInputDiagnostics
Enable per-job input/ticket diagnostics under [capture].log_dir\diagnostics.
Default off for production-style installs; exception logs are still written.

.PARAMETER CapturePdfDir
Business output directory for v4 captured PDFs. When set, the installer writes
or updates [capture].pdf_dir so PrintDog captures directly to this directory.

.PARAMETER InputDiagnosticsRetentionDays
Retention days used when -EnableInputDiagnostics is set. Defaults to 7.
#>
param(
    [string]$Configuration = "release",
    [string]$PrinterName   = "PrintDog V4",
    [string]$DriverName    = "PrintDog Virtual Printer",
    [string]$PortName      = "PRINTDOGV4PORT",
    [string]$InstallDir    = "C:\printdog",
    [int]$Port             = 631,
    [ValidateSet("dry-run", "system")]
    [string]$PrintMode     = "dry-run",
    [string]$ApiToken      = "",
    [string]$CapturePdfDir = "",
    [switch]$SkipBuild,
    [switch]$SkipTestSigning,
    [switch]$SkipDaemonAutoStart,
    [switch]$ForceConfig,
    [switch]$StageMupdf,
    [switch]$PreSigned,
    [switch]$NoOpenAdmin,
    [switch]$EnableInputDiagnostics,
    [ValidateRange(1, 3650)]
    [int]$InputDiagnosticsRetentionDays = 7
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

# The Windows service name is fixed in the printdog binary (service.rs
# SERVICE_NAME). The legacy auto-start scheduled task used the same name;
# it is removed on install so a task and the service don't both launch
# the daemon at boot.
$ServiceName    = "PrintDog"
$LegacyTaskName = "PrintDog"
$DesiredInputDiagnosticsRetentionDays = if ($EnableInputDiagnostics) { $InputDiagnosticsRetentionDays } else { 0 }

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
        $hits = @(Get-ChildItem $kit -Recurse -Filter "$name.exe" -ErrorAction SilentlyContinue)
        $hit = $hits |
            Where-Object { $_.FullName -match "\\x64\\" } |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($hit) { return $hit.FullName }

        # Some WDK installs only ship certain tools (for example Inf2Cat)
        # under x86. Prefer x64 when present, but don't fail a valid install
        # just because only the x86 host tool exists.
        $hit = $hits |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($hit) { return $hit.FullName }
    }
    throw "Required tool not found: $name. Install Windows SDK / WDK and ensure signtool / inf2cat are on PATH."
}

function Find-OptionalMupdfExe([string]$RepoRoot, [string]$Configuration) {
    $candidates = @()
    if ($env:PRINTDOG_MUPDF_EXE) {
        $candidates += $env:PRINTDOG_MUPDF_EXE.Trim('"')
    }
    $candidates += @(
        (Join-Path $RepoRoot "tools\mupdf\mutool.exe"),
        (Join-Path $RepoRoot "target\tools\mupdf\mutool.exe"),
        (Join-Path $RepoRoot "target\$Configuration\mutool.exe"),
        "D:\github\mupdf-master\platform\win32\x64\Release\mutool.exe",
        "D:\github\mupdf-master\platform\win32\Release\mutool.exe"
    )
    foreach ($candidate in $candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate)) {
            return (Resolve-Path -LiteralPath $candidate).Path
        }
    }
    $cmd = Get-Command "mutool.exe" -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return $null
}

function Open-AdminPage {
    if ($NoOpenAdmin -or $SkipDaemonAutoStart) { return }
    $url = "http://127.0.0.1:$Port/admin/"
    Write-Host "==> Opening admin page: $url"
    try {
        Start-Process -FilePath $url -ErrorAction Stop | Out-Null
    } catch {
        Write-Warning "Could not open admin page automatically: $($_.Exception.Message). Open $url manually."
    }
}

function Update-DriverVer([string]$InfPath) {
    # pnputil /add-driver imports NOTHING when the staged INF is byte-identical
    # to a package already in the DriverStore — even when printdog_filter.dll
    # changed underneath. The DriverStore FileRepository folder is keyed on the
    # INF content hash, so an unchanged INF means the stale folder (and stale
    # DLL) is reused. Bumping DriverVer to a fresh wall-clock value makes every
    # build a distinct package, guaranteeing the new DLL gets staged.
    #
    # Scheme: DriverVer = MM/dd/yyyy,1.<yy>.<MMdd>.<HHmm>. All four version
    # fields stay <= 65535 (INF fields are 16-bit) and increase monotonically
    # with wall-clock time.
    $now  = Get-Date
    $utcNow = [DateTime]::UtcNow
    $driverDate = if ($utcNow.Date -lt $now.Date) { $utcNow } else { $now }
    # InvariantCulture: on non-US Windows "/" renders as the locale date
    # separator (e.g. "-"); INF DriverVer must be MM/dd/yyyy with slashes.
    #
    # inf2cat validates DriverVer against its own concept of "today", which
    # can behave like UTC on some hosts. On UTC+ timezones shortly after
    # local midnight, a local-date DriverVer can be rejected as "future".
    # Clamp only the *date* to not exceed UTC, but keep the local wall-clock
    # components in the version tuple so successive local builds still sort
    # upward across midnight.
    $date = $driverDate.ToString("MM/dd/yyyy", [System.Globalization.CultureInfo]::InvariantCulture)
    $ver  = "1.{0}.{1}.{2}" -f `
        ($now.Year % 100), `
        ($now.Month * 100 + $now.Day), `
        ([int]$now.ToString("HHmm"))
    $lines = [System.IO.File]::ReadAllLines($InfPath)
    $found = $false
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if ($lines[$i] -match '^\s*DriverVer\s*=') {
            $lines[$i] = "DriverVer   = $date,$ver"
            $found = $true
            break
        }
    }
    if (-not $found) { throw "No DriverVer line found in $InfPath" }
    [System.IO.File]::WriteAllLines($InfPath, $lines)
    Write-Host "==> DriverVer bumped to $date,$ver in $(Split-Path $InfPath -Leaf)"
}

function Get-Sha256([string]$Path) {
    return (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToUpperInvariant()
}

function Get-JsonProperty($Object, [string]$Name) {
    if ($null -eq $Object) { return $null }
    $property = $Object.PSObject.Properties[$Name]
    if ($property) { return $property.Value }
    return $null
}

function Assert-PackageRelativePath([string]$Path) {
    if ([string]::IsNullOrWhiteSpace($Path)) {
        throw "Pre-signed manifest contains an empty file path."
    }
    if ([System.IO.Path]::IsPathRooted($Path) -or $Path -match '(^|[\\/])\.\.([\\/]|$)') {
        throw "Pre-signed manifest contains an unsafe file path: $Path"
    }
    if ($Path -notmatch '^driver[\\/]') {
        throw "Pre-signed manifest path is outside the driver directory: $Path"
    }
}

function Assert-PreSignedPackageManifest([string]$Root, [string]$ManifestPath) {
    if (-not (Test-Path $ManifestPath)) {
        throw @"
Pre-signed package is missing driver\PrintDog-signing-manifest.json.
Refusing to reuse a possibly stale PrintDog.cat. Rebuild the package with:
  powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_package.ps1
"@
    }

    try {
        $manifest = Get-Content -LiteralPath $ManifestPath -Raw | ConvertFrom-Json
    } catch {
        throw "Pre-signed manifest is not valid JSON: $ManifestPath ($($_.Exception.Message))"
    }

    $schema = Get-JsonProperty $manifest "schema"
    if ($schema -ne "printdog.v4.signing-manifest.v1") {
        throw "Unsupported pre-signed manifest schema '$schema' in $ManifestPath"
    }

    $required = @(
        "driver\inf\PrintDog.inf",
        "driver\inf\PrintDog-PDC.xml",
        "driver\inf\PrintDog-manifest.ini",
        "driver\inf\PrintDog-pipelineconfig.xml",
        "driver\printdog_filter.dll",
        "driver\pdfium.dll",
        "driver\PrintDog.cat",
        "driver\PrintDog-cert.cer"
    )
    $files = @(Get-JsonProperty $manifest "files")
    if ($files.Count -eq 0) {
        throw "Pre-signed manifest contains no file hashes: $ManifestPath"
    }

    $seen = @{}
    foreach ($entry in $files) {
        $rel = [string](Get-JsonProperty $entry "path")
        $expected = [string](Get-JsonProperty $entry "sha256")
        Assert-PackageRelativePath $rel
        if ([string]::IsNullOrWhiteSpace($expected)) {
            throw "Pre-signed manifest missing sha256 for $rel"
        }

        $full = Join-Path $Root $rel
        if (-not (Test-Path $full)) {
            throw "Pre-signed package file is missing: $rel"
        }

        $actual = Get-Sha256 $full
        if ($actual -ne $expected.ToUpperInvariant()) {
            throw @"
Pre-signed package hash mismatch for $rel.
Expected: $($expected.ToUpperInvariant())
Actual:   $actual
Refusing to use PrintDog.cat from a different build. Re-run scripts\v4_package.ps1.
"@
        }
        $seen[$rel.ToLowerInvariant()] = $true
    }

    foreach ($rel in $required) {
        if (-not $seen.ContainsKey($rel.ToLowerInvariant())) {
            throw "Pre-signed manifest is missing required file entry: $rel"
        }
    }

    $certPath = Join-Path $Root "driver\PrintDog-cert.cer"
    $cert = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2 $certPath
    $thumbprint = Get-JsonProperty $manifest "cert_thumbprint"
    if ($thumbprint -and $cert.Thumbprint -ne ([string]$thumbprint).ToUpperInvariant()) {
        throw "Pre-signed cert thumbprint does not match manifest. Manifest=$thumbprint package=$($cert.Thumbprint)"
    }

    $createdAt = Get-JsonProperty $manifest "created_at"
    if ($createdAt) {
        Write-Host "==> Pre-signed manifest verified (created_at=$createdAt)"
    } else {
        Write-Host "==> Pre-signed manifest verified"
    }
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

$MupdfSource = if ($StageMupdf) { Find-OptionalMupdfExe $Repo $Configuration } else { $null }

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

# Pre-signed distribution: driver\PrintDog.cat + driver\PrintDog-cert.cer
# ship alongside the DLL. In this layout inf2cat + signtool already ran on
# the build machine, so this install needs no WDK — it copies the prebuilt
# .cat and imports the public cert instead of generating + signing them.
$PreSignedCat  = Join-Path $Repo "driver\PrintDog.cat"
$PreSignedCert = Join-Path $Repo "driver\PrintDog-cert.cer"
$PreSignedManifest = Join-Path $Repo "driver\PrintDog-signing-manifest.json"
if (-not $PreSigned -and (Test-Path $PreSignedCat) -and (Test-Path $PreSignedCert)) {
    Write-Host "Pre-signed package detected (driver\PrintDog.cat + PrintDog-cert.cer). Enabling -PreSigned."
    $PreSigned = $true
}
if ($PreSigned) {
    foreach ($requiredPreSignedFile in @($PreSignedCat, $PreSignedCert, $PreSignedManifest)) {
        if (-not (Test-Path $requiredPreSignedFile)) {
            throw "Pre-signed install requires missing file: $requiredPreSignedFile"
        }
    }
    Assert-PreSignedPackageManifest $Repo $PreSignedManifest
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
# 3. Driver catalog (PrintDog.cat)
# -----------------------------------------------------------------------

$CatFile = Join-Path $Stage "PrintDog.cat"
if ($PreSigned) {
    Write-Host "==> Pre-signed mode: copying prebuilt PrintDog.cat into stage"
    Copy-Item $PreSignedCat $CatFile
    Copy-Item $PreSignedManifest (Join-Path $Stage "PrintDog-signing-manifest.json") -Force
} else {
    Update-DriverVer (Join-Path $Stage "PrintDog.inf")
    $Inf2Cat = Find-Tool "inf2cat"
    Write-Host "==> inf2cat /driver:$Stage /os:10_X64,Server10_X64"
    & $Inf2Cat /driver:$Stage /os:10_X64,Server10_X64
    if ($LASTEXITCODE -ne 0) { throw "inf2cat failed ($LASTEXITCODE)" }
}
if (-not (Test-Path $CatFile)) { throw "PrintDog.cat missing in stage: $CatFile" }

# -----------------------------------------------------------------------
# 4. Code-signing cert
# -----------------------------------------------------------------------

$CertSubject = "CN=PrintDog Test Signing Cert"
if ($PreSigned) {
    # Pre-signed package: the DLL + .cat were signed on the build machine.
    # Load only the public cert shipped alongside them; do NOT look in
    # CurrentUser\My — a stale same-subject cert there would shadow the
    # one the package was actually signed with.
    Write-Host "==> Pre-signed mode: loading signing cert from $PreSignedCert"
    $cert = New-Object System.Security.Cryptography.X509Certificates.X509Certificate2 $PreSignedCert
} else {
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

if ($PreSigned) {
    Write-Host "==> Pre-signed mode: DLL and CAT already signed, skipping signtool"
} else {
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
}

# -----------------------------------------------------------------------
# 6. Test signing mode
# -----------------------------------------------------------------------

if (-not $SkipTestSigning) {
    $current = bcdedit /enum '{current}' | Select-String "testsigning"
    if (-not ($current -and $current.ToString() -match "Yes")) {
        Write-Host "==> Enabling Windows test signing mode (REBOOT REQUIRED before printing works)"
        $bcdOutput = & bcdedit /set testsigning on 2>&1
        $bcdExit = $LASTEXITCODE
        $bcdOutput | Out-Host
        if ($bcdExit -ne 0) {
            $secureBoot = $null
            try {
                $secureBoot = Confirm-SecureBootUEFI -ErrorAction Stop
            } catch {}

            $secureBootHint = if ($secureBoot -eq $true) {
                "Secure Boot is enabled and blocks Windows test signing. Disable Secure Boot in BIOS/UEFI, reboot, then run INSTALL.cmd again."
            } else {
                "Windows refused to enable test signing. If Secure Boot is enabled, disable it in BIOS/UEFI, reboot, then run INSTALL.cmd again."
            }

            Write-Warning @"
Could not enable Windows test signing mode (bcdedit exit=$bcdExit).
$secureBootHint

Continuing anyway because this is a user-mode v4 print driver package and the
package certificate has already been installed into LocalMachine\Root and
TrustedPublisher. If pnputil/Add-PrinterDriver or printing fails later, disable
Secure Boot or use a WHQL/EV-signed release driver package.
"@
        }
    } else {
        Write-Host "==> Test signing already enabled"
    }
}

# -----------------------------------------------------------------------
# 7. pnputil install + Add-Printer
# -----------------------------------------------------------------------
# The v4 filter DLL is loaded straight from the DriverStore FileRepository
# folder (it is NOT copied into spool\drivers\x64\3\), so the spooler runs
# whatever printdog_filter.dll the active driver package staged. A stale DLL
# there means a stale filter — and the section 9.5 stuck-queue bug if the
# staged DLL predates the IPrintWriteStream fix.
#
# Update-DriverVer (run before inf2cat / cat copy) already guarantees each
# build produces a unique INF, so /add-driver always stages the fresh DLL
# into a new FileRepository folder. Before doing that, remove every queue
# currently bound to a PrintDog driver (including renamed queues like
# PDFCreator01), restart the print stack so PrintFilterPipelineSvc releases
# the old DLL, and delete old DriverStore packages. If any of that cannot be
# completed, fail instead of leaving a mixed old/new install.

function Get-PrintDogPublishedInfs {
    # Every published oemNN.inf whose Original Name is printdog.inf. Keys on
    # pnputil's *values* (oemNN.inf / printdog.inf) — those are not localized,
    # only the field labels are — so this works on non-English Windows too.
    $found = @()
    $published = $null
    $original = $null
    foreach ($line in (& pnputil.exe /enum-drivers 2>&1)) {
        $trimmed = "$line".Trim()
        if (-not $trimmed) {
            if ($published -and $original -and $original.ToLower() -eq "printdog.inf") {
                $found += $published
            }
            $published = $null
            $original = $null
            continue
        }
        if ($trimmed -match '^[^:]+:\s*(.+)$') {
            $value = $Matches[1].Trim()
            if ($value -match '^oem\d+\.inf$') { $published = $value }
            elseif ($value.ToLower() -eq "printdog.inf") { $original = $value }
        }
    }
    if ($published -and $original -and $original.ToLower() -eq "printdog.inf") {
        $found += $published
    }
    return $found
}

function Get-PrintDogPrinters {
    # Upgrade safety: users often rename the queue (for example PDFCreator01).
    # Removing only `$PrinterName` leaves that renamed queue pinned to the old
    # DriverStore package, so PrintFilterPipelineSvc can load the stale DLL.
    $all = @()
    try {
        $all = @(Get-Printer -ErrorAction SilentlyContinue |
            Where-Object { $_.DriverName -like "*PrintDog*" -or $_.Name -like "*PrintDog*" })
    } catch {}
    $target = Get-Printer -Name $PrinterName -ErrorAction SilentlyContinue
    if ($target) { $all += $target }
    $all | Where-Object { $_ } | Sort-Object Name -Unique
}

function Clear-PrinterJobs([string]$Name) {
    try {
        $jobs = @(Get-PrintJob -PrinterName $Name -ErrorAction SilentlyContinue)
    } catch { return }
    foreach ($job in $jobs) {
        try { Remove-PrintJob -InputObject $job -ErrorAction Stop } catch {}
    }
}

function Remove-PrintDogPrinter($Printer) {
    if (-not $Printer) { return }
    $name = $Printer.Name
    Write-Host "==> Removing existing PrintDog-backed printer $name (driver=$($Printer.DriverName), port=$($Printer.PortName))"
    Clear-PrinterJobs $name
    try {
        Remove-Printer -Name $name -ErrorAction Stop
    } catch {
        Write-Host "    Remove-Printer $name failed: $($_.Exception.Message); restarting Spooler and retrying"
        try { Restart-Service Spooler -Force -ErrorAction Stop } catch {}
        Start-Sleep -Seconds 2
        Clear-PrinterJobs $name
        Remove-Printer -Name $name -ErrorAction Stop
    }
}

function Restart-PrintStackForDriverSwap {
    Write-Host "==> Restarting print stack to release old printdog_filter.dll"
    try { Stop-Service -Name PrintFilterPipelineSvc -Force -ErrorAction SilentlyContinue } catch {}
    try {
        Restart-Service -Name Spooler -Force -ErrorAction Stop
    } catch {
        Write-Warning "    Could not restart Spooler: $($_.Exception.Message)"
        try { Start-Service -Name Spooler -ErrorAction Stop } catch {}
    }
    try {
        $svc = Get-Service -Name Spooler -ErrorAction Stop
        if ($svc.Status -ne "Running") {
            Start-Service -Name Spooler -ErrorAction Stop
            $svc.WaitForStatus("Running", [TimeSpan]::FromSeconds(20))
        }
    } catch {
        Write-Warning "    Spooler is not confirmed running: $($_.Exception.Message)"
    }
    Start-Sleep -Seconds 2
}

$existingPrintDogPrinters = @(Get-PrintDogPrinters)
$queuesToCreate = [ordered]@{}
$queuesToCreate[$PrinterName] = $PortName
foreach ($printer in $existingPrintDogPrinters) {
    if ([string]::IsNullOrWhiteSpace($printer.Name)) { continue }
    $queuePort = if ([string]::IsNullOrWhiteSpace($printer.PortName)) { $PortName } else { $printer.PortName }
    if (-not $queuesToCreate.Contains($printer.Name)) {
        $queuesToCreate[$printer.Name] = $queuePort
    }
}

foreach ($printer in $existingPrintDogPrinters) {
    Remove-PrintDogPrinter $printer
}

Restart-PrintStackForDriverSwap

if (Get-PrinterDriver -Name $DriverName -ErrorAction SilentlyContinue) {
    Write-Host "==> Removing existing print driver $DriverName"
    Remove-PrinterDriver -Name $DriverName -ErrorAction SilentlyContinue
}
if (Get-PrinterDriver -Name $DriverName -ErrorAction SilentlyContinue) {
    Restart-PrintStackForDriverSwap
    Remove-PrinterDriver -Name $DriverName -ErrorAction SilentlyContinue
}
if (Get-PrinterDriver -Name $DriverName -ErrorAction SilentlyContinue) {
    throw "Existing print driver '$DriverName' is still registered after removing all PrintDog-backed queues. Refusing to continue because Windows would keep using the stale filter DLL."
}

# With all PrintDog-backed queues removed, old DriverStore packages should no
# longer be active. Delete them before staging the new package so Windows has
# no stale printdog_filter.dll to fall back to.
foreach ($oldInf in @(Get-PrintDogPublishedInfs)) {
    Write-Host "==> Removing old PrintDog driver package $oldInf before install"
    & pnputil.exe /delete-driver $oldInf /uninstall /force 2>&1 | Out-Host
    if ($LASTEXITCODE -ne 0) {
        Write-Warning "    Could not delete old package $oldInf now; continuing after driver object was removed."
    }
}

Write-Host "==> pnputil /add-driver $Stage\PrintDog.inf /install"
$pnpOutput = & pnputil.exe /add-driver (Join-Path $Stage "PrintDog.inf") /install 2>&1
$pnpOutput | Out-Host
# pnputil returns winerror codes; several non-zero values still mean success:
#   259  ERROR_NO_MORE_ITEMS           package added / already current, no device updated
#   3010 ERROR_SUCCESS_REBOOT_REQUIRED
#   1641 ERROR_SUCCESS_REBOOT_INITIATED
$pnpOkCodes = @(0, 259, 1641, 3010)
if ($pnpOkCodes -notcontains $LASTEXITCODE) {
    throw "pnputil failed with exit code $LASTEXITCODE. Inspect output above; common causes: cert not trusted, INF syntax, test signing not enabled (reboot needed)."
}
if ($LASTEXITCODE -eq 3010 -or $LASTEXITCODE -eq 1641) {
    Write-Host "==> pnputil reports a reboot is required to finish the driver install."
}

$publishedInf = $null
foreach ($line in $pnpOutput) {
    $trimmed = "$line".Trim()
    if ($trimmed -match '^[^:]+:\s*(oem\d+\.inf)\s*$') {
        $publishedInf = $Matches[1]
        break
    }
}
if (-not $publishedInf) {
    $found = @(Get-PrintDogPublishedInfs)
    if ($found.Count -gt 0) { $publishedInf = $found[0] }
}
if (-not $publishedInf) {
    throw "Could not determine the published INF name from pnputil output."
}

# The print driver was removed above, so register it fresh against the newly
# staged package. Do not silently accept an existing driver here: that is the
# stale-DLL failure mode this installer is designed to prevent.
$publishedInfPath = Join-Path $env:WINDIR "INF\$publishedInf"
if (Get-PrinterDriver -Name $DriverName -ErrorAction SilentlyContinue) {
    throw "Print driver '$DriverName' unexpectedly exists before Add-PrinterDriver; refusing to reuse a possibly stale driver."
} else {
    $driverInfCandidates = @(
        $publishedInfPath,
        (Join-Path $Stage "PrintDog.inf")
    ) | Where-Object { Test-Path $_ } | Select-Object -Unique
    $driverRegisterErrors = New-Object System.Collections.Generic.List[string]
    $driverRegistered = $false
    foreach ($candidateInf in $driverInfCandidates) {
        try {
            Write-Host "==> Add-PrinterDriver -Name $DriverName -InfPath $candidateInf"
            Add-PrinterDriver -Name $DriverName -InfPath $candidateInf -ErrorAction Stop
            $driverRegistered = $true
            break
        } catch {
            $driverRegisterErrors.Add("$candidateInf :: $($_.Exception.Message)") | Out-Null
        }
    }

    if (-not $driverRegistered) {
        $osSummary = try {
            $os = Get-CimInstance Win32_OperatingSystem -ErrorAction Stop
            "$($os.Caption) version=$($os.Version) build=$($os.BuildNumber)"
        } catch {
            [System.Environment]::OSVersion.VersionString
        }

        throw @"
Add-PrinterDriver could not register '$DriverName'.
OS: $osSummary
Published INF: $publishedInf

Attempts:
$($driverRegisterErrors -join "`n")

Common causes:
  - The INF model decoration does not match this Windows build.
  - Test signing could not be enabled because Secure Boot is on.
  - The DriverStore package is stale; uninstall first, then install the new package.
"@
    }
}

# Synthetic local ports. The actual sink is the daemon's named pipe; the port
# exists only because Windows requires every printer to have one. Recreate the
# requested queue and any renamed PrintDog-backed queues we removed above, so
# application configs pointing at names like PDFCreator01 do not keep using an
# old queue or break after upgrade.
foreach ($entry in $queuesToCreate.GetEnumerator()) {
    $queueName = [string]$entry.Key
    $queuePort = [string]$entry.Value
    if ([string]::IsNullOrWhiteSpace($queueName)) { continue }
    if ([string]::IsNullOrWhiteSpace($queuePort)) { $queuePort = $PortName }
    if (-not (Get-PrinterPort -Name $queuePort -ErrorAction SilentlyContinue)) {
        Write-Host "==> Adding port $queuePort"
        Add-PrinterPort -Name $queuePort
    }
    if (-not (Get-Printer -Name $queueName -ErrorAction SilentlyContinue)) {
        Write-Host "==> Add-Printer -Name $queueName -DriverName $DriverName -PortName $queuePort"
        Add-Printer -Name $queueName -DriverName $DriverName -PortName $queuePort
    }
}

# Best-effort prune of now-superseded printdog packages. The new package is
# installed and the printer points at it, so the old packages' SWD\PRINTENUM
# devices are gone and /delete-driver can succeed. Leaving stale packages is
# harmless for printing but clutters pnputil /enum-drivers; failures here are
# non-fatal (a reboot-pending package can still be in use).
foreach ($oldInf in @(Get-PrintDogPublishedInfs)) {
    if ($oldInf -eq $publishedInf) { continue }
    Write-Host "==> Removing superseded driver package $oldInf"
    & pnputil.exe /delete-driver $oldInf /uninstall 2>&1 | Out-Host
}

# -----------------------------------------------------------------------
# 8. Daemon staging + Windows service (auto-start on boot)
# -----------------------------------------------------------------------
# Without this block the v4 driver is installed but `printdog serve` is
# not running, so any application that prints to "PrintDog V4" stalls on
# a dead pipe. The block:
#   a) locates printdog.exe (dist sibling or repo target\release\)
#   b) stages binary + config under $InstallDir
#   c) installs the "PrintDog" Windows service (autostart, LocalSystem,
#      no Spooler dependency) so the daemon starts after every reboot
#   d) starts the service and waits for /health to return ok
#
# A legacy "PrintDog" scheduled task from an older install
# or a prior v4 build) is removed first so a task and the service don't
# both launch printdog.exe at boot.

function Write-DaemonInstallStep([string]$Message) {
    Write-Host ""
    Write-Host "==> $Message"
}

function Write-Utf8NoBomFile([string]$Path, [string]$Content) {
    $enc = New-Object System.Text.UTF8Encoding -ArgumentList $false
    [System.IO.File]::WriteAllText($Path, $Content, $enc)
}

function Backup-ConfigIfExists([string]$Path) {
    if (-not (Test-Path $Path)) { return $null }
    $stamp = Get-Date -Format "yyyyMMdd-HHmmss"
    $backup = "$Path.bak-$stamp"
    Copy-Item -LiteralPath $Path -Destination $backup -Force
    return $backup
}

function To-TomlPath([string]$Path) {
    return $Path.Replace("\", "/")
}

function Escape-TomlString([string]$Value) {
    if ($null -eq $Value) { return "" }
    return $Value.Replace("\", "\\").Replace('"', '\"')
}

function Get-DefaultFilterLogDir([string]$Root) {
    return Join-Path (Join-Path $Root "logs") "filter"
}

function Repair-DuplicateTomlKeysInSection([string]$Section) {
    if ([string]::IsNullOrWhiteSpace($Section)) {
        return [pscustomobject]@{
            Section = $Section
            Changed = $false
        }
    }

    $seen = @{}
    $changed = $false
    $lines = @($Section -split '\r?\n')
    $kept = New-Object System.Collections.Generic.List[string]
    foreach ($line in $lines) {
        if ($line -match '^\s*([A-Za-z0-9_-]+)\s*=') {
            $key = $Matches[1].ToLowerInvariant()
            if ($seen.ContainsKey($key)) {
                $changed = $true
                continue
            }
            $seen[$key] = $true
        }
        $kept.Add($line) | Out-Null
    }

    return [pscustomobject]@{
        Section = ($kept -join "`r`n")
        Changed = $changed
    }
}

function Ensure-CaptureConfig(
    [string]$ConfigPath,
    [string]$Root,
    [string]$CapturePdfDir = "",
    [int]$RetentionDays = 0
) {
    $logDir = Get-DefaultFilterLogDir $Root
    $cleanCapturePdfDir = if ($null -eq $CapturePdfDir) { "" } else { $CapturePdfDir.Trim() }
    if (-not (Test-Path $ConfigPath)) {
        return [pscustomobject]@{
            Changed = $false
            LogDir = $logDir
            PdfDir = $cleanCapturePdfDir
            RetentionDays = $RetentionDays
        }
    }

    $content = Get-Content $ConfigPath -Raw -ErrorAction SilentlyContinue
    if ($null -eq $content) { $content = "" }

    $safeLogDir = Escape-TomlString (To-TomlPath $logDir)
    $safeCapturePdfDir = if ($cleanCapturePdfDir.Length -gt 0) {
        Escape-TomlString (To-TomlPath $cleanCapturePdfDir)
    } else {
        ""
    }
    $changed = $false
    $sectionMatch = [regex]::Match($content, '(?ms)^\s*\[capture\]\s*.*?(?=^\s*\[|\z)')

    if (-not $sectionMatch.Success) {
        $pdfDirLine = if ($safeCapturePdfDir.Length -gt 0) { "pdf_dir = `"$safeCapturePdfDir`"`r`n" } else { "" }
        $section = @"

[capture]
# Business PDF output directory. Leave unset to use internal job storage.
$pdfDirLine# Filter error logs and optional per-job metadata diagnostics.
# Keep retention_days = 0 unless per-job metadata samples are needed.
log_dir = "$safeLogDir"
retention_days = $RetentionDays
"@
        $content = $content.TrimEnd() + "`r`n" + $section.TrimStart() + "`r`n"
        $changed = $true
    } else {
        $section = $sectionMatch.Value
        $addLines = @()
        $repair = Repair-DuplicateTomlKeysInSection $section
        if ($repair.Changed) {
            $section = $repair.Section
            $changed = $true
        }

        if ($section -notmatch '(?m)^\s*log_dir\s*=') {
            $addLines += "log_dir = `"$safeLogDir`""
        }

        if ($safeCapturePdfDir.Length -gt 0) {
            $pdfMatch = [regex]::Match($section, '(?m)^([ \t]*pdf_dir[ \t]*=[ \t]*)"([^"]*)"([ \t]*(?:#.*?)?\r?$)')
            if ($pdfMatch.Success) {
                $currentPdfDir = $pdfMatch.Groups[2].Value
                if ($currentPdfDir -ne $safeCapturePdfDir) {
                    $replacement = $pdfMatch.Groups[1].Value + '"' + $safeCapturePdfDir + '"' + $pdfMatch.Groups[3].Value
                    $section = $section.Substring(0, $pdfMatch.Index) + $replacement + $section.Substring($pdfMatch.Index + $pdfMatch.Length)
                    $changed = $true
                }
            } else {
                $addLines += "pdf_dir = `"$safeCapturePdfDir`""
            }
        }

        $retentionMatch = [regex]::Match($section, '(?m)^([ \t]*retention_days[ \t]*=[ \t]*)(\d+)([ \t]*(?:#.*?)?\r?$)')
        if ($retentionMatch.Success) {
            $currentRetention = [int]$retentionMatch.Groups[2].Value
            if ($currentRetention -ne $RetentionDays) {
                $replacement = $retentionMatch.Groups[1].Value + $RetentionDays + $retentionMatch.Groups[3].Value
                $section = $section.Substring(0, $retentionMatch.Index) + $replacement + $section.Substring($retentionMatch.Index + $retentionMatch.Length)
                $changed = $true
            }
        } else {
            $addLines += "retention_days = $RetentionDays"
        }

        if ($addLines.Count -gt 0) {
            $section = $section.TrimEnd() + "`r`n" + ($addLines -join "`r`n") + "`r`n"
            $changed = $true
        }

        if ($changed) {
            $content = $content.Substring(0, $sectionMatch.Index) + $section + $content.Substring($sectionMatch.Index + $sectionMatch.Length)
        }
    }

    if ($changed) {
        Write-Utf8NoBomFile $ConfigPath $content
    }

    return [pscustomobject]@{
        Changed = $changed
        LogDir = $logDir
        PdfDir = $cleanCapturePdfDir
        RetentionDays = $RetentionDays
    }
}

function Ensure-PipeQueueWatchdogConfig(
    [string]$ConfigPath,
    [string]$PrinterName
) {
    if (-not (Test-Path $ConfigPath)) {
        return [pscustomobject]@{ Changed = $false }
    }

    $queueName = if ($null -eq $PrinterName) { "PrintDog V4" } else { $PrinterName.Trim() }
    if ([string]::IsNullOrWhiteSpace($queueName)) { $queueName = "PrintDog V4" }
    $safeQueueName = Escape-TomlString $queueName
    $content = Get-Content $ConfigPath -Raw -ErrorAction SilentlyContinue
    if ($null -eq $content) { $content = "" }

    $desiredLines = [ordered]@{
        windows_queue_name = "windows_queue_name = `"$safeQueueName`""
        queue_watchdog_enabled = "queue_watchdog_enabled = true"
        queue_watchdog_poll_secs = "queue_watchdog_poll_secs = 5"
        stale_queue_head_timeout_secs = "stale_queue_head_timeout_secs = 30"
    }
    $changed = $false
    $sectionMatch = [regex]::Match($content, '(?ms)^\s*\[pipe\]\s*.*?(?=^\s*\[|\z)')

    if (-not $sectionMatch.Success) {
        $section = @"

[pipe]
enabled = true
name_prefix = "\\\\.\\pipe\\printdog\\spool"
target_printer = "default"
$($desiredLines.windows_queue_name)
$($desiredLines.queue_watchdog_enabled)
$($desiredLines.queue_watchdog_poll_secs)
$($desiredLines.stale_queue_head_timeout_secs)
"@
        $content = $content.TrimEnd() + "`r`n" + $section.TrimStart() + "`r`n"
        $changed = $true
    } else {
        $section = $sectionMatch.Value
        $addLines = @()
        foreach ($entry in $desiredLines.GetEnumerator()) {
            $key = [regex]::Escape($entry.Key)
            if ($section -notmatch "(?m)^\s*$key\s*=") {
                $addLines += $entry.Value
            }
        }
        if ($addLines.Count -gt 0) {
            $section = $section.TrimEnd() + "`r`n" + ($addLines -join "`r`n") + "`r`n"
            $content = $content.Substring(0, $sectionMatch.Index) + $section + $content.Substring($sectionMatch.Index + $sectionMatch.Length)
            $changed = $true
        }
    }

    if ($changed) {
        Write-Utf8NoBomFile $ConfigPath $content
    }

    return [pscustomobject]@{ Changed = $changed }
}

function Test-HealthEndpoint([string]$Url) {
    try {
        $request = [System.Net.WebRequest]::Create($Url)
        $request.Proxy = $null
        $request.Timeout = 2000
        $response = $request.GetResponse()
        try {
            $reader = New-Object System.IO.StreamReader($response.GetResponseStream())
            try { $body = $reader.ReadToEnd() } finally { $reader.Dispose() }
        } finally {
            $response.Close()
        }
        $health = $body | ConvertFrom-Json
        return $health.status -eq "ok"
    } catch {
        return $false
    }
}

function Remove-LegacyTask([string]$Name) {
    # Migration: an older install registered a "PrintDog" scheduled task to
    # auto-start the daemon. The Windows service replaces it; remove the task
    # so a task and the service don't both launch printdog.exe at boot.
    $task = Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue
    if (-not $task) { return }
    Write-Host "    Removing legacy scheduled task '$Name' (superseded by the Windows service)"
    Stop-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -TaskName $Name -Confirm:$false -ErrorAction SilentlyContinue
}

function Stop-DaemonProcesses([string]$ExePath) {
    try {
        $procs = @(Get-CimInstance Win32_Process -Filter "name='printdog.exe'" -ErrorAction Stop |
            Where-Object { $_.ExecutablePath -eq $ExePath })
    } catch {
        $procs = @(Get-WmiObject Win32_Process -Filter "name='printdog.exe'" -ErrorAction SilentlyContinue |
            Where-Object { $_.ExecutablePath -eq $ExePath })
    }
    foreach ($p in $procs) {
        Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
    }
}

function Get-ConfigSection([string]$Content, [string]$SectionName) {
    if (-not $Content) { return $null }
    $pattern = "(?ms)^\s*\[$([regex]::Escape($SectionName))\]\s*.*?(?=^\s*\[|\z)"
    $match = [regex]::Match($Content, $pattern)
    if (-not $match.Success) { return $null }
    $section = $match.Value.Trim()
    if ($section.Length -eq 0) { return $null }
    return $section
}

function New-DaemonConfig(
    [string]$ConfigPath,
    [string]$Root,
    [int]$Port,
    [string]$PrintMode,
    [string]$ApiToken,
    [string]$ExistingCaptureSection = "",
    [string]$WindowsQueueName = "PrintDog V4"
) {
    $dataDir = To-TomlPath (Join-Path $Root "data\printdog.redb")
    $filesDir = To-TomlPath (Join-Path $Root "files")
    $apiUrl = "http://127.0.0.1:$Port"
    $safePrintMode = Escape-TomlString $PrintMode
    $token = if ($null -eq $ApiToken) { "" } else { $ApiToken.Trim() }
    $requireAuth = if ($token.Length -gt 0) { "true" } else { "false" }
    $safeToken = Escape-TomlString $token
    $queueName = if ($null -eq $WindowsQueueName) { "PrintDog V4" } else { $WindowsQueueName.Trim() }
    if ([string]::IsNullOrWhiteSpace($queueName)) { $queueName = "PrintDog V4" }
    $safeWindowsQueueName = Escape-TomlString $queueName
    $securityTokenLine = if ($token.Length -gt 0) { "api_token = `"$safeToken`"" } else { "" }
    $clientTokenLine = if ($token.Length -gt 0) { "api_token = `"$safeToken`"" } else { "" }
    # v4-friendly defaults:
    #   pipe.enabled         = true   ← required for v4 filter ↔ daemon
    #   security.require_auth = false unless -ApiToken is supplied
    #   server.host          = 127.0.0.1 ← v4 is local-only; no LAN exposure
    $config = @"
[server]
host = "127.0.0.1"
port = $Port
body_limit_bytes = 536870912

[database]
driver = "redb"
path = "$dataDir"

[storage]
driver = "local"
path = "$filesDir"

[queue]
driver = "redb"

[worker]
enabled = true
poll_interval_ms = 1000
batch_size = 16
max_attempts = 3
processing_timeout_secs = 300

[print]
mode = "$safePrintMode"
timeout_secs = 60
dry_run_delay_ms = 0

[pipe]
enabled = true
name_prefix = "\\\\.\\pipe\\printdog\\spool"
target_printer = "default"
windows_queue_name = "$safeWindowsQueueName"
queue_watchdog_enabled = true
queue_watchdog_poll_secs = 5
stale_queue_head_timeout_secs = 30

[webhook]
timeout_secs = 10
max_attempts = 3
poll_interval_ms = 1000
batch_size = 16

[security]
require_auth = $requireAuth
$securityTokenLine

[client]
api_url = "$apiUrl"
$clientTokenLine

[maintenance]
enabled = true
retention_days = 30
cleanup_interval_secs = 3600
cleanup_batch_size = 100

[local_file]
enabled = false
allowed_roots = []

[[printers]]
name = "default"
driver = "system"
enabled = true
"@

    if (-not [string]::IsNullOrWhiteSpace($ExistingCaptureSection)) {
        $repair = Repair-DuplicateTomlKeysInSection $ExistingCaptureSection.Trim()
        $config = $config.TrimEnd() + "`r`n`r`n# Preserved from the previous config; read by printdog_filter.dll only.`r`n" + $repair.Section.Trim() + "`r`n"
    }

    Write-Utf8NoBomFile $ConfigPath $config
}

function Test-V4FriendlyDaemonConfig([string]$Content) {
    if (-not $Content) { return $false }

    $requiredPatterns = @(
        '(?ms)^\s*\[server\][^\[]*?host\s*=\s*"?127\.0\.0\.1"?',
        '(?ms)^\s*\[database\][^\[]*?driver\s*=\s*"?redb"?',
        '(?ms)^\s*\[queue\][^\[]*?driver\s*=\s*"?redb"?',
        '(?ms)^\s*\[pipe\][^\[]*?enabled\s*=\s*true',
        '(?ms)^\s*\[pipe\][^\[]*?target_printer\s*=\s*"?default"?'
    )

    foreach ($pattern in $requiredPatterns) {
        if ($Content -notmatch $pattern) { return $false }
    }

    return $true
}

function Install-PrintDogService([string]$ExePath, [string]$ConfigPath) {
    # `service install` recreates the service from scratch (it deletes any
    # prior registration first), so no separate uninstall step is needed.
    & $ExePath service install --config $ConfigPath
    if ($LASTEXITCODE -ne 0) {
        throw "printdog.exe service install failed ($LASTEXITCODE)"
    }
}

function Get-LatestLogTail([string]$LogDir, [int]$Lines) {
    # The service logs via a daily-rolling appender, so the active file is
    # printdog.log.<date>, not a fixed name. Tail whichever is newest.
    if (-not (Test-Path $LogDir)) { return "" }
    $latest = Get-ChildItem -Path $LogDir -Filter "printdog.log*" -File -ErrorAction SilentlyContinue |
        Sort-Object LastWriteTime -Descending | Select-Object -First 1
    if (-not $latest) { return "" }
    try { return (Get-Content $latest.FullName -Tail $Lines -ErrorAction Stop) -join "`n" } catch { return "" }
}

function Start-PrintDogService([string]$ExePath, [string]$LogDir, [int]$Port) {
    & $ExePath service start
    if ($LASTEXITCODE -ne 0) {
        throw "printdog.exe service start failed ($LASTEXITCODE)"
    }
    $deadline = (Get-Date).AddSeconds(30)
    $url = "http://127.0.0.1:$Port/health"
    while ((Get-Date) -lt $deadline) {
        if (Test-HealthEndpoint $url) { return }
        Start-Sleep -Milliseconds 500
    }
    $tail = Get-LatestLogTail $LogDir 80
    throw "Daemon did not become healthy at $url within 30s.`n`nRecent log:`n$tail"
}

$DaemonStaged = $false

if ($SkipDaemonAutoStart) {
    Write-Host ""
    Write-Host "==> Skipping daemon staging (-SkipDaemonAutoStart)"
} else {
    Write-DaemonInstallStep "Locating daemon binary (printdog.exe)"
    $DaemonSource = $null
    foreach ($candidate in @(
        (Join-Path $Repo "printdog.exe"),
        (Join-Path $Repo "target\$Configuration\printdog.exe")
    )) {
        if (Test-Path $candidate) { $DaemonSource = $candidate; break }
    }
    if (-not $DaemonSource) {
        throw @"
printdog.exe not found. Looked in:
  $Repo\printdog.exe (dist layout)
  $Repo\target\$Configuration\printdog.exe (repo layout)

Build it for repo development:
  cargo build --release -p printdog

Or re-run from the dist zip (scripts\package-windows.ps1 output).
If you want to install the driver only and run the daemon manually,
re-run with -SkipDaemonAutoStart.
"@
    }
    Write-Host "    Source: $DaemonSource"

    Write-DaemonInstallStep "Locating standalone log query tool (printdog-logs.exe)"
    $LogToolSource = $null
    foreach ($candidate in @(
        (Join-Path $Repo "printdog-logs.exe"),
        (Join-Path $Repo "target\$Configuration\printdog-logs.exe")
    )) {
        if (Test-Path $candidate) { $LogToolSource = $candidate; break }
    }
    if (-not $LogToolSource) {
        throw @"
printdog-logs.exe not found. Looked in:
  $Repo\printdog-logs.exe (dist layout)
  $Repo\target\$Configuration\printdog-logs.exe (repo layout)

Build all executables for repo development:
  cargo build --release --bins
"@
    }
    Write-Host "    Source: $LogToolSource"

    Write-DaemonInstallStep "Staging daemon at $InstallDir"
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $InstallDir "data") | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $InstallDir "files") | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $InstallDir "logs") | Out-Null

    $installExe = Join-Path $InstallDir "printdog.exe"
    $installLogToolExe = Join-Path $InstallDir "printdog-logs.exe"

    # Stop the service (and any legacy task / stray process) first so we can
    # overwrite the binary without a sharing-violation.
    $existingService = Get-Service -Name $ServiceName -ErrorAction SilentlyContinue
    if ($existingService -and $existingService.Status -ne "Stopped") {
        Write-Host "    Stopping the running PrintDog service before staging"
        Stop-Service -Name $ServiceName -Force -ErrorAction SilentlyContinue
    }
    Remove-LegacyTask $LegacyTaskName
    Stop-DaemonProcesses $installExe

    Copy-Item -LiteralPath $DaemonSource -Destination $installExe -Force
    Copy-Item -LiteralPath $LogToolSource -Destination $installLogToolExe -Force
    Write-Host "    Staged log query tool -> $installLogToolExe"

    $mupdfInstallDir = Join-Path $InstallDir "tools\mupdf"
    $mupdfInstallExe = Join-Path $mupdfInstallDir "mutool.exe"
    if ($StageMupdf -and $MupdfSource) {
        New-Item -ItemType Directory -Force -Path $mupdfInstallDir | Out-Null
        Copy-Item -LiteralPath $MupdfSource -Destination $mupdfInstallExe -Force
        [Environment]::SetEnvironmentVariable("PRINTDOG_MUPDF_EXE", $mupdfInstallExe, "Machine")
        Write-Host "    Staged MuPDF mutool.exe -> $mupdfInstallExe"
    } elseif ($StageMupdf -and (Test-Path $mupdfInstallExe)) {
        [Environment]::SetEnvironmentVariable("PRINTDOG_MUPDF_EXE", $mupdfInstallExe, "Machine")
        Write-Host "    Existing MuPDF mutool.exe found -> $mupdfInstallExe"
    } else {
        [Environment]::SetEnvironmentVariable("PRINTDOG_MUPDF_EXE", $null, "Machine")
        if (Test-Path $mupdfInstallDir) {
            $fullMupdfInstallDir = [System.IO.Path]::GetFullPath($mupdfInstallDir)
            $fullInstallDir = [System.IO.Path]::GetFullPath($InstallDir)
            if ($fullMupdfInstallDir.StartsWith($fullInstallDir, [System.StringComparison]::OrdinalIgnoreCase)) {
                Remove-Item -LiteralPath $mupdfInstallDir -Recurse -Force -ErrorAction SilentlyContinue
            }
        }
        Write-Host "    MuPDF staging disabled; PDFRenderFilter.dll path bypasses XPS backends"
    }

    $configPath = Join-Path $InstallDir "printdog.toml"
    if ((Test-Path $configPath) -and -not $ForceConfig) {
        Write-Host "    Keeping existing $configPath (use -ForceConfig to overwrite)"
        $existing = Get-Content $configPath -Raw -ErrorAction SilentlyContinue
        if (-not (Test-V4FriendlyDaemonConfig $existing)) {
            throw "Existing $configPath is not v4-friendly ([database].driver=redb, [queue].driver=redb, [server].host=127.0.0.1, [pipe].enabled=true, [pipe].target_printer=default are required). Re-run with -ForceConfig to rewrite the config, or edit the file by hand."
        }
    } else {
        $preservedCapture = ""
        if (Test-Path $configPath) {
            $backup = Backup-ConfigIfExists $configPath
            Write-Host "    Backed up existing config to $backup"
            $preservedCapture = Get-ConfigSection (Get-Content $configPath -Raw -ErrorAction SilentlyContinue) "capture"
        }
        New-DaemonConfig $configPath $InstallDir $Port $PrintMode $ApiToken $preservedCapture $PrinterName
        Write-Host "    Wrote $configPath"
        if ($preservedCapture) {
            Write-Host "    Preserved existing [capture] section"
        }
    }

    $queueWatchdogConfig = Ensure-PipeQueueWatchdogConfig $configPath $PrinterName
    if ($queueWatchdogConfig.Changed) {
        Write-Host "    Added v4 queue watchdog config for '$PrinterName'"
    }

    $captureConfig = Ensure-CaptureConfig $configPath $InstallDir $CapturePdfDir $DesiredInputDiagnosticsRetentionDays
    if (-not [string]::IsNullOrWhiteSpace($captureConfig.PdfDir)) {
        Write-Host "    Capture PDF output: $($captureConfig.PdfDir)"
    } else {
        Write-Host "    Capture PDF output not configured; v4 jobs will use internal job storage."
    }
    if ($DesiredInputDiagnosticsRetentionDays -gt 0) {
        if ($captureConfig.Changed) {
            Write-Host "    Enabled filter diagnostics metadata: $($captureConfig.LogDir)\diagnostics\<job_uuid>\metadata.json"
        } else {
            Write-Host "    Filter diagnostics metadata config present: $($captureConfig.LogDir)\diagnostics\<job_uuid>\metadata.json"
        }
    } else {
        Write-Host "    Filter diagnostics metadata disabled (retention_days=0). Use -EnableInputDiagnostics when collecting per-job metadata."
    }

    Write-DaemonInstallStep "Installing the PrintDog Windows service (autostart, no Spooler dependency)"
    Install-PrintDogService $installExe $configPath

    Write-DaemonInstallStep "Starting the service and waiting for /health"
    Start-PrintDogService $installExe (Join-Path $InstallDir "logs") $Port
    Write-Host "    Daemon healthy at http://127.0.0.1:$Port/health"
    $DaemonStaged = $true
}

# -----------------------------------------------------------------------
# 9. Filter capture config (PRINTDOG_CONFIG + [capture] output dirs)
# -----------------------------------------------------------------------
# The v4 filter runs as LocalService and locates printdog.toml via, in order:
# the PRINTDOG_CONFIG env var, C:\printdog\printdog.toml, then %ProgramData%.
# We set PRINTDOG_CONFIG machine-wide so the filter resolves the config
# deterministically regardless of $InstallDir. If the operator added a
# [capture] section pointing pdf_dir / log_dir at custom locations, we create
# those directories and grant the filter's account (LocalService, well-known
# SID S-1-5-19 — used instead of a localized account name so this works on
# non-English Windows) write access. All best-effort: the filter has its own
# writability probe + %ProgramData% fallback, so a failure here never blocks
# printing.

function Get-CaptureDir([string]$Content, [string]$Key) {
    # Isolate the [capture] section (header to next section header or EOF),
    # then pull the quoted value of $Key. Returns $null when absent/empty.
    $section = [regex]::Match($Content, '(?ms)^\s*\[capture\]\s*$(.*?)(?=^\s*\[|\z)')
    if (-not $section.Success) { return $null }
    $kv = [regex]::Match($section.Groups[1].Value, "(?m)^\s*$Key\s*=\s*[`"']([^`"']*)[`"']")
    if (-not $kv.Success) { return $null }
    $val = $kv.Groups[1].Value.Trim()
    if (-not $val) { return $null }
    return $val.Replace("/", "\")
}

Write-Host ""
Write-Host "==> Configuring filter capture (PRINTDOG_CONFIG + [capture] dirs)"
$FilterConfigPath = Join-Path $InstallDir "printdog.toml"
$HasCaptureSection = $false
try {
    # S-1-5-19 = NT AUTHORITY\LOCAL SERVICE (the print filter account).
    # The daemon service normally runs as LocalSystem, but the v4 filter does
    # not. Grant the filter explicit read/traverse access to the install dir
    # and config file so it can honor [capture] without relying on inherited
    # Users/Authenticated Users ACLs.
    & icacls $InstallDir /grant "*S-1-5-19:(OI)(CI)RX" | Out-Null
    if (Test-Path $FilterConfigPath) {
        & icacls $FilterConfigPath /grant "*S-1-5-19:R" | Out-Null
    }
    Write-Host "    LocalService granted read access to $FilterConfigPath"
} catch {
    Write-Warning "    Could not grant LocalService read access to $FilterConfigPath`: $($_.Exception.Message)"
}
try {
    [Environment]::SetEnvironmentVariable("PRINTDOG_CONFIG", $FilterConfigPath, "Machine")
    Write-Host "    PRINTDOG_CONFIG (machine) = $FilterConfigPath"
} catch {
    Write-Warning "    Could not set PRINTDOG_CONFIG: $($_.Exception.Message)"
}

if (Test-Path $FilterConfigPath) {
    $captureContent = Get-Content $FilterConfigPath -Raw -ErrorAction SilentlyContinue
    if ($captureContent) {
        $HasCaptureSection = [bool](Get-ConfigSection $captureContent "capture")
        foreach ($key in @("pdf_dir", "log_dir")) {
            $dir = Get-CaptureDir $captureContent $key
            if (-not $dir) { continue }
            try {
                New-Item -ItemType Directory -Force -Path $dir | Out-Null
                # S-1-5-19 = NT AUTHORITY\LOCAL SERVICE (the filter account).
                # (OI)(CI)M = object + container inherit, Modify rights.
                & icacls $dir /grant "*S-1-5-19:(OI)(CI)M" | Out-Null
                Write-Host "    [capture] $key -> $dir (LocalService granted Modify)"
            } catch {
                Write-Warning "    Could not prepare [capture] $key '$dir': $($_.Exception.Message)"
            }
        }
    }
} else {
    Write-Host "    No $FilterConfigPath yet; add a [capture] section there and re-run to grant its dirs."
}

if ($HasCaptureSection) {
    Write-Host "    Restarting Print Spooler so printdog_filter.dll reloads [capture]"
    try {
        Restart-Service Spooler -Force -ErrorAction Stop
        Start-Sleep -Seconds 2
    } catch {
        Write-Warning "    Could not restart Print Spooler automatically: $($_.Exception.Message). Restart it manually before testing capture paths."
    }
}

Write-Host ""
Write-Host "INSTALL COMPLETE."
Write-Host "Printer:   $PrinterName"
Write-Host "Driver:    $DriverName"
Write-Host "Port:      $PortName"
Write-Host "Pipe:      \\.\pipe\printdog\spool\v1"
if ($DaemonStaged) {
    Write-Host "Daemon:    $InstallDir\printdog.exe  (Windows service '$ServiceName', autostart)"
    Write-Host "Log tool:  $InstallDir\printdog-logs.exe"
    Write-Host "Config:    $InstallDir\printdog.toml"
    if ($StageMupdf -and (Test-Path (Join-Path $InstallDir "tools\mupdf\mutool.exe"))) {
        Write-Host "MuPDF:     $InstallDir\tools\mupdf\mutool.exe  (auto backend fast path)"
    } else {
        Write-Host "MuPDF:     not staged; normal jobs use Windows PDFRenderFilter.dll -> PDF passthrough"
    }
    if ($DesiredInputDiagnosticsRetentionDays -gt 0) {
        Write-Host "Filter diag metadata: $InstallDir\logs\filter\diagnostics\<job_uuid>\metadata.json"
    } else {
        Write-Host "Filter diag metadata: disabled (retention_days=0; use -EnableInputDiagnostics to collect metadata)"
    }
    Write-Host "Health:    http://127.0.0.1:$Port/health"
    Write-Host "Admin:     http://127.0.0.1:$Port/admin/"
    Write-Host ""
    Write-Host "Next:"
    Write-Host "  1. Reboot once to verify auto-start: shutdown /r /t 0"
    Write-Host "  2. After login, Invoke-RestMethod http://127.0.0.1:$Port/health"
    Write-Host "  3. Print to '$PrinterName' from Notepad"
    Write-Host "  4. $InstallDir\printdog.exe driver doctor --printer-name `"$PrinterName`"    # 10 checks"
    Open-AdminPage
} else {
    Write-Host "Daemon:    NOT staged (-SkipDaemonAutoStart)"
    Write-Host ""
    Write-Host "Next:"
    Write-Host "  1. Start the daemon manually (printdog serve --config printdog.toml)"
    Write-Host "  2. Print to '$PrinterName' from Notepad"
    Write-Host "  3. printdog jobs --limit 5    # verify the daemon got the job"
}
