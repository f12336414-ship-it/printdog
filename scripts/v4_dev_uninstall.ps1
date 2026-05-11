<#
.SYNOPSIS
PrintDog v4 driver — DEVELOPER uninstall (test signing).

.DESCRIPTION
Reverses what v4_dev_install.ps1 did, in roughly the opposite order:
  1. Remove the printer (if present).
  2. Remove the printer port (if no other printer references it).
  3. pnputil /enum-drivers → find oem<NN>.inf for OriginalName "PrintDog.inf"
     → /delete-driver /uninstall.
  4. Optionally remove the test cert from TrustedPublisher / Root / My.
  5. Optionally disable test signing mode.

.PARAMETER PrinterName
Name to remove. Must match what v4_dev_install.ps1 added.

.PARAMETER PortName
Local port name to remove.

.PARAMETER RemoveTestCert
Also delete the self-signed cert. Off by default (cert is harmless to
leave; helpful if you reinstall).

.PARAMETER DisableTestSigning
Run `bcdedit /set testsigning off`. Off by default (REBOOT REQUIRED to
take effect; you usually want to keep it on for ongoing dev).
#>
param(
    [string]$PrinterName        = "PrintDog V4",
    [string]$PortName           = "PRINTDOGV4PORT",
    [switch]$RemoveTestCert,
    [switch]$DisableTestSigning
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

function Assert-Admin {
    $current = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($current)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "v4_dev_uninstall.ps1 must run elevated."
    }
}

Assert-Admin

# -----------------------------------------------------------------------
# 1. Printer
# -----------------------------------------------------------------------

if (Get-Printer -Name $PrinterName -ErrorAction SilentlyContinue) {
    Write-Host "==> Remove-Printer $PrinterName"
    Remove-Printer -Name $PrinterName
} else {
    Write-Host "==> Printer $PrinterName not present, skipping"
}

# -----------------------------------------------------------------------
# 2. Port (only if unused by other printers)
# -----------------------------------------------------------------------

$port = Get-PrinterPort -Name $PortName -ErrorAction SilentlyContinue
if ($port) {
    $stillUsed = @(Get-Printer | Where-Object { $_.PortName -eq $PortName }).Count
    if ($stillUsed -eq 0) {
        Write-Host "==> Remove-PrinterPort $PortName"
        Remove-PrinterPort -Name $PortName
    } else {
        Write-Host "==> Port $PortName still in use by another printer, leaving in place"
    }
}

# -----------------------------------------------------------------------
# 3. Driver package
# -----------------------------------------------------------------------

Write-Host "==> Searching pnputil for PrintDog.inf"
$drivers = & pnputil.exe /enum-drivers 2>&1
$current = @{}
$driverEntries = New-Object System.Collections.ArrayList
foreach ($line in $drivers) {
    $line = $line.Trim()
    if (-not $line) {
        if ($current.Count) { $driverEntries.Add([object]$current) | Out-Null; $current = @{} }
        continue
    }
    if ($line -match '^Published\s*Name\s*:\s*(.*)$') { $current["Published"] = $Matches[1] }
    if ($line -match '^Original\s*Name\s*:\s*(.*)$')  { $current["Original"]  = $Matches[1] }
    if ($line -match '^Provider\s*Name\s*:\s*(.*)$')  { $current["Provider"]  = $Matches[1] }
}
if ($current.Count) { $driverEntries.Add([object]$current) | Out-Null }

$ours = $driverEntries | Where-Object {
    $_.Original -and $_.Original.Trim().ToLower() -eq "printdog.inf"
}

if ($ours) {
    foreach ($pkg in $ours) {
        if (Get-PrinterDriver -Name "PrintDog Virtual Printer" -ErrorAction SilentlyContinue) {
            Write-Host "==> Remove-PrinterDriver PrintDog Virtual Printer"
            Remove-PrinterDriver -Name "PrintDog Virtual Printer"
        }
        Write-Host "==> pnputil /delete-driver $($pkg.Published) /uninstall /force"
        & pnputil.exe /delete-driver $pkg.Published /uninstall /force | Out-Host
        if ($LASTEXITCODE -ne 0) {
            throw "pnputil /delete-driver $($pkg.Published) failed with exit code $LASTEXITCODE"
        }
    }
} else {
    Write-Host "==> No PrintDog.inf entries in pnputil /enum-drivers, skipping"
}

# -----------------------------------------------------------------------
# 4. Test cert
# -----------------------------------------------------------------------

if ($RemoveTestCert) {
    $subject = "CN=PrintDog Test Signing Cert"
    foreach ($path in @(
        "Cert:\CurrentUser\My",
        "Cert:\LocalMachine\TrustedPublisher",
        "Cert:\LocalMachine\Root"
    )) {
        if (-not (Test-Path $path)) { continue }
        Get-ChildItem $path -ErrorAction SilentlyContinue |
            Where-Object Subject -eq $subject |
            ForEach-Object {
                Write-Host "==> Removing cert $($_.Thumbprint) from $path"
                Remove-Item -Path $_.PSPath -Force
            }
    }
}

# -----------------------------------------------------------------------
# 5. Test signing
# -----------------------------------------------------------------------

if ($DisableTestSigning) {
    Write-Host "==> bcdedit /set testsigning off (reboot required)"
    & bcdedit /set testsigning off | Out-Host
}

Write-Host ""
Write-Host "UNINSTALL COMPLETE."
