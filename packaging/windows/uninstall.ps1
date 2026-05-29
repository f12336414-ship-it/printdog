param(
    [string]$InstallDir = "C:\printdog",
    [string]$PrinterName = "",
    [switch]$KeepData,
    [switch]$KeepTestCert,
    [switch]$SkipPrinter,
    [switch]$SkipFirewall,
    [switch]$NoSelfElevate
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

# sc.exe reports status via exit codes we inspect ourselves; stop PowerShell
# 7.3+ from turning a non-zero native exit into a terminating error.
if (Get-Variable -Name PSNativeCommandUseErrorActionPreference -Scope Global -ErrorAction SilentlyContinue) {
    $PSNativeCommandUseErrorActionPreference = $false
}

$ServiceName = "PrintDog"
$LegacyTaskName = "PrintDog"
$FirewallRulePrefix = "PrintDog IPP"
$V4PrinterName = "PrintDog V4"
$V4PortName = "PRINTDOGV4PORT"
$V4DriverName = "PrintDog Virtual Printer"
$TestCertSubject = "CN=PrintDog Test Signing Cert"
$EnvVarName = "PRINTDOG_CONFIG"
$PackageRoot = Split-Path -Parent $PSCommandPath
$TranscriptStarted = $false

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
    $args = New-Object System.Collections.Generic.List[string]
    $args.Add("-NoProfile")
    $args.Add("-ExecutionPolicy")
    $args.Add("Bypass")
    $args.Add("-File")
    $args.Add($PSCommandPath)
    foreach ($entry in $MyInvocation.BoundParameters.GetEnumerator()) {
        if ($entry.Key -eq "NoSelfElevate") {
            continue
        }
        if ($entry.Value -is [System.Management.Automation.SwitchParameter]) {
            if ($entry.Value.IsPresent) {
                $args.Add("-$($entry.Key)")
            }
            continue
        }
        $args.Add("-$($entry.Key)")
        $args.Add([string]$entry.Value)
    }
    $args.Add("-NoSelfElevate")

    try {
        $proc = Start-Process -FilePath "powershell.exe" -ArgumentList $args.ToArray() -Verb RunAs -Wait -PassThru
        exit $proc.ExitCode
    } catch {
        Write-Error "Elevation was cancelled or failed: $($_.Exception.Message)"
        exit 1
    }
}

function Write-Step([string]$Message) {
    Write-Host ""
    Write-Host "==> $Message"
}

function Start-UninstallLog {
    $logDir = Join-Path $PackageRoot "logs"
    New-Item -ItemType Directory -Force -Path $logDir | Out-Null
    $logPath = Join-Path $logDir ("uninstall-" + (Get-Date -Format "yyyyMMdd-HHmmss") + ".log")
    Start-Transcript -Path $logPath -Force | Out-Null
    $script:TranscriptStarted = $true
    Write-Host "Log: $logPath"
}

function Get-ConfigString([string]$Path, [string]$Key, [string]$DefaultValue) {
    if (-not (Test-Path $Path)) {
        return $DefaultValue
    }
    $pattern = "^\s*$([regex]::Escape($Key))\s*=\s*`"([^`"]*)`""
    $match = Select-String -Path $Path -Pattern $pattern | Select-Object -First 1
    if ($match) {
        return $match.Matches[0].Groups[1].Value
    }
    return $DefaultValue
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

function Remove-PrinterPortIfUnused([string]$PortName) {
    if ([string]::IsNullOrWhiteSpace($PortName)) {
        return
    }
    if (-not (Get-Command Get-Printer -ErrorAction SilentlyContinue) -or
        -not (Get-Command Remove-PrinterPort -ErrorAction SilentlyContinue)) {
        return
    }

    $port = Get-PrinterPort -Name $PortName -ErrorAction SilentlyContinue
    if (-not $port) {
        return
    }

    $users = @(Get-Printer -ErrorAction SilentlyContinue | Where-Object { $_.PortName -eq $PortName })
    if ($users.Count -eq 0) {
        try {
            Remove-PrinterPort -Name $PortName -ErrorAction Stop
            Start-Sleep -Seconds 1
        } catch {
            Write-Host "Could not remove printer port '$PortName': $($_.Exception.Message)"
            return
        }

        if (Get-PrinterPort -Name $PortName -ErrorAction SilentlyContinue) {
            Write-Host "Printer port remains after removal attempt: $PortName"
        } else {
            Write-Host "Removed printer port: $PortName"
        }
    }
}

function Restart-PrintStackForDriverRemoval {
    Write-Host "Restarting print stack to release printdog_filter.dll"
    try { Stop-Service -Name PrintFilterPipelineSvc -Force -ErrorAction SilentlyContinue } catch {}
    try {
        Restart-Service -Name Spooler -Force -ErrorAction Stop
    } catch {
        Write-Host "Could not restart Spooler: $($_.Exception.Message)"
        try { Start-Service -Name Spooler -ErrorAction Stop } catch {}
    }
    try {
        $svc = Get-Service -Name Spooler -ErrorAction Stop
        if ($svc.Status -ne "Running") {
            Start-Service -Name Spooler -ErrorAction Stop
            $svc.WaitForStatus("Running", [TimeSpan]::FromSeconds(20))
        }
    } catch {
        Write-Host "Spooler is not confirmed running: $($_.Exception.Message)"
    }
    Start-Sleep -Seconds 2
}

function Get-PrintDogPrinters {
    if (-not (Get-Command Get-Printer -ErrorAction SilentlyContinue)) {
        return @()
    }

    $printers = @()
    try {
        $printers += @(Get-Printer -ErrorAction SilentlyContinue |
            Where-Object { $_.DriverName -like "*PrintDog*" -or $_.Name -like "*PrintDog*" })
    } catch {}

    foreach ($name in @($PrinterName, $V4PrinterName, "PrintDog") | Select-Object -Unique) {
        if ([string]::IsNullOrWhiteSpace($name)) {
            continue
        }
        $hit = Get-Printer -Name $name -ErrorAction SilentlyContinue
        if ($hit) {
            $printers += $hit
        }
    }

    return $printers | Where-Object { $_ } | Sort-Object Name -Unique
}

function Clear-PrinterJobs([string]$Name) {
    if (-not (Get-Command Get-PrintJob -ErrorAction SilentlyContinue) -or
        -not (Get-Command Remove-PrintJob -ErrorAction SilentlyContinue)) {
        return
    }

    try {
        $jobs = @(Get-PrintJob -PrinterName $Name -ErrorAction SilentlyContinue)
    } catch {
        return
    }
    foreach ($job in $jobs) {
        try { Remove-PrintJob -InputObject $job -ErrorAction Stop } catch {}
    }
}

function Remove-PrintDogPrinter($Printer) {
    if (-not $Printer) {
        return $null
    }

    $name = $Printer.Name
    $portName = $Printer.PortName
    Write-Host "Removing printer: $name (driver=$($Printer.DriverName), port=$portName)"

    Clear-PrinterJobs $name
    try {
        Remove-Printer -Name $name -ErrorAction Stop
    } catch {
        Write-Host "Remove-Printer failed for '$name': $($_.Exception.Message); restarting Spooler and retrying once."
        try { Restart-Service Spooler -Force -ErrorAction Stop } catch {}
        Start-Sleep -Seconds 2
        Clear-PrinterJobs $name
        try {
            Remove-Printer -Name $name -ErrorAction Stop
        } catch {
            throw "Remove-Printer still failed for '$name': $($_.Exception.Message). Close applications using this printer and rerun UNINSTALL.cmd; do not delete C:\printdog manually."
        }
    }

    if (Get-Printer -Name $name -ErrorAction SilentlyContinue) {
        throw "Printer remains after removal attempt: $name"
    } else {
        Write-Host "Removed printer: $name"
    }
    return $portName
}

function Remove-PrintDogService([string]$ExePath) {
    if (-not (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue)) {
        Write-Host "Service not installed: $ServiceName"
        return
    }

    # Prefer the bundled binary: `service uninstall` stops then deletes the
    # service and exits 0 even when it was already gone.
    if (Test-Path $ExePath) {
        try {
            & $ExePath service uninstall
            if ($LASTEXITCODE -eq 0) {
                Write-Host "Removed service: $ServiceName"
                return
            }
            Write-Host "printdog.exe service uninstall exited $LASTEXITCODE; falling back to sc.exe"
        } catch {
            Write-Host "printdog.exe service uninstall failed: $($_.Exception.Message); falling back to sc.exe"
        }
    }

    try { & sc.exe stop $ServiceName | Out-Null } catch {}
    Start-Sleep -Seconds 1
    try { & sc.exe delete $ServiceName | Out-Null } catch {}

    if (Get-Service -Name $ServiceName -ErrorAction SilentlyContinue) {
        Write-Host "Service still present after removal attempt: $ServiceName"
    } else {
        Write-Host "Removed service: $ServiceName"
    }
}

function Remove-LegacyScheduledTask {
    $task = Get-ScheduledTask -TaskName $LegacyTaskName -ErrorAction SilentlyContinue
    if ($task) {
        Stop-ScheduledTask -TaskName $LegacyTaskName -ErrorAction SilentlyContinue
        Unregister-ScheduledTask -TaskName $LegacyTaskName -Confirm:$false
        Write-Host "Removed legacy scheduled task: $LegacyTaskName"
    } else {
        Write-Host "Legacy scheduled task not found: $LegacyTaskName"
    }
}

function Get-PrintDogDriverPackages {
    $drivers = & pnputil.exe /enum-drivers 2>&1
    $current = @{
        Published = $null
        Original = $null
    }
    $driverEntries = New-Object System.Collections.ArrayList

    foreach ($line in $drivers) {
        $trimmed = "$line".Trim()
        if (-not $trimmed) {
            if ($current.Published -or $current.Original) {
                $driverEntries.Add([object]$current) | Out-Null
            }
            $current = @{
                Published = $null
                Original = $null
            }
            continue
        }

        if ($trimmed -match '^[^:]+:\s*(.+)$') {
            $value = $Matches[1].Trim()
            if ($value -match '^oem\d+\.inf$') {
                $current["Published"] = $value
            } elseif ($value.ToLower() -eq "printdog.inf") {
                $current["Original"] = $value
            }
        }
    }

    if ($current.Published -or $current.Original) {
        $driverEntries.Add([object]$current) | Out-Null
    }

    return $driverEntries | Where-Object {
        $_.Original -and $_.Original.Trim().ToLower() -eq "printdog.inf"
    }
}

function Get-PrintDogPrinterDriverNames {
    $driverNames = @($V4DriverName)
    if (Get-Command Get-PrinterDriver -ErrorAction SilentlyContinue) {
        try {
            $driverNames += @(Get-PrinterDriver -ErrorAction SilentlyContinue |
                Where-Object { $_.Name -like "*PrintDog*" } |
                ForEach-Object { $_.Name })
        } catch {}
    }
    return $driverNames | Where-Object { $_ } | Sort-Object -Unique
}

function Remove-PrintDogDriverPackages {
    $packages = @(Get-PrintDogDriverPackages)
    if ($packages.Count -eq 0) {
        Write-Host "No PrintDog.inf driver packages found via pnputil."
        return
    }

    foreach ($pkg in $packages) {
        foreach ($driverName in @(Get-PrintDogPrinterDriverNames)) {
            if ((Get-Command Get-PrinterDriver -ErrorAction SilentlyContinue) -and
                (Get-PrinterDriver -Name $driverName -ErrorAction SilentlyContinue)) {
                Write-Host "Removing printer driver: $driverName"
                try {
                    Remove-PrinterDriver -Name $driverName -ErrorAction Stop
                } catch {
                    Restart-PrintStackForDriverRemoval
                    Remove-PrinterDriver -Name $driverName -ErrorAction Stop
                }
            }
        }

        Write-Host "Removing driver package: $($pkg.Published)"
        & pnputil.exe /delete-driver $pkg.Published /uninstall /force | Out-Host
        if ($LASTEXITCODE -ne 0) {
            throw "pnputil /delete-driver $($pkg.Published) failed with exit code $LASTEXITCODE"
        }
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
}

function Remove-TestSigningCert {
    if ($KeepTestCert) {
        Write-Host "Keeping test signing cert (-KeepTestCert)."
        return
    }

    foreach ($path in @(
        "Cert:\CurrentUser\My",
        "Cert:\LocalMachine\TrustedPublisher",
        "Cert:\LocalMachine\Root"
    )) {
        if (-not (Test-Path $path)) {
            continue
        }

        $certs = @(Get-ChildItem $path -ErrorAction SilentlyContinue |
            Where-Object Subject -eq $TestCertSubject)
        if ($certs.Count -eq 0) {
            continue
        }

        foreach ($cert in $certs) {
            Write-Host "Removing cert $($cert.Thumbprint) from $path"
            Remove-Item -Path $cert.PSPath -Force
        }
    }
}

function Remove-PrintDogDir([string]$Path, [string]$Label) {
    if (-not (Test-Path $Path)) {
        Write-Host "${Label} not found: $Path"
        return
    }
    $full = Assert-SafeInstallDir $Path
    Remove-Item -LiteralPath $full -Recurse -Force
    Write-Host "Removed ${Label}: $full"
}

Restart-ElevatedIfNeeded

try {
    Start-UninstallLog
    if (-not (Test-IsAdmin)) {
        throw "Administrator privileges are required."
    }

    $configPath = Join-Path $InstallDir "printdog.toml"
    if ($PrinterName.Trim().Length -eq 0) {
        $PrinterName = Get-ConfigString $configPath "printer_name" "PrintDog"
    }
    $installExe = Join-Path $InstallDir "printdog.exe"

    Write-Step "Removing Windows service"
    Remove-PrintDogService $installExe
    Restart-PrintStackForDriverRemoval

    Write-Step "Removing legacy scheduled task"
    Remove-LegacyScheduledTask

    Write-Step "Stopping leftover printdog processes"
    Get-CimInstance Win32_Process -Filter "name='printdog.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.ExecutablePath -eq $installExe } |
        ForEach-Object {
            Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
            Write-Host "Stopped printdog.exe pid=$($_.ProcessId)"
        }

    if (-not $SkipPrinter) {
        Write-Step "Removing Windows printers"
        $portsToPrune = New-Object System.Collections.Generic.List[string]
        $printers = @(Get-PrintDogPrinters)
        if ($printers.Count -eq 0) {
            Write-Host "No PrintDog printers found."
        }
    foreach ($printer in $printers) {
        $portName = Remove-PrintDogPrinter $printer
            if ($portName -and -not $portsToPrune.Contains($portName)) {
                $portsToPrune.Add($portName) | Out-Null
            }
        }
        if (-not $portsToPrune.Contains($V4PortName)) {
            $portsToPrune.Add($V4PortName) | Out-Null
        }
        foreach ($portName in $portsToPrune) {
            Remove-PrinterPortIfUnused $portName
        }

        # Only assert "no printers remain" when we actually tried to remove
        # them. Under -SkipPrinter the caller is deliberately keeping the
        # printers, so finding them here is expected, not a failure.
        $remainingPrinters = @(Get-PrintDogPrinters)
        if ($remainingPrinters.Count -gt 0) {
            $names = ($remainingPrinters | ForEach-Object { "$($_.Name) (driver=$($_.DriverName))" }) -join ", "
            throw "PrintDog-backed printers remain after removal: $names"
        }
    }

    Write-Step "Removing v4 driver packages"
    Remove-PrintDogDriverPackages

    if (-not $SkipFirewall) {
        Write-Step "Removing firewall rules"
        Get-NetFirewallRule -DisplayName "$FirewallRulePrefix*" -ErrorAction SilentlyContinue |
            Remove-NetFirewallRule -ErrorAction SilentlyContinue
        Write-Host "Removed firewall rules matching '$FirewallRulePrefix*'"
    }

    Write-Step "Removing test signing cert"
    Remove-TestSigningCert

    Write-Step "Removing PRINTDOG_CONFIG environment variable"
    if ([Environment]::GetEnvironmentVariable($EnvVarName, "Machine")) {
        [Environment]::SetEnvironmentVariable($EnvVarName, $null, "Machine")
        Write-Host "Removed machine environment variable: $EnvVarName"
    } else {
        Write-Host "Machine environment variable not set: $EnvVarName"
    }

    if ($KeepData) {
        Write-Step "Keeping data"
        Write-Host "Install directory and data were kept under: $InstallDir"
        Write-Host "Re-run without -KeepData to remove all data."
    } else {
        Write-Step "Removing install directory and data"
        Remove-PrintDogDir $InstallDir "install directory"
        Remove-PrintDogDir (Join-Path $env:ProgramData "printdog") "ProgramData directory"
    }

    Write-Step "Uninstall complete"
    exit 0
} catch {
    Write-Host ""
    Write-Host "UNINSTALL FAILED: $($_.Exception.Message)" -ForegroundColor Red
    exit 1
} finally {
    if ($TranscriptStarted) {
        Stop-Transcript | Out-Null
    }
}
