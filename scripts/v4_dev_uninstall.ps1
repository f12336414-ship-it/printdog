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

.PARAMETER DaemonTaskName
Scheduled task to stop and delete. Defaults to "PrintDog" — matches
what v4_dev_install.ps1 registers and what the legacy IPP installer
used.

.PARAMETER InstallDir
Used only with -PurgeInstallDir. Default C:\printdog.

.PARAMETER PurgeInstallDir
Also delete the staged daemon binary and runner script under
$InstallDir. data/, files/, and printdog.toml are preserved so a
re-install can pick up the prior config and job history.
#>
param(
    [string]$PrinterName        = "PrintDog V4",
    [string]$PortName           = "PRINTDOGV4PORT",
    [string]$DaemonTaskName     = "PrintDog",
    [string]$InstallDir         = "C:\printdog",
    [switch]$RemoveTestCert,
    [switch]$DisableTestSigning,
    [switch]$PurgeInstallDir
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

function Test-CommandExists([string]$Name) {
    return $null -ne (Get-Command $Name -ErrorAction SilentlyContinue)
}

function Test-DaemonTaskExists([string]$Name) {
    if (Test-CommandExists "Get-ScheduledTask") {
        return $null -ne (Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue)
    }
    & schtasks.exe /Query /TN $Name > $null 2>&1
    return $LASTEXITCODE -eq 0
}

Assert-Admin

# -----------------------------------------------------------------------
# 0. Daemon scheduled task (stop + remove before driver/printer cleanup)
# -----------------------------------------------------------------------
# Stopping the task first releases printdog.exe so any later file delete
# under $InstallDir doesn't hit a sharing violation.

if (Test-DaemonTaskExists $DaemonTaskName) {
    Write-Host "==> Stop + delete scheduled task '$DaemonTaskName'"
    & schtasks.exe /End /TN $DaemonTaskName > $null 2>&1
    if (Test-CommandExists "Stop-ScheduledTask") {
        Stop-ScheduledTask -TaskName $DaemonTaskName -ErrorAction SilentlyContinue
    }
    Start-Sleep -Milliseconds 500
    & schtasks.exe /Delete /TN $DaemonTaskName /F > $null 2>&1
    if (Test-CommandExists "Unregister-ScheduledTask") {
        Unregister-ScheduledTask -TaskName $DaemonTaskName -Confirm:$false -ErrorAction SilentlyContinue
    }
} else {
    Write-Host "==> Scheduled task '$DaemonTaskName' not present, skipping"
}

# Kill any orphan printdog.exe processes belonging to $InstallDir, in
# case the task removal raced or the user started the daemon by hand.
$expectedExe = Join-Path $InstallDir "printdog.exe"
try {
    $procs = @(Get-CimInstance Win32_Process -Filter "name='printdog.exe'" -ErrorAction Stop |
        Where-Object { $_.ExecutablePath -eq $expectedExe })
} catch {
    $procs = @(Get-WmiObject Win32_Process -Filter "name='printdog.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.ExecutablePath -eq $expectedExe })
}
foreach ($p in $procs) {
    Stop-Process -Id $p.ProcessId -Force -ErrorAction SilentlyContinue
}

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
$current = @{
    Published = $null
    Original = $null
    Provider = $null
}
$driverEntries = New-Object System.Collections.ArrayList
foreach ($line in $drivers) {
    $line = $line.Trim()
    if (-not $line) {
        if ($current.Published -or $current.Original -or $current.Provider) {
            $driverEntries.Add([object]$current) | Out-Null
        }
        $current = @{
            Published = $null
            Original = $null
            Provider = $null
        }
        continue
    }
    if ($line -match '^[^:]+:\s*(.+)$') {
        $value = $Matches[1].Trim()
        if ($value -match '^oem\d+\.inf$') {
            $current["Published"] = $value
        } elseif ($value.ToLower() -eq "printdog.inf") {
            $current["Original"] = $value
        } else {
            $current["Provider"] = $value
        }
    }
}
if ($current.Published -or $current.Original -or $current.Provider) {
    $driverEntries.Add([object]$current) | Out-Null
}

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

# -----------------------------------------------------------------------
# 6. Optional: purge staged daemon binary / runner
# -----------------------------------------------------------------------
# Only the things v4_dev_install.ps1 wrote get removed. data/, files/,
# and printdog.toml are left alone so re-installing keeps prior job
# history and any hand-edited config. The user can rm -rf the whole
# directory themselves if they want a truly clean slate.

if ($PurgeInstallDir) {
    Write-Host "==> Purging staged daemon files under $InstallDir"
    foreach ($leaf in @("printdog.exe", "run-printdog.ps1", "printdog-task.xml")) {
        $path = Join-Path $InstallDir $leaf
        if (Test-Path $path) {
            Write-Host "    rm $path"
            Remove-Item -LiteralPath $path -Force -ErrorAction SilentlyContinue
        }
    }
}

Write-Host ""
Write-Host "UNINSTALL COMPLETE."
