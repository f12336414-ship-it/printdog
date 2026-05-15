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
Where the daemon binary, config, runner script, and logs live. Default
C:\printdog matches packaging\windows\install.ps1 so a single install
location works whether the host came from the legacy IPP path or v4.

.PARAMETER SkipDaemonAutoStart
Skip the entire daemon staging + scheduled task block. The driver is
still installed; the user manages `printdog serve` by hand.

.PARAMETER ForceConfig
Overwrite an existing $InstallDir\printdog.toml. Default off so a
re-run of v4_dev_install.ps1 doesn't wipe a hand-edited config.

.PARAMETER DaemonTaskName
Scheduled task name. Defaults to "PrintDog"; reused intentionally with
packaging\windows\install.ps1 so installing v4 cleanly replaces any
legacy IPP task that registered the same name.
#>
param(
    [string]$Configuration = "release",
    [string]$PrinterName   = "PrintDog V4",
    [string]$DriverName    = "PrintDog Virtual Printer",
    [string]$PortName      = "PRINTDOGV4PORT",
    [string]$InstallDir    = "C:\printdog",
    [string]$DaemonTaskName = "PrintDog",
    [switch]$SkipBuild,
    [switch]$SkipTestSigning,
    [switch]$SkipDaemonAutoStart,
    [switch]$ForceConfig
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
    $trimmed = "$line".Trim()
    if ($trimmed -match '^[^:]+:\s*(oem\d+\.inf)\s*$') {
        $publishedInf = $Matches[1]
        break
    }
}
if (-not $publishedInf) {
    $drivers = & pnputil.exe /enum-drivers 2>&1
    $currentPublished = $null
    $currentOriginal = $null
    foreach ($line in $drivers) {
        $trimmed = "$line".Trim()
        if (-not $trimmed) {
            if ($currentPublished -and $currentOriginal -and $currentOriginal.ToLower() -eq "printdog.inf") {
                $publishedInf = $currentPublished
                break
            }
            $currentPublished = $null
            $currentOriginal = $null
            continue
        }
        if ($trimmed -match '^[^:]+:\s*(.+)$') {
            $value = $Matches[1].Trim()
            if ($value -match '^oem\d+\.inf$') {
                $currentPublished = $value
            } elseif ($value.ToLower() -eq "printdog.inf") {
                $currentOriginal = $value
            }
        }
    }
    if (-not $publishedInf -and $currentPublished -and $currentOriginal -and $currentOriginal.ToLower() -eq "printdog.inf") {
        $publishedInf = $currentPublished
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

# -----------------------------------------------------------------------
# 8. Daemon staging + scheduled task (auto-start on boot)
# -----------------------------------------------------------------------
# Without this block the v4 driver is installed but `printdog serve` is
# not running, so any application that prints to "PrintDog V4" stalls on
# a dead pipe. The block:
#   a) locates printdog.exe (dist sibling or repo target\release\)
#   b) stages binary + config + runner under $InstallDir
#   c) registers a SYSTEM scheduled task with BootTrigger so the daemon
#      starts after every reboot without a user login
#   d) starts the task once and waits for /health to return ok
#
# Re-uses the task name "PrintDog" from packaging\windows\install.ps1 so
# upgrading from the legacy IPP install path replaces that task cleanly
# instead of leaving a stale one behind.

function Write-DaemonInstallStep([string]$Message) {
    Write-Host ""
    Write-Host "==> $Message"
}

function Write-Utf8NoBomFile([string]$Path, [string]$Content) {
    $enc = New-Object System.Text.UTF8Encoding -ArgumentList $false
    [System.IO.File]::WriteAllText($Path, $Content, $enc)
}

function Write-Utf16File([string]$Path, [string]$Content) {
    [System.IO.File]::WriteAllText($Path, $Content, [System.Text.Encoding]::Unicode)
}

function Test-CommandExists([string]$Name) {
    return $null -ne (Get-Command $Name -ErrorAction SilentlyContinue)
}

function To-TomlPath([string]$Path) {
    return $Path.Replace("\", "/")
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

function Test-DaemonTaskExists([string]$Name) {
    if (Test-CommandExists "Get-ScheduledTask") {
        return $null -ne (Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue)
    }
    & schtasks.exe /Query /TN $Name > $null 2>&1
    return $LASTEXITCODE -eq 0
}

function Stop-DaemonTask([string]$Name) {
    & schtasks.exe /End /TN $Name > $null 2>&1
    if (Test-CommandExists "Stop-ScheduledTask") {
        Stop-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue
    }
}

function Remove-DaemonTask([string]$Name) {
    & schtasks.exe /Delete /TN $Name /F > $null 2>&1
    if (Test-CommandExists "Unregister-ScheduledTask") {
        Unregister-ScheduledTask -TaskName $Name -Confirm:$false -ErrorAction SilentlyContinue
    }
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

function New-DaemonRunnerScript([string]$RunnerPath, [string]$Root) {
    $script = @"
`$ErrorActionPreference = "Stop"
`$Root = "$Root"
`$env:RUST_LOG = "printdog=info,tower_http=info"
Set-Location `$Root
New-Item -ItemType Directory -Force -Path "`$Root\logs" | Out-Null
& "`$Root\printdog.exe" serve --config "`$Root\printdog.toml" >> "`$Root\logs\printdog.log" 2>&1
"@
    Write-Utf8NoBomFile $RunnerPath $script
}

function New-DaemonConfig([string]$ConfigPath, [string]$Root) {
    $dataDir = To-TomlPath (Join-Path $Root "data\printdog.db")
    $filesDir = To-TomlPath (Join-Path $Root "files")
    # v4-friendly defaults:
    #   pipe.enabled         = true   ← required for v4 filter ↔ daemon
    #   ipp.enabled          = false  ← v4 path doesn't need IPP endpoint
    #   security.require_auth = false ← personal-use loopback only
    #   server.host          = 127.0.0.1 ← v4 is local-only; no LAN exposure
    $config = @"
[server]
host = "127.0.0.1"
port = 631
body_limit_bytes = 536870912

[database]
driver = "sqlite"
path = "$dataDir"

[storage]
driver = "local"
path = "$filesDir"

[queue]
driver = "sqlite"

[worker]
enabled = true
poll_interval_ms = 1000
batch_size = 16
max_attempts = 3
processing_timeout_secs = 300

[print]
mode = "dry-run"
timeout_secs = 60
dry_run_delay_ms = 0

[ipp]
enabled = false

[pipe]
enabled = true
name_prefix = "\\\\.\\pipe\\printdog\\spool"

[webhook]
timeout_secs = 10
max_attempts = 3
poll_interval_ms = 1000
batch_size = 16

[security]
require_auth = false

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
    Write-Utf8NoBomFile $ConfigPath $config
}

function Test-V4FriendlyDaemonConfig([string]$Content) {
    if (-not $Content) { return $false }

    $requiredPatterns = @(
        '(?ms)^\s*\[server\][^\[]*?host\s*=\s*"?127\.0\.0\.1"?',
        '(?ms)^\s*\[ipp\][^\[]*?enabled\s*=\s*false',
        '(?ms)^\s*\[pipe\][^\[]*?enabled\s*=\s*true',
        '(?ms)^\s*\[security\][^\[]*?require_auth\s*=\s*false'
    )

    foreach ($pattern in $requiredPatterns) {
        if ($Content -notmatch $pattern) { return $false }
    }

    return $true
}

function New-DaemonTaskXml([string]$RunnerPath, [string]$WorkingDir) {
    $runner = [System.Security.SecurityElement]::Escape($RunnerPath)
    $wd = [System.Security.SecurityElement]::Escape($WorkingDir)
    return @"
<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>PrintDog daemon (v4 driver path)</Description>
  </RegistrationInfo>
  <Principals>
    <Principal id="Author">
      <UserId>S-1-5-18</UserId>
      <RunLevel>HighestAvailable</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <IdleSettings>
      <Duration>PT10M</Duration>
      <WaitTimeout>PT1H</WaitTimeout>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
    <UseUnifiedSchedulingEngine>true</UseUnifiedSchedulingEngine>
  </Settings>
  <Triggers>
    <BootTrigger />
  </Triggers>
  <Actions Context="Author">
    <Exec>
      <Command>powershell.exe</Command>
      <Arguments>-NoProfile -ExecutionPolicy Bypass -File "$runner"</Arguments>
      <WorkingDirectory>$wd</WorkingDirectory>
    </Exec>
  </Actions>
</Task>
"@
}

function Register-DaemonTask([string]$Name, [string]$RunnerPath, [string]$WorkingDir) {
    if (Test-DaemonTaskExists $Name) {
        Stop-DaemonTask $Name
        Remove-DaemonTask $Name
        Start-Sleep -Milliseconds 500
    }

    $xmlPath = Join-Path $WorkingDir "printdog-task.xml"
    Write-Utf16File $xmlPath (New-DaemonTaskXml $RunnerPath $WorkingDir)
    try {
        & schtasks.exe /Create /TN $Name /XML $xmlPath /F | Out-Null
        if ($LASTEXITCODE -ne 0) {
            throw "schtasks.exe /Create /XML failed ($LASTEXITCODE)"
        }
    } catch {
        if (-not (Test-CommandExists "Register-ScheduledTask")) { throw }
        Write-Host "    schtasks.exe XML registration failed, trying ScheduledTasks module: $($_.Exception.Message)"
        $action = New-ScheduledTaskAction `
            -Execute "powershell.exe" `
            -Argument "-NoProfile -ExecutionPolicy Bypass -File `"$RunnerPath`"" `
            -WorkingDirectory $WorkingDir
        $trigger = New-ScheduledTaskTrigger -AtStartup
        $principal = New-ScheduledTaskPrincipal `
            -UserId "NT AUTHORITY\SYSTEM" `
            -LogonType ServiceAccount `
            -RunLevel Highest
        $settings = New-ScheduledTaskSettingsSet `
            -AllowStartIfOnBatteries `
            -DontStopIfGoingOnBatteries `
            -MultipleInstances IgnoreNew
        Register-ScheduledTask `
            -TaskName $Name `
            -Action $action `
            -Trigger $trigger `
            -Principal $principal `
            -Settings $settings `
            -Description "PrintDog daemon (v4 driver path)" `
            -Force | Out-Null
    } finally {
        Remove-Item -LiteralPath $xmlPath -Force -ErrorAction SilentlyContinue
    }
}

function Start-DaemonAndWait([string]$Name, [string]$LogPath) {
    & schtasks.exe /Run /TN $Name | Out-Null
    if ($LASTEXITCODE -ne 0) {
        throw "schtasks.exe /Run failed ($LASTEXITCODE)"
    }
    $deadline = (Get-Date).AddSeconds(30)
    $url = "http://127.0.0.1:631/health"
    while ((Get-Date) -lt $deadline) {
        if (Test-HealthEndpoint $url) { return }
        Start-Sleep -Milliseconds 500
    }
    $tail = ""
    if (Test-Path $LogPath) {
        try { $tail = (Get-Content $LogPath -Tail 80 -ErrorAction Stop) -join "`n" } catch {}
    }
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

    Write-DaemonInstallStep "Staging daemon at $InstallDir"
    New-Item -ItemType Directory -Force -Path $InstallDir | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $InstallDir "data") | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $InstallDir "files") | Out-Null
    New-Item -ItemType Directory -Force -Path (Join-Path $InstallDir "logs") | Out-Null

    # Stop the task and any running printdog.exe first so we can overwrite
    # the binary without a sharing-violation.
    if (Test-DaemonTaskExists $DaemonTaskName) {
        Stop-DaemonTask $DaemonTaskName
        Start-Sleep -Milliseconds 500
    }
    Stop-DaemonProcesses (Join-Path $InstallDir "printdog.exe")

    Copy-Item -LiteralPath $DaemonSource -Destination (Join-Path $InstallDir "printdog.exe") -Force

    $configPath = Join-Path $InstallDir "printdog.toml"
    $configWasFresh = $false
    if ((Test-Path $configPath) -and -not $ForceConfig) {
        Write-Host "    Keeping existing $configPath (use -ForceConfig to overwrite)"
        $existing = Get-Content $configPath -Raw -ErrorAction SilentlyContinue
        if (-not (Test-V4FriendlyDaemonConfig $existing)) {
            throw "Existing $configPath is not v4-friendly ([server].host=127.0.0.1, [ipp].enabled=false, [pipe].enabled=true, [security].require_auth=false are required). Re-run with -ForceConfig to rewrite the config, or edit the file by hand."
        }
    } else {
        New-DaemonConfig $configPath $InstallDir
        $configWasFresh = $true
        Write-Host "    Wrote $configPath"
    }

    $runnerPath = Join-Path $InstallDir "run-printdog.ps1"
    New-DaemonRunnerScript $runnerPath $InstallDir
    Write-Host "    Wrote $runnerPath"

    Write-DaemonInstallStep "Registering scheduled task '$DaemonTaskName' (SYSTEM, BootTrigger)"
    Register-DaemonTask $DaemonTaskName $runnerPath $InstallDir

    Write-DaemonInstallStep "Starting daemon and waiting for /health"
    $logPath = Join-Path $InstallDir "logs\printdog.log"
    Start-DaemonAndWait $DaemonTaskName $logPath
    Write-Host "    Daemon healthy at http://127.0.0.1:631/health"
    $DaemonStaged = $true
}

Write-Host ""
Write-Host "INSTALL COMPLETE."
Write-Host "Printer:   $PrinterName"
Write-Host "Driver:    $DriverName"
Write-Host "Port:      $PortName"
Write-Host "Pipe:      \\.\pipe\printdog\spool\v1"
if ($DaemonStaged) {
    Write-Host "Daemon:    $InstallDir\printdog.exe  (scheduled task '$DaemonTaskName', SYSTEM, at boot)"
    Write-Host "Config:    $InstallDir\printdog.toml"
    Write-Host "Health:    http://127.0.0.1:631/health"
    Write-Host ""
    Write-Host "Next:"
    Write-Host "  1. Reboot once to verify auto-start: shutdown /r /t 0"
    Write-Host "  2. After login, Invoke-RestMethod http://127.0.0.1:631/health"
    Write-Host "  3. Print to '$PrinterName' from Notepad"
    Write-Host "  4. $InstallDir\printdog.exe driver doctor    # 10 checks"
} else {
    Write-Host "Daemon:    NOT staged (-SkipDaemonAutoStart)"
    Write-Host ""
    Write-Host "Next:"
    Write-Host "  1. Start the daemon manually (printdog serve --config printdog.toml)"
    Write-Host "  2. Print to '$PrinterName' from Notepad"
    Write-Host "  3. printdog jobs --limit 5    # verify the daemon got the job"
}
