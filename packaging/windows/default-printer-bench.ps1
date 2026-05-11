param(
    [string]$InstallDir = "C:\printdog",
    [string]$PrinterName = "",
    [string]$OutputCsv = "",
    [string]$FixtureDir = "",
    [int]$TimeoutSeconds = 90,
    [switch]$SkipGeneratedFixtures,
    [string[]]$InputPath = @()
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

function Invoke-PrintDogJson([string[]]$CommandArgs) {
    $exe = Join-Path $InstallDir "printdog.exe"
    $config = Join-Path $InstallDir "printdog.toml"
    $output = & $exe --config $config @CommandArgs 2>&1 | Out-String
    if ($LASTEXITCODE -ne 0) {
        throw "printdog command failed: $output"
    }
    return $output | ConvertFrom-Json
}

function Get-DefaultPrinterName {
    $printer = Get-CimInstance Win32_Printer | Where-Object { $_.Default } | Select-Object -First 1
    if ($printer) {
        return $printer.Name
    }
    return ""
}

function Set-DefaultPrinterName([string]$Name) {
    $printer = Get-CimInstance Win32_Printer | Where-Object { $_.Name -eq $Name } | Select-Object -First 1
    if (-not $printer) {
        throw "Printer not found: $Name"
    }
    $result = Invoke-CimMethod -InputObject $printer -MethodName SetDefaultPrinter
    if ($result.ReturnValue -ne 0) {
        throw "SetDefaultPrinter failed for '$Name' with code $($result.ReturnValue)"
    }
}

function Get-JobIdSet {
    $set = New-Object 'System.Collections.Generic.HashSet[string]'
    try {
        $jobs = Invoke-PrintDogJson @("jobs", "--limit", "200")
        foreach ($job in @($jobs.jobs)) {
            [void]$set.Add([string]$job.id)
        }
    } catch {
    }
    return $set
}

function Convert-ToDate([object]$Value) {
    if ($null -eq $Value -or "$Value".Trim().Length -eq 0) {
        return $null
    }
    return [DateTime]::Parse("$Value").ToUniversalTime()
}

function Get-PrintDogInternalMs([object]$Job) {
    $created = Convert-ToDate $Job.created_at
    $completed = Convert-ToDate $Job.completed_at
    if ($created -and $completed) {
        return [int][Math]::Round(($completed - $created).TotalMilliseconds)
    }
    return $null
}

function Wait-NewPrintDogJob([System.Collections.Generic.HashSet[string]]$BeforeIds, [DateTime]$StartedAt, [int]$Timeout) {
    $deadline = (Get-Date).AddSeconds($Timeout)
    $lastJobs = $null
    while ((Get-Date) -lt $deadline) {
        $jobs = Invoke-PrintDogJson @("jobs", "--limit", "200")
        $lastJobs = $jobs
        $candidate = @($jobs.jobs | Where-Object {
            (-not $BeforeIds.Contains([string]$_.id)) -and
            ([DateTime]::Parse($_.created_at) -ge $StartedAt.AddSeconds(-5)) -and
            ($_.status -in @("completed", "failed", "canceled", "needs_attention"))
        } | Sort-Object created_at -Descending | Select-Object -First 1)

        if ($candidate.Count -gt 0) {
            return $candidate[0]
        }
        Start-Sleep -Milliseconds 250
    }

    throw "Timed out waiting for a new PrintDog job. Recent jobs: $($lastJobs | ConvertTo-Json -Depth 5)"
}

function New-Fixtures([string]$Dir) {
    New-Item -ItemType Directory -Force -Path $Dir | Out-Null
    $fixtures = New-Object System.Collections.Generic.List[object]

    $txt = Join-Path $Dir "printdog-bench.txt"
    [System.IO.File]::WriteAllText($txt, "PrintDog default printer bench`r`n$(Get-Date -Format o)`r`n", [System.Text.Encoding]::UTF8)
    $fixtures.Add([pscustomobject]@{ Name = "txt-shell-print"; Path = $txt; Method = "shell-print" }) | Out-Null

    $rtf = Join-Path $Dir "printdog-bench.rtf"
    [System.IO.File]::WriteAllText($rtf, "{\rtf1\ansi PrintDog default printer bench\par " + (Get-Date -Format o) + "\par}", [System.Text.Encoding]::ASCII)
    $fixtures.Add([pscustomobject]@{ Name = "rtf-write"; Path = $rtf; Method = "write-p" }) | Out-Null

    Add-Type -AssemblyName System.Drawing
    foreach ($kind in @("png", "jpg", "bmp")) {
        $path = Join-Path $Dir "printdog-bench.$kind"
        $bitmap = New-Object System.Drawing.Bitmap 640, 360
        $graphics = [System.Drawing.Graphics]::FromImage($bitmap)
        $font = $null
        try {
            $graphics.Clear([System.Drawing.Color]::White)
            $font = New-Object System.Drawing.Font("Arial", 24)
            $brush = [System.Drawing.Brushes]::Black
            $graphics.DrawString("PrintDog bench $kind", $font, $brush, 48, 96)
            $graphics.DrawString((Get-Date -Format o), $font, $brush, 48, 150)
            $format = switch ($kind) {
                "png" { [System.Drawing.Imaging.ImageFormat]::Png }
                "jpg" { [System.Drawing.Imaging.ImageFormat]::Jpeg }
                default { [System.Drawing.Imaging.ImageFormat]::Bmp }
            }
            $bitmap.Save($path, $format)
        } finally {
            if ($font) { $font.Dispose() }
            $graphics.Dispose()
            $bitmap.Dispose()
        }
        $fixtures.Add([pscustomobject]@{ Name = "$kind-mspaint"; Path = $path; Method = "mspaint-p" }) | Out-Null
    }

    return $fixtures
}

function Get-MethodForPath([string]$Path) {
    $extension = [System.IO.Path]::GetExtension($Path).ToLowerInvariant()
    switch ($extension) {
        ".png" { return "mspaint-p" }
        ".jpg" { return "mspaint-p" }
        ".jpeg" { return "mspaint-p" }
        ".bmp" { return "mspaint-p" }
        ".rtf" { return "write-p" }
        default { return "shell-print" }
    }
}

function Invoke-BenchPrint([object]$Case) {
    $started = Get-Date
    $beforeIds = Get-JobIdSet
    $invokeWatch = [System.Diagnostics.Stopwatch]::StartNew()

    switch ($Case.Method) {
        "mspaint-p" {
            $proc = Start-Process -FilePath "mspaint.exe" -ArgumentList @("/p", $Case.Path) -PassThru -WindowStyle Hidden
            $proc.WaitForExit([Math]::Min($TimeoutSeconds, 30) * 1000) | Out-Null
        }
        "write-p" {
            $proc = Start-Process -FilePath "write.exe" -ArgumentList @("/p", $Case.Path) -PassThru -WindowStyle Hidden
            $proc.WaitForExit([Math]::Min($TimeoutSeconds, 30) * 1000) | Out-Null
        }
        default {
            $proc = Start-Process -FilePath $Case.Path -Verb Print -PassThru
            $proc.WaitForExit([Math]::Min($TimeoutSeconds, 30) * 1000) | Out-Null
        }
    }

    $invokeWatch.Stop()
    $waitWatch = [System.Diagnostics.Stopwatch]::StartNew()
    $job = Wait-NewPrintDogJob $beforeIds $started $TimeoutSeconds
    $waitWatch.Stop()

    return [pscustomobject]@{
        timestamp_utc = (Get-Date).ToUniversalTime().ToString("o")
        case_name = $Case.Name
        source_path = $Case.Path
        method = $Case.Method
        status = $job.status
        job_id = $job.id
        invoke_ms = [int][Math]::Round($invokeWatch.Elapsed.TotalMilliseconds)
        wait_for_job_ms = [int][Math]::Round($waitWatch.Elapsed.TotalMilliseconds)
        total_ms = [int][Math]::Round(((Get-Date) - $started).TotalMilliseconds)
        printdog_internal_ms = Get-PrintDogInternalMs $job
        size_bytes = $job.size_bytes
        content_type = $job.content_type
        error = ""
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
if ($OutputCsv.Trim().Length -eq 0) {
    $OutputCsv = Join-Path $InstallDir ("default-printer-bench-" + (Get-Date -Format "yyyyMMdd-HHmmss") + ".csv")
}
if ($FixtureDir.Trim().Length -eq 0) {
    $FixtureDir = Join-Path $env:TEMP ("printdog-default-printer-bench-" + (Get-Date -Format "yyyyMMdd-HHmmss"))
}

Write-Step "Checking PrintDog health"
$health = Invoke-RestMethod -Uri "http://127.0.0.1:$port/health" -Method Get -TimeoutSec 5
if ($health.status -ne "ok") {
    throw "Unexpected health response."
}

$cases = New-Object System.Collections.Generic.List[object]
if (-not $SkipGeneratedFixtures) {
    foreach ($case in New-Fixtures $FixtureDir) {
        $cases.Add($case) | Out-Null
    }
}
foreach ($path in $InputPath) {
    $resolved = (Resolve-Path -LiteralPath $path).Path
    $name = [System.IO.Path]::GetFileNameWithoutExtension($resolved) + "-custom"
    $cases.Add([pscustomobject]@{ Name = $name; Path = $resolved; Method = Get-MethodForPath $resolved }) | Out-Null
}
if ($cases.Count -eq 0) {
    throw "No bench cases. Provide -InputPath or omit -SkipGeneratedFixtures."
}

$originalDefaultPrinter = Get-DefaultPrinterName
if ($originalDefaultPrinter.Trim().Length -eq 0) {
    throw "No default printer is currently configured; refusing to run because restore would be unsafe."
}

Write-Step "Switching default printer"
Write-Host "Original default printer: $originalDefaultPrinter"
Write-Host "Bench target printer: $PrinterName"
Set-DefaultPrinterName $PrinterName

$results = New-Object System.Collections.Generic.List[object]
try {
    foreach ($case in $cases) {
        Write-Step "Benchmarking $($case.Name)"
        try {
            $result = Invoke-BenchPrint $case
            $results.Add($result) | Out-Null
            Write-Host ("{0}: status={1}, total_ms={2}, printdog_internal_ms={3}" -f $result.case_name, $result.status, $result.total_ms, $result.printdog_internal_ms)
        } catch {
            $result = [pscustomobject]@{
                timestamp_utc = (Get-Date).ToUniversalTime().ToString("o")
                case_name = $case.Name
                source_path = $case.Path
                method = $case.Method
                status = "error"
                job_id = ""
                invoke_ms = 0
                wait_for_job_ms = 0
                total_ms = 0
                printdog_internal_ms = $null
                size_bytes = 0
                content_type = ""
                error = $_.Exception.Message
            }
            $results.Add($result) | Out-Null
            Write-Warning "$($case.Name) failed: $($_.Exception.Message)"
        }
    }
} finally {
    Write-Step "Restoring default printer"
    Set-DefaultPrinterName $originalDefaultPrinter
    Write-Host "Restored default printer: $originalDefaultPrinter"
}

$outDir = Split-Path $OutputCsv -Parent
if ($outDir -and -not (Test-Path $outDir)) {
    New-Item -ItemType Directory -Force -Path $outDir | Out-Null
}
$results | Export-Csv -LiteralPath $OutputCsv -NoTypeInformation -Encoding UTF8

Write-Step "Benchmark complete"
Write-Host "CSV: $OutputCsv"
if ($results.Count -gt 0) {
    $results | Sort-Object total_ms -Descending | Format-Table case_name, status, total_ms, printdog_internal_ms, method -AutoSize
}
