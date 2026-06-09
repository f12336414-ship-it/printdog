<#
.SYNOPSIS
Clears stale jobs from a PrintDog v4 Windows printer queue.

.DESCRIPTION
First tries Remove-PrintJob for every row on the target queue. If jobs remain
and -HardResetIfNeeded is supplied, stops the Spooler service, removes stale
*.shd/*.spl files from the global Windows spool directory, and starts Spooler
again. The hard reset affects every printer on this machine.
#>
param(
    [string]$PrinterName = "PrintDog V4",
    [switch]$HardResetIfNeeded,
    [string]$LogPath = ""
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

function Write-Log([string]$Message) {
    $line = "{0} {1}" -f (Get-Date -Format o), $Message
    Write-Host $line
    if ($LogPath) {
        $dir = Split-Path -Parent $LogPath
        if ($dir -and -not (Test-Path $dir)) {
            New-Item -ItemType Directory -Force -Path $dir | Out-Null
        }
        $line | Out-File -FilePath $LogPath -Append -Encoding utf8
    }
}

function Assert-Windows {
    if ([System.Environment]::OSVersion.Platform -ne [System.PlatformID]::Win32NT) {
        throw "v4_purge_queue.ps1 only runs on Windows."
    }
}

function Assert-Admin {
    $identity = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = New-Object Security.Principal.WindowsPrincipal($identity)
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) {
        throw "v4_purge_queue.ps1 must run elevated (right-click PowerShell -> Run as Administrator)."
    }
}

function Get-QueueRows {
    try {
        return @(Get-PrintJob -PrinterName $PrinterName -ErrorAction SilentlyContinue)
    } catch {
        return @()
    }
}

function Wait-ServiceStatus([string]$Name, [string]$Status, [int]$TimeoutSeconds = 15) {
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        $svc = Get-Service -Name $Name -ErrorAction Stop
        if ($svc.Status -eq $Status) {
            return $true
        }
        Start-Sleep -Milliseconds 250
    }
    return $false
}

function Remove-QueueRowsSoft([object[]]$Rows) {
    foreach ($row in $Rows) {
        try {
            Remove-PrintJob -PrinterName $PrinterName -ID $row.Id -ErrorAction Stop
            Write-Log "Remove-PrintJob id=$($row.Id) ok"
        } catch {
            Write-Log "Remove-PrintJob id=$($row.Id) failed: $($_.Exception.Message)"
        }
    }
}

function Invoke-HardSpoolerReset {
    Write-Log "Hard reset starting: stop Spooler, wipe PRINTERS\*.shd/*.spl, start Spooler"
    Stop-Service Spooler -Force -ErrorAction Stop
    [void](Wait-ServiceStatus "Spooler" "Stopped" 15)

    $spoolDir = Join-Path $env:WINDIR "System32\spool\PRINTERS"
    if (Test-Path $spoolDir) {
        Get-ChildItem -LiteralPath $spoolDir -Force -ErrorAction SilentlyContinue |
            Where-Object { $_.Extension -in @(".shd", ".spl") } |
            ForEach-Object {
                try {
                    Remove-Item -LiteralPath $_.FullName -Force -ErrorAction Stop
                    Write-Log "Wiped $($_.FullName)"
                } catch {
                    Write-Log "Wipe failed $($_.FullName): $($_.Exception.Message)"
                }
            }
    }

    Start-Service Spooler -ErrorAction Stop
    [void](Wait-ServiceStatus "Spooler" "Running" 15)
    Start-Sleep -Seconds 2
}

Assert-Windows
Assert-Admin

Write-Log "START printer=$PrinterName hard_reset_if_needed=$HardResetIfNeeded"

$before = @(Get-QueueRows)
Write-Log "before_count=$($before.Count)"
if ($before.Count -eq 0) {
    Write-Log "Queue is already empty."
    exit 0
}

$before | Format-List Id, JobStatus, DocumentName, SubmittedTime, Size | Out-String |
    ForEach-Object { if ($_.Trim()) { Write-Log $_.TrimEnd() } }

Remove-QueueRowsSoft $before
Start-Sleep -Seconds 3

$afterSoft = @(Get-QueueRows)
Write-Log "after_soft_count=$($afterSoft.Count)"
if ($afterSoft.Count -eq 0) {
    Write-Log "Queue cleared via Remove-PrintJob."
    exit 0
}

$afterSoft | Format-List Id, JobStatus, DocumentName, SubmittedTime, Size | Out-String |
    ForEach-Object { if ($_.Trim()) { Write-Log $_.TrimEnd() } }

if (-not $HardResetIfNeeded) {
    Write-Log "Queue still has $($afterSoft.Count) job(s). Re-run with -HardResetIfNeeded to wipe stale spool files."
    exit 2
}

Invoke-HardSpoolerReset

$afterHard = @(Get-QueueRows)
Write-Log "after_hard_count=$($afterHard.Count)"
if ($afterHard.Count -eq 0) {
    Write-Log "Queue cleared after hard spooler reset."
    exit 0
}

$afterHard | Format-List Id, JobStatus, DocumentName, SubmittedTime, Size | Out-String |
    ForEach-Object { if ($_.Trim()) { Write-Log $_.TrimEnd() } }
Write-Log "Queue still has $($afterHard.Count) job(s) after hard reset."
exit 2
