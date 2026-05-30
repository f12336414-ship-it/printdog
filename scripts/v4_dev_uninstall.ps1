<#
.SYNOPSIS
PrintDog v4 driver — DEVELOPER uninstall (test signing).

.DESCRIPTION
Reverses what v4_dev_install.ps1 did and, by default, removes everything
PrintDog left on the machine:
  1. Stop + delete the "PrintDog" Windows service.
  2. Remove a legacy "PrintDog" scheduled task, if one exists.
  3. Remove the v4 + legacy IPP printers and their ports.
  4. pnputil /delete-driver the PrintDog.inf driver package.
  5. Remove the self-signed test cert from My / TrustedPublisher / Root.
  6. Remove legacy PrintDog firewall rules.
  7. Remove the machine PRINTDOG_CONFIG environment variable.
  8. Delete the install directory (C:\printdog) and %ProgramData%\printdog,
     including the redb database, captured PDFs, logs, and config.

The script self-elevates via UAC when not already running as admin.

.PARAMETER PrinterName
Name to remove. Must match what v4_dev_install.ps1 added.

.PARAMETER PortName
Local port name to remove.

.PARAMETER InstallDir
Install directory to delete. Default C:\printdog.

.PARAMETER KeepData
Keep the install directory and %ProgramData%\printdog instead of deleting
them. Use when you intend to reinstall and want the prior config / job
history preserved.

.PARAMETER KeepTestCert
Keep the self-signed test cert. Useful if you plan to reinstall — a kept
cert lets the next install skip cert generation.

.PARAMETER DisableTestSigning
Run `bcdedit /set testsigning off`. Off by default: it needs a reboot and
may affect other test-signed drivers on the machine.

.PARAMETER NoSelfElevate
Internal — set automatically on the elevated relaunch to stop an
elevation loop.
#>
param(
    [string]$PrinterName        = "PrintDog V4",
    [string]$PortName           = "PRINTDOGV4PORT",
    [string]$InstallDir         = "C:\printdog",
    [switch]$KeepData,
    [switch]$KeepTestCert,
    [switch]$DisableTestSigning,
    [switch]$NoSelfElevate
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

# sc.exe reports status via exit codes we inspect ourselves; stop PowerShell
# 7.3+ from turning a non-zero native exit into a terminating error.
if (Get-Variable -Name PSNativeCommandUseErrorActionPreference -Scope Global -ErrorAction SilentlyContinue) {
    $PSNativeCommandUseErrorActionPreference = $false
}

$ServiceName    = "PrintDog"
$LegacyTaskName = "PrintDog"
$DriverName     = "PrintDog Virtual Printer"
$LegacyIppPrinterName = "PrintDog"
$FirewallRulePrefix = "PrintDog IPP"
$EnvVarName     = "PRINTDOG_CONFIG"

function Test-IsAdmin {
    return ([Security.Principal.WindowsPrincipal][Security.Principal.WindowsIdentity]::GetCurrent()).IsInRole(
        [Security.Principal.WindowsBuiltInRole]::Administrator
    )
}

function Restart-ElevatedIfNeeded {
    if ((Test-IsAdmin) -or $NoSelfElevate) {
        return
    }

    Write-Host "Administrator privileges are required. Relaunching elevated..."
    $argList = New-Object System.Collections.Generic.List[string]
    $argList.Add("-NoProfile")
    $argList.Add("-ExecutionPolicy")
    $argList.Add("Bypass")
    $argList.Add("-File")
    $argList.Add($PSCommandPath)
    foreach ($entry in $MyInvocation.BoundParameters.GetEnumerator()) {
        if ($entry.Key -eq "NoSelfElevate") {
            continue
        }
        if ($entry.Value -is [System.Management.Automation.SwitchParameter]) {
            if ($entry.Value.IsPresent) {
                $argList.Add("-$($entry.Key)")
            }
            continue
        }
        $argList.Add("-$($entry.Key)")
        $argList.Add([string]$entry.Value)
    }
    $argList.Add("-NoSelfElevate")

    try {
        $proc = Start-Process -FilePath "powershell.exe" -ArgumentList $argList.ToArray() -Verb RunAs -Wait -PassThru
        exit $proc.ExitCode
    } catch {
        Write-Error "Elevation was cancelled or failed: $($_.Exception.Message)"
        exit 1
    }
}

function Assert-SafeInstallDir([string]$Path) {
    $full = [System.IO.Path]::GetFullPath($Path)
    $root = [System.IO.Path]::GetPathRoot($full)
    if ($full.TrimEnd("\") -eq $root.TrimEnd("\")) {
        throw "Refusing to remove drive root: $full"
    }
    if ((Split-Path -Leaf $full) -ne "printdog") {
        throw "Refusing to remove a directory not named 'printdog': $full"
    }
    return $full
}

function Remove-PrintDogDir([string]$Path, [string]$Label) {
    if (-not (Test-Path $Path)) {
        Write-Host "    ${Label} not present: $Path"
        return
    }
    $full = Assert-SafeInstallDir $Path
    Remove-Item -LiteralPath $full -Recurse -Force
    Write-Host "    Removed ${Label}: $full"
}

function Remove-PrintDogService([string]$ExePath) {
    if (-not (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue)) {
        Write-Host "==> Service '$ServiceName' not present, skipping"
        return
    }

    # Prefer the bundled binary: `service uninstall` stops then deletes the
    # service and exits 0 even when it was already gone.
    if (Test-Path $ExePath) {
        try {
            & $ExePath service uninstall
            if ($LASTEXITCODE -eq 0) {
                Write-Host "==> Removed service '$ServiceName'"
                return
            }
            Write-Host "==> printdog.exe service uninstall exited $LASTEXITCODE; falling back to sc.exe"
        } catch {
            Write-Host "==> printdog.exe service uninstall failed: $($_.Exception.Message); falling back to sc.exe"
        }
    }

    try { & sc.exe stop $ServiceName | Out-Null } catch {}
    Start-Sleep -Seconds 1
    try { & sc.exe delete $ServiceName | Out-Null } catch {}

    if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
        Write-Host "==> Service '$ServiceName' still present after removal attempt"
    } else {
        Write-Host "==> Removed service '$ServiceName'"
    }
}

function Remove-LegacyTask([string]$Name) {
    $task = Get-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue
    if (-not $task) {
        Write-Host "==> Legacy scheduled task '$Name' not present, skipping"
        return
    }
    Write-Host "==> Removing legacy scheduled task '$Name'"
    Stop-ScheduledTask -TaskName $Name -ErrorAction SilentlyContinue
    Unregister-ScheduledTask -TaskName $Name -Confirm:$false -ErrorAction SilentlyContinue
}

function Restart-PrintStackForDriverRemoval {
    Write-Host "==> Restarting print stack to release printdog_filter.dll"
    try { Stop-Service -Name PrintFilterPipelineSvc -Force -ErrorAction SilentlyContinue } catch {}
    try {
        Restart-Service -Name Spooler -Force -ErrorAction Stop
    } catch {
        Write-Host "    Could not restart Spooler: $($_.Exception.Message)"
        try { Start-Service -Name Spooler -ErrorAction Stop } catch {}
    }
    try {
        $svc = Get-Service -Name Spooler -ErrorAction Stop
        if ($svc.Status -ne "Running") {
            Start-Service -Name Spooler -ErrorAction Stop
            $svc.WaitForStatus("Running", [TimeSpan]::FromSeconds(20))
        }
    } catch {
        Write-Host "    Spooler is not confirmed running: $($_.Exception.Message)"
    }
    Start-Sleep -Seconds 2
}

function Get-PrintDogPrinters {
    # Why: previous versions only removed the two hardcoded names ("PrintDog
    # V4" / "PrintDog"). A printer queue with any other name (renamed by the
    # user, leftover from an older deploy, or auto-created variant) keeps a
    # handle on the driver and makes Remove-PrinterDriver fail with HRESULT
    # 0x80070bb9. Scan by DriverName / Name substring so we catch all of
    # them in one sweep, and merge with the hardcoded defaults as a belt-
    # and-suspenders fallback for printers whose driver entry is broken.
    $all = @()
    try {
        $all = @(Get-Printer -ErrorAction SilentlyContinue |
            Where-Object { $_.DriverName -like "*PrintDog*" -or $_.Name -like "*PrintDog*" })
    } catch {}
    foreach ($name in @($PrinterName, $LegacyIppPrinterName)) {
        if ([string]::IsNullOrWhiteSpace($name)) { continue }
        $hit = Get-Printer -Name $name -ErrorAction SilentlyContinue
        if ($hit) { $all += $hit }
    }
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

function Remove-PrintDogPrinter($printer) {
    if (-not $printer) { return $null }
    $name = $printer.Name
    $portName = $printer.PortName
    Write-Host "==> Remove-Printer $name (driver: $($printer.DriverName), port: $portName)"
    # Flush any pending jobs first; a printer with an Error/Retained job in
    # the queue refuses Remove-Printer with "printer is in use".
    Clear-PrinterJobs $name
    try {
        Remove-Printer -Name $name -ErrorAction Stop
    } catch {
        Write-Host "    Remove-Printer $name failed: $($_.Exception.Message); bouncing Spooler and retrying"
        try { Restart-Service Spooler -Force -ErrorAction Stop } catch {}
        Start-Sleep -Seconds 2
        Clear-PrinterJobs $name
        try {
            Remove-Printer -Name $name -ErrorAction Stop
        } catch {
            throw "Remove-Printer $name failed after Spooler restart: $($_.Exception.Message). Close applications using this printer and rerun UNINSTALL.cmd; do not delete C:\printdog manually."
        }
    }
    if (Get-Printer -Name $name -ErrorAction SilentlyContinue) {
        throw "Printer '$name' still exists after removal attempt. Close applications using this printer and rerun UNINSTALL.cmd."
    }
    return $portName
}

function Remove-PrinterPortIfUnused([string]$PortName) {
    if ([string]::IsNullOrWhiteSpace($PortName)) {
        return
    }

    $port = Get-PrinterPort -Name $PortName -ErrorAction SilentlyContinue
    if (-not $port) {
        return
    }

    $stillUsed = @(Get-Printer | Where-Object { $_.PortName -eq $PortName }).Count
    if ($stillUsed -eq 0) {
        Write-Host "==> Remove-PrinterPort $PortName"
        Remove-PrinterPort -Name $PortName
    } else {
        Write-Host "==> Port $PortName still in use by another printer, leaving in place"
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

Restart-ElevatedIfNeeded
if (-not (Test-IsAdmin)) {
    throw "v4_dev_uninstall.ps1 must run elevated."
}

$installExe = Join-Path $InstallDir "printdog.exe"

# -----------------------------------------------------------------------
# 0. Windows service + legacy scheduled task
# -----------------------------------------------------------------------
# Removing the service first stops printdog.exe, so the later install-dir
# delete doesn't hit a sharing violation on the locked binary.

Remove-PrintDogService $installExe
Remove-LegacyTask $LegacyTaskName

# Kill any orphan printdog.exe still running from $InstallDir, in case a
# foreground `printdog serve` was started by hand.
Stop-DaemonProcesses $installExe
Restart-PrintStackForDriverRemoval

# -----------------------------------------------------------------------
# 1. Printer
# -----------------------------------------------------------------------

$portsToPrune = New-Object System.Collections.Generic.List[string]
$printers = @(Get-PrintDogPrinters)
if ($printers.Count -eq 0) {
    Write-Host "==> No PrintDog printers present, skipping"
}
foreach ($printer in $printers) {
    $portName = Remove-PrintDogPrinter $printer
    if ($portName -and -not $portsToPrune.Contains($portName)) {
        $portsToPrune.Add($portName) | Out-Null
    }
}

$remainingPrinters = @(Get-PrintDogPrinters)
if ($remainingPrinters.Count -gt 0) {
    $names = ($remainingPrinters | ForEach-Object { "$($_.Name) (driver=$($_.DriverName))" }) -join ", "
    throw "PrintDog-backed printers remain after removal: $names"
}

# -----------------------------------------------------------------------
# 2. Port (only if unused by other printers)
# -----------------------------------------------------------------------

if (-not $portsToPrune.Contains($PortName)) {
    $portsToPrune.Add($PortName) | Out-Null
}
foreach ($portName in $portsToPrune) {
    Remove-PrinterPortIfUnused $portName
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
        # Remove every installed driver whose name references PrintDog, not
        # just $DriverName. A renamed or pre-existing driver entry pinned
        # the package the first time around and surfaced as
        # "驱动程序正在被使用 (HRESULT 0x80070bb9)".
        $drvNames = @()
        try {
            $drvNames += @(Get-PrinterDriver -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -like "*PrintDog*" } |
                ForEach-Object { $_.Name })
        } catch {}
        $drvNames += $DriverName
        $drvNames = $drvNames | Where-Object { $_ } | Sort-Object -Unique
        foreach ($drvName in $drvNames) {
            if (Get-PrinterDriver -Name $drvName -ErrorAction SilentlyContinue) {
                Write-Host "==> Remove-PrinterDriver $drvName"
                try {
                    Remove-PrinterDriver -Name $drvName -ErrorAction Stop
                } catch {
                    Restart-PrintStackForDriverRemoval
                    Remove-PrinterDriver -Name $drvName -ErrorAction Stop
                }
            }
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

$remainingDrivers = @()
try {
    $remainingDrivers = @(Get-PrinterDriver -ErrorAction SilentlyContinue |
        Where-Object { $_.Name -like "*PrintDog*" } |
        ForEach-Object { $_.Name })
} catch {}
if ($remainingDrivers.Count -gt 0) {
    throw "PrintDog printer drivers remain after uninstall: $($remainingDrivers -join ', ')"
}

# -----------------------------------------------------------------------
# 4. Test cert
# -----------------------------------------------------------------------

if ($KeepTestCert) {
    Write-Host "==> Keeping the test signing cert (-KeepTestCert)"
} else {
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
# 6. Firewall
# -----------------------------------------------------------------------

Get-NetFirewallRule -DisplayName "$FirewallRulePrefix*" -ErrorAction SilentlyContinue |
    Remove-NetFirewallRule -ErrorAction SilentlyContinue
Write-Host "==> Removed firewall rules matching '$FirewallRulePrefix*'"

# -----------------------------------------------------------------------
# 7. PRINTDOG_CONFIG environment variable
# -----------------------------------------------------------------------

if ([Environment]::GetEnvironmentVariable($EnvVarName, "Machine")) {
    [Environment]::SetEnvironmentVariable($EnvVarName, $null, "Machine")
    Write-Host "==> Removed machine environment variable $EnvVarName"
} else {
    Write-Host "==> Machine environment variable $EnvVarName not set, skipping"
}

# -----------------------------------------------------------------------
# 8. Install directory and data
# -----------------------------------------------------------------------

if ($KeepData) {
    Write-Host "==> Keeping install directory and data (-KeepData): $InstallDir"
} else {
    Write-Host "==> Removing install directory and data"
    Remove-PrintDogDir $InstallDir "install directory"
    Remove-PrintDogDir (Join-Path $env:ProgramData "printdog") "ProgramData directory"
}

Write-Host ""
Write-Host "UNINSTALL COMPLETE."
