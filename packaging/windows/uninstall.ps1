param(
    [string]$InstallDir = "C:\printdog",
    [string]$PrinterName = "",
    [switch]$RemoveData,
    [switch]$SkipPrinter,
    [switch]$SkipFirewall,
    [switch]$NoSelfElevate
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$TaskName = "PrintDog"
$FirewallRulePrefix = "PrintDog IPP"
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
        throw "RemoveData is allowed only for a directory named 'printdog'. Refusing: $full"
    }
    return $full
}

function Remove-InternetPrinterPortIfUnused([string]$PortName) {
    if (-not $PortName.StartsWith("http://", [System.StringComparison]::OrdinalIgnoreCase)) {
        return
    }
    if (-not (Get-Command Get-Printer -ErrorAction SilentlyContinue) -or
        -not (Get-Command Remove-PrinterPort -ErrorAction SilentlyContinue)) {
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

    Write-Step "Stopping scheduled task"
    $task = Get-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
    if ($task) {
        Stop-ScheduledTask -TaskName $TaskName -ErrorAction SilentlyContinue
        Unregister-ScheduledTask -TaskName $TaskName -Confirm:$false
        Write-Host "Removed scheduled task: $TaskName"
    } else {
        Write-Host "Scheduled task not found: $TaskName"
    }

    Write-Step "Stopping running printdog processes"
    $installExe = Join-Path $InstallDir "printdog.exe"
    Get-CimInstance Win32_Process -Filter "name='printdog.exe'" -ErrorAction SilentlyContinue |
        Where-Object { $_.ExecutablePath -eq $installExe } |
        ForEach-Object {
            Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue
            Write-Host "Stopped printdog.exe pid=$($_.ProcessId)"
        }

    if (-not $SkipPrinter) {
        Write-Step "Removing Windows printer"
        $printer = Get-Printer -Name $PrinterName -ErrorAction SilentlyContinue
        if ($printer) {
            $portName = $printer.PortName
            try {
                Remove-Printer -Name $PrinterName -ErrorAction Stop
            } catch {
                Write-Host "Remove-Printer returned an error, verifying final state: $($_.Exception.Message)"
                Start-Sleep -Seconds 2
                if (Get-Printer -Name $PrinterName -ErrorAction SilentlyContinue) {
                    throw
                }
            }
            Write-Host "Removed printer: $PrinterName"
            Remove-InternetPrinterPortIfUnused $portName
        } else {
            Write-Host "Printer not found: $PrinterName"
        }
    }

    if (-not $SkipFirewall) {
        Write-Step "Removing firewall rules"
        Get-NetFirewallRule -DisplayName "$FirewallRulePrefix*" -ErrorAction SilentlyContinue |
            Remove-NetFirewallRule -ErrorAction SilentlyContinue
        Write-Host "Removed firewall rules matching '$FirewallRulePrefix*'"
    }

    if ($RemoveData) {
        Write-Step "Removing install directory and data"
        $fullInstallDir = Assert-SafeInstallDir $InstallDir
        if (Test-Path $fullInstallDir) {
            Remove-Item -LiteralPath $fullInstallDir -Recurse -Force
            Write-Host "Removed: $fullInstallDir"
        }
    } else {
        Write-Step "Keeping data"
        Write-Host "Data and config were kept under: $InstallDir"
        Write-Host "Use -RemoveData to remove the install directory."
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
