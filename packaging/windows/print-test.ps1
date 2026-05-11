param(
    [string]$InstallDir = "C:\printdog",
    [string]$PrinterName = "",
    [int]$TimeoutSeconds = 60
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

function Write-Step([string]$Message) {
    Write-Host ""
    Write-Host "==> $Message"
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

function Get-ConfigInt([string]$Path, [string]$Key, [int]$DefaultValue) {
    if (-not (Test-Path $Path)) {
        return $DefaultValue
    }
    $pattern = "^\s*$([regex]::Escape($Key))\s*=\s*(\d+)"
    $match = Select-String -Path $Path -Pattern $pattern | Select-Object -First 1
    if ($match) {
        return [int]$match.Matches[0].Groups[1].Value
    }
    return $DefaultValue
}

function Resolve-PrintDogPath([string]$PathValue) {
    if ([System.IO.Path]::IsPathRooted($PathValue)) {
        return $PathValue
    }
    return [System.IO.Path]::GetFullPath((Join-Path $InstallDir $PathValue))
}

function Invoke-PrintDogJson([string[]]$CommandArgs) {
    $exe = Join-Path $InstallDir "printdog.exe"
    $config = Join-Path $InstallDir "printdog.toml"
    $output = & $exe --config $config @CommandArgs 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) {
        throw "printdog command failed: $output"
    }
    return $output | ConvertFrom-Json
}

function Get-WindowsPrinterByName([string]$Name) {
    if (Get-Command Get-Printer -ErrorAction SilentlyContinue) {
        return Get-Printer -Name $Name -ErrorAction SilentlyContinue
    }

    try {
        return Get-CimInstance Win32_Printer -ErrorAction Stop | Where-Object { $_.Name -eq $Name } | Select-Object -First 1
    } catch {
        return Get-WmiObject Win32_Printer -ErrorAction SilentlyContinue | Where-Object { $_.Name -eq $Name } | Select-Object -First 1
    }
}

function Get-PrinterObjectValue([object]$Printer, [string]$PropertyName) {
    if ($Printer -and ($Printer.PSObject.Properties.Name -contains $PropertyName)) {
        return $Printer.$PropertyName
    }
    return ""
}

function Print-TestPage([string]$TargetPrinter, [string]$DocumentName) {
    Add-Type -AssemblyName System.Drawing
    $doc = New-Object System.Drawing.Printing.PrintDocument
    $doc.PrinterSettings.PrinterName = $TargetPrinter
    $doc.DocumentName = $DocumentName
    if (-not $doc.PrinterSettings.IsValid) {
        throw "Printer is not valid: $TargetPrinter"
    }

    $handler = [System.Drawing.Printing.PrintPageEventHandler] {
        param($sender, $eventArgs)
        $font = New-Object System.Drawing.Font("Arial", 16)
        $brush = [System.Drawing.Brushes]::Black
        $text = "PrintDog package print test`n" + (Get-Date).ToString("yyyy-MM-dd HH:mm:ss")
        $eventArgs.Graphics.DrawString($text, $font, $brush, 120, 120)
        $eventArgs.HasMorePages = $false
        $font.Dispose()
    }

    $doc.add_PrintPage($handler)
    try {
        $doc.Print()
    } finally {
        $doc.remove_PrintPage($handler)
        $doc.Dispose()
    }
}

$configPath = Join-Path $InstallDir "printdog.toml"
if (-not (Test-Path $configPath)) {
    throw "Config not found: $configPath"
}
if ($PrinterName.Trim().Length -eq 0) {
    $PrinterName = Get-ConfigString $configPath "printer_name" "PrintDog"
}
$port = Get-ConfigInt $configPath "port" 631
$docName = "printdog-package-test-" + (Get-Date -Format "yyyyMMddHHmmss")

Write-Step "Checking health"
$health = Invoke-RestMethod -Uri "http://127.0.0.1:$port/health" -Method Get -TimeoutSec 5
if ($health.status -ne "ok") {
    throw "Unexpected health response."
}
Write-Host "Health ok."

Write-Step "Checking Windows printer"
$printer = Get-WindowsPrinterByName $PrinterName
if (-not $printer) {
    throw "Printer not found: $PrinterName"
}
$driver = Get-PrinterObjectValue $printer "DriverName"
$status = Get-PrinterObjectValue $printer "PrinterStatus"
Write-Host "Printer: $($printer.Name), driver=$driver, status=$status"

Write-Step "Printing test page"
$startTime = Get-Date
Print-TestPage $PrinterName $docName
Write-Host "Submitted document: $docName"

Write-Step "Waiting for completed PrintDog job"
$deadline = (Get-Date).AddSeconds($TimeoutSeconds)
$lastJobs = $null
while ((Get-Date) -lt $deadline) {
    $jobs = Invoke-PrintDogJson @("jobs", "--limit", "20")
    $lastJobs = $jobs
    $candidate = @($jobs.jobs | Where-Object {
        $_.status -eq "completed" -and
        ([DateTime]::Parse($_.created_at) -ge $startTime.AddSeconds(-5))
    } | Sort-Object created_at -Descending | Select-Object -First 1)
    if ($candidate.Count -gt 0) {
        $job = $candidate[0]
        Write-Host "PASS: job completed: $($job.id)"
        if ($job.file_path) {
            $path = Resolve-PrintDogPath $job.file_path
            if (Test-Path $path) {
                $file = Get-Item $path
                Write-Host "Stored file: $($file.FullName) ($($file.Length) bytes)"
            }
        }
        exit 0
    }
    Start-Sleep -Milliseconds 500
}

throw "Timed out waiting for completed job. Recent jobs: $($lastJobs | ConvertTo-Json -Depth 5)"
