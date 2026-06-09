<#
.SYNOPSIS
Continuously print generated TXT files to a selected PDF/virtual printer.

.DESCRIPTION
Creates one TXT input file per attempt, prints it to the configured printer,
optionally waits for Microsoft-Windows-PrintService/Operational to report
Printed or Deleted, retries failures, and stores every exception locally.

Use Ctrl+C to stop an infinite run.

.EXAMPLE
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\continuous_txt_print_to_pdf.ps1 `
  -PrinterName "PDFCreator01" `
  -Text "hello from stress test" `
  -Iterations 100 `
  -VerifyPrintService

.EXAMPLE
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\continuous_txt_print_to_pdf.ps1 `
  -PrinterName "PDFCreator01" `
  -TextFile C:\temp\payload.txt `
  -Engine Notepad `
  -Iterations 0 `
  -VerifyPrintService
#>
param(
    [string]$PrinterName = "PDFCreator01",
    [string]$Text = "",
    [string]$TextFile = "",
    [string]$OutDir = "",
    [ValidateSet("DotNet", "Notepad")]
    [string]$Engine = "DotNet",
    [int]$Iterations = 0,
    [int]$Parallelism = 1,
    [int]$IntervalMs = 0,
    [int]$MaxRetries = 3,
    [int]$RetryDelayMs = 1000,
    [int]$PrintServiceTimeoutSeconds = 60,
    [int]$NotepadTimeoutSeconds = 20,
    [string]$PdfOutDir = "",
    [switch]$DeletePrintedPdf,
    [int]$PdfWaitTimeoutSeconds = 60,
    [int]$PdfStableMilliseconds = 1500,
    [int]$PdfPollMilliseconds = 250,
    [switch]$VerifyPrintService,
    [switch]$DryRun
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

if ($Parallelism -lt 1) {
    throw "Parallelism must be at least 1."
}
if ($PdfWaitTimeoutSeconds -lt 1) {
    throw "PdfWaitTimeoutSeconds must be at least 1."
}
if ($PdfStableMilliseconds -lt 100) {
    throw "PdfStableMilliseconds must be at least 100."
}
if ($PdfPollMilliseconds -lt 50) {
    throw "PdfPollMilliseconds must be at least 50."
}
if ($DeletePrintedPdf -and [string]::IsNullOrWhiteSpace($PdfOutDir)) {
    throw "PdfOutDir is required when DeletePrintedPdf is enabled."
}

function New-DefaultOutDir {
    $stamp = Get-Date -Format "yyyyMMdd-HHmmss"
    $root = if ($PSScriptRoot) {
        $repo = [System.IO.Path]::GetFullPath((Join-Path $PSScriptRoot ".."))
        Join-Path $repo "target\continuous-txt-print-to-pdf"
    } else {
        Join-Path (Get-Location).Path "continuous-txt-print-to-pdf"
    }
    Join-Path $root $stamp
}

if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $OutDir = New-DefaultOutDir
}
$OutDir = [System.IO.Path]::GetFullPath($OutDir)
if (-not [string]::IsNullOrWhiteSpace($PdfOutDir)) {
    $PdfOutDir = [System.IO.Path]::GetFullPath($PdfOutDir)
    if (-not (Test-Path -LiteralPath $PdfOutDir -PathType Container)) {
        throw "PdfOutDir not found: $PdfOutDir"
    }
}
$InputDir = Join-Path $OutDir "inputs"
$ErrorDir = Join-Path $OutDir "errors"
$RunLogPath = Join-Path $OutDir "run.log"
$ErrorJsonlPath = Join-Path $OutDir "errors.jsonl"
$PrintResultJsonlPath = Join-Path $OutDir "print-results.jsonl"
$SummaryCsvPath = Join-Path $OutDir "summary.csv"

try {
    New-Item -ItemType Directory -Force -Path $InputDir, $ErrorDir -ErrorAction Stop | Out-Null
} catch {
    $requestedOutDir = $OutDir
    $fallbackStamp = Get-Date -Format "yyyyMMdd-HHmmss"
    $OutDir = [System.IO.Path]::GetFullPath((Join-Path ([System.IO.Path]::GetTempPath()) "continuous-txt-print-to-pdf\$fallbackStamp"))
    $InputDir = Join-Path $OutDir "inputs"
    $ErrorDir = Join-Path $OutDir "errors"
    $RunLogPath = Join-Path $OutDir "run.log"
    $ErrorJsonlPath = Join-Path $OutDir "errors.jsonl"
    $PrintResultJsonlPath = Join-Path $OutDir "print-results.jsonl"
    $SummaryCsvPath = Join-Path $OutDir "summary.csv"
    New-Item -ItemType Directory -Force -Path $InputDir, $ErrorDir -ErrorAction Stop | Out-Null
    Write-Warning "Could not create output directory '$requestedOutDir'. Using '$OutDir'. Original error: $($_.Exception.Message)"
}

$script:HandledPdfPaths = @{}

function Write-LogWriteWarning([string]$Target, [object]$CaughtError) {
    try {
        Write-Warning ("Could not write {0}: {1}" -f $Target, $CaughtError.Exception.Message)
    } catch {
    }
}

function Write-RunLog([string]$Message) {
    $line = "{0} {1}" -f (Get-Date -Format o), $Message
    try {
        Add-Content -Path $RunLogPath -Encoding UTF8 -Value $line -ErrorAction Stop
    } catch {
        Write-LogWriteWarning $RunLogPath $_
    }
    try {
        Write-Host $line
    } catch {
    }
}

function ConvertTo-JsonLine([object]$Value) {
    $Value | ConvertTo-Json -Depth 8 -Compress
}

function Write-ErrorRecord([hashtable]$Record) {
    try {
        $json = ConvertTo-JsonLine ([pscustomobject]$Record)
        Add-Content -Path $ErrorJsonlPath -Encoding UTF8 -Value $json -ErrorAction Stop
    } catch {
        Write-LogWriteWarning $ErrorJsonlPath $_
    }

    try {
        $name = "{0}_iter-{1}_attempt-{2}.txt" -f (
            Get-Date -Format "yyyyMMdd-HHmmssfff"
        ), $Record["iteration"], $Record["attempt"]
        $path = Join-Path $ErrorDir $name
        $Record.GetEnumerator() |
            Sort-Object Name |
            ForEach-Object { "{0}: {1}" -f $_.Name, $_.Value } |
            Set-Content -Path $path -Encoding UTF8 -ErrorAction Stop
    } catch {
        Write-LogWriteWarning $ErrorDir $_
    }
}

function Write-PrintResultRecord([hashtable]$Record) {
    try {
        $json = ConvertTo-JsonLine ([pscustomobject]$Record)
        Add-Content -Path $PrintResultJsonlPath -Encoding UTF8 -Value $json -ErrorAction Stop
    } catch {
        Write-LogWriteWarning $PrintResultJsonlPath $_
    }
}

function Append-Summary([int]$Iteration, [int]$Attempt, [string]$Status, [string]$DocumentName, [string]$TextPath, [string]$Message) {
    try {
        $exists = Test-Path $SummaryCsvPath
        $row = [pscustomobject]@{
            time = (Get-Date -Format o)
            iteration = $Iteration
            attempt = $Attempt
            status = $Status
            printer = $PrinterName
            engine = $Engine
            document_name = $DocumentName
            text_path = $TextPath
            message = $Message
        }
        if ($exists) {
            $row | Export-Csv -Path $SummaryCsvPath -NoTypeInformation -Append -Encoding UTF8 -ErrorAction Stop
        } else {
            $row | Export-Csv -Path $SummaryCsvPath -NoTypeInformation -Encoding UTF8 -ErrorAction Stop
        }
    } catch {
        Write-LogWriteWarning $SummaryCsvPath $_
    }
}

function Get-ConfiguredText([int]$Iteration, [int]$Attempt) {
    $base = ""
    if (-not [string]::IsNullOrWhiteSpace($TextFile)) {
        if (-not (Test-Path -LiteralPath $TextFile)) {
            throw "TextFile not found: $TextFile"
        }
        $base = Get-Content -LiteralPath $TextFile -Raw
    } elseif (-not [string]::IsNullOrWhiteSpace($Text)) {
        $base = $Text
    } else {
        $base = "PrintDog continuous TXT print test"
    }

    @"
$base

---
iteration: $Iteration
attempt: $Attempt
created_at: $(Get-Date -Format o)
computer: $env:COMPUTERNAME
user: $env:USERNAME
"@
}

function New-InputTextFile([int]$Iteration, [int]$Attempt) {
    $stamp = Get-Date -Format "yyyyMMdd-HHmmssfff"
    $documentName = "printdog-txt-$stamp-i$Iteration-a$Attempt.txt"
    $path = Join-Path $InputDir $documentName
    Get-ConfiguredText $Iteration $Attempt | Set-Content -Path $path -Encoding UTF8
    [pscustomobject]@{
        Path = $path
        DocumentName = $documentName
    }
}

function Get-PrinterByName([string]$Name) {
    if (Get-Command Get-Printer -ErrorAction SilentlyContinue) {
        return Get-Printer -Name $Name -ErrorAction SilentlyContinue
    }

    try {
        return Get-CimInstance Win32_Printer -ErrorAction Stop |
            Where-Object { $_.Name -eq $Name } |
            Select-Object -First 1
    } catch {
        return Get-WmiObject Win32_Printer -ErrorAction SilentlyContinue |
            Where-Object { $_.Name -eq $Name } |
            Select-Object -First 1
    }
}

function Get-LatestPrintServiceRecordId {
    try {
        $event = Get-WinEvent -LogName "Microsoft-Windows-PrintService/Operational" -MaxEvents 1 -ErrorAction Stop
        return [int64]$event.RecordId
    } catch {
        return 0
    }
}

function Get-EventXmlValue([xml]$Xml, [string]$LocalName) {
    $node = $Xml.SelectSingleNode("//*[local-name()='$LocalName']")
    if ($node) {
        return [string]$node.InnerText
    }
    return ""
}

function Test-PrintServiceEventMatchesPrinter([System.Diagnostics.Eventing.Reader.EventRecord]$Event, [string]$Name) {
    try {
        [xml]$xml = $Event.ToXml()
        $eventId = [int]$xml.Event.System.EventID
        if ($eventId -eq 307) {
            return (Get-EventXmlValue $xml "Param5") -eq $Name
        }
        if ($eventId -eq 310) {
            return (Get-EventXmlValue $xml "Param4") -eq $Name
        }
        return $false
    } catch {
        return $false
    }
}

function Convert-PrintServiceEventToObject([System.Diagnostics.Eventing.Reader.EventRecord]$Event) {
    [xml]$xml = $Event.ToXml()
    $eventId = [int]$xml.Event.System.EventID
    $kind = switch ($eventId) {
        307 { "Printed" }
        310 { "Deleted" }
        default { "Event$eventId" }
    }
    $jobId = Get-EventXmlValue $xml "JobId"
    if ([string]::IsNullOrWhiteSpace($jobId)) {
        $jobId = Get-EventXmlValue $xml "Param1"
    }
    [pscustomobject]@{
        time_created = $Event.TimeCreated
        record_id = $Event.RecordId
        event_id = $eventId
        kind = $kind
        job_id = $jobId
        message = $Event.FormatDescription()
        xml = $Event.ToXml()
    }
}

function Wait-PrintServiceResult([int64]$AfterRecordId, [datetime]$SubmittedAt) {
    $deadline = (Get-Date).AddSeconds($PrintServiceTimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        $events = Get-WinEvent -FilterHashtable @{
            LogName = "Microsoft-Windows-PrintService/Operational"
            StartTime = $SubmittedAt.AddSeconds(-2)
            Id = 307, 310
        } -ErrorAction SilentlyContinue |
            Where-Object {
                $_.RecordId -gt $AfterRecordId -and
                (Test-PrintServiceEventMatchesPrinter $_ $PrinterName)
            } |
            Sort-Object RecordId

        foreach ($event in @($events)) {
            $result = Convert-PrintServiceEventToObject $event
            if ($result.event_id -eq 307) {
                return $result
            }
            if ($result.event_id -eq 310) {
                throw "Print job was deleted. record_id=$($result.record_id) job_id=$($result.job_id)"
            }
        }
        Start-Sleep -Milliseconds 250
    }
    throw "Timed out waiting for PrintService Printed/Deleted event after record $AfterRecordId"
}

function Split-PrintableLines([string]$Content, [int]$MaxCharsPerLine) {
    $lines = New-Object System.Collections.Generic.List[string]
    foreach ($line in ($Content -split "`r?`n", -1)) {
        if ($line.Length -eq 0) {
            $lines.Add("")
            continue
        }
        $remaining = $line
        while ($remaining.Length -gt $MaxCharsPerLine) {
            $lines.Add($remaining.Substring(0, $MaxCharsPerLine))
            $remaining = $remaining.Substring($MaxCharsPerLine)
        }
        $lines.Add($remaining)
    }
    return $lines
}

function Invoke-DotNetTextPrint([string]$Path, [string]$DocumentName) {
    Add-Type -AssemblyName System.Drawing
    $content = Get-Content -LiteralPath $Path -Raw
    $lines = Split-PrintableLines $content 96
    $doc = New-Object System.Drawing.Printing.PrintDocument
    $doc.PrinterSettings.PrinterName = $PrinterName
    $doc.DocumentName = $DocumentName
    if (-not $doc.PrinterSettings.IsValid) {
        throw "Printer is not valid: $PrinterName"
    }

    $font = New-Object System.Drawing.Font("Consolas", 10)
    $brush = [System.Drawing.Brushes]::Black
    $script:lineIndex = 0

    $handler = [System.Drawing.Printing.PrintPageEventHandler] {
        param($sender, $eventArgs)

        $bounds = $eventArgs.MarginBounds
        $lineHeight = [int][Math]::Ceiling($font.GetHeight($eventArgs.Graphics) + 2)
        $x = $bounds.Left
        $y = $bounds.Top

        while ($script:lineIndex -lt $lines.Count) {
            if (($y + $lineHeight) -gt $bounds.Bottom) {
                $eventArgs.HasMorePages = $true
                return
            }
            $eventArgs.Graphics.DrawString($lines[$script:lineIndex], $font, $brush, $x, $y)
            $script:lineIndex++
            $y += $lineHeight
        }
        $eventArgs.HasMorePages = $false
    }

    $doc.add_PrintPage($handler)
    try {
        $doc.Print()
    } finally {
        $doc.remove_PrintPage($handler)
        $font.Dispose()
        $doc.Dispose()
        Remove-Variable -Scope Script -Name lineIndex -ErrorAction SilentlyContinue
    }
}

function Quote-ProcessArgument([string]$Value) {
    '"' + ($Value -replace '"', '\"') + '"'
}

function Invoke-NotepadTextPrint([string]$Path) {
    $arguments = "/pt {0} {1}" -f (Quote-ProcessArgument $Path), (Quote-ProcessArgument $PrinterName)
    $process = Start-Process -FilePath "notepad.exe" -ArgumentList $arguments -PassThru -WindowStyle Minimized
    try {
        if (-not $process.WaitForExit($NotepadTimeoutSeconds * 1000)) {
            try { $process.Kill() } catch {}
            throw "notepad.exe did not exit within $NotepadTimeoutSeconds seconds"
        }
        if ($process.ExitCode -ne 0) {
            throw "notepad.exe exited with code $($process.ExitCode)"
        }
    } finally {
        $process.Dispose()
    }
}

function New-PrintSubmission([int]$Iteration, [int]$Attempt) {
    $input = New-InputTextFile $Iteration $Attempt
    $baselineRecordId = Get-LatestPrintServiceRecordId
    $submittedAt = Get-Date

    [pscustomobject]@{
        iteration = $Iteration
        attempt = $Attempt
        text_path = $input.Path
        document_name = $input.DocumentName
        baseline_record_id = $baselineRecordId
        submitted_at = $submittedAt
        dry_run = $DryRun.IsPresent
    }
}

function Start-PrintSubmission([object]$Submission) {
    if ([bool]$Submission.dry_run) {
        Write-RunLog "DRYRUN iteration=$($Submission.iteration) attempt=$($Submission.attempt) text=$($Submission.text_path)"
        return
    }

    if ($Engine -eq "DotNet") {
        Invoke-DotNetTextPrint $Submission.text_path $Submission.document_name
    } else {
        Invoke-NotepadTextPrint $Submission.text_path
    }
}

function Submit-OnePrintAttempt([int]$Iteration, [int]$Attempt) {
    $submission = New-PrintSubmission $Iteration $Attempt
    Start-PrintSubmission $submission
    return $submission
}

function Complete-OnePrintAttempt([object]$Submission) {
    if ($Submission.dry_run) {
        return [pscustomobject]@{
            text_path = $Submission.text_path
            document_name = $Submission.document_name
            print_service = $null
            message = "dry run"
        }
    }

    $printServiceResult = $null
    if ($VerifyPrintService) {
        $printServiceResult = Wait-PrintServiceResult $Submission.baseline_record_id $Submission.submitted_at
    }

    [pscustomobject]@{
        text_path = $Submission.text_path
        document_name = $Submission.document_name
        print_service = $printServiceResult
        message = if ($printServiceResult) {
            "PrintService $($printServiceResult.kind) record=$($printServiceResult.record_id) job=$($printServiceResult.job_id)"
        } else {
            "submitted"
        }
    }
}

function Invoke-OnePrintAttempt([int]$Iteration, [int]$Attempt) {
    Complete-OnePrintAttempt (Submit-OnePrintAttempt $Iteration $Attempt)
}

function Wait-PrintServiceBatchResults([int64]$AfterRecordId, [datetime]$SubmittedAt, [int]$ExpectedCount) {
    $deadline = (Get-Date).AddSeconds($PrintServiceTimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        $events = Get-WinEvent -FilterHashtable @{
            LogName = "Microsoft-Windows-PrintService/Operational"
            StartTime = $SubmittedAt.AddSeconds(-2)
            Id = 307, 310
        } -ErrorAction SilentlyContinue |
            Where-Object {
                $_.RecordId -gt $AfterRecordId -and
                (Test-PrintServiceEventMatchesPrinter $_ $PrinterName)
            } |
            Sort-Object RecordId |
            ForEach-Object { Convert-PrintServiceEventToObject $_ }

        $events = @($events)
        if ($events.Count -ge $ExpectedCount) {
            return @($events | Select-Object -First $ExpectedCount)
        }
        Start-Sleep -Milliseconds 250
    }
    throw "Timed out waiting for $ExpectedCount PrintService terminal events after record $AfterRecordId"
}

function Convert-BatchEventToAttemptResult([object]$Submission, [object]$PrintServiceResult) {
    if ($PrintServiceResult.event_id -eq 310) {
        throw "Print job was deleted. record_id=$($PrintServiceResult.record_id) job_id=$($PrintServiceResult.job_id)"
    }

    [pscustomobject]@{
        text_path = $Submission.text_path
        document_name = $Submission.document_name
        print_service = $PrintServiceResult
        message = "PrintService $($PrintServiceResult.kind) record=$($PrintServiceResult.record_id) job=$($PrintServiceResult.job_id)"
    }
}

function Get-ObjectPropertyValue([object]$Object, [string]$Name, [object]$DefaultValue = $null) {
    if ($null -eq $Object) {
        return $DefaultValue
    }
    $property = $Object.PSObject.Properties[$Name]
    if ($property) {
        return $property.Value
    }
    return $DefaultValue
}

function New-PrintServiceLogObject([object]$PrintServiceResult) {
    if ($null -eq $PrintServiceResult) {
        return $null
    }

    $timeCreated = Get-ObjectPropertyValue $PrintServiceResult "time_created" $null
    if ($timeCreated -is [datetime]) {
        $timeCreated = $timeCreated.ToString("o")
    }

    [pscustomobject]@{
        time_created = $timeCreated
        record_id = Get-ObjectPropertyValue $PrintServiceResult "record_id" ""
        event_id = Get-ObjectPropertyValue $PrintServiceResult "event_id" ""
        kind = Get-ObjectPropertyValue $PrintServiceResult "kind" ""
        job_id = Get-ObjectPropertyValue $PrintServiceResult "job_id" ""
        message = Get-ObjectPropertyValue $PrintServiceResult "message" ""
    }
}

function New-PdfCleanupResult([string]$Status, [string]$Path, [string]$Message, [object]$PdfInfo = $null) {
    $length = ""
    $lastWriteTime = ""
    if ($PdfInfo) {
        $length = Get-ObjectPropertyValue $PdfInfo "length" ""
        $lastWriteTime = Get-ObjectPropertyValue $PdfInfo "last_write_time" ""
    }

    [pscustomobject]@{
        enabled = $DeletePrintedPdf.IsPresent
        status = $Status
        path = $Path
        length = $length
        last_write_time = $lastWriteTime
        message = $Message
    }
}

function Get-PdfCandidateForSubmission([object]$Submission, [datetime]$SubmittedAt) {
    $threshold = $SubmittedAt.AddSeconds(-3)
    $documentName = [string](Get-ObjectPropertyValue $Submission "document_name" "")
    $documentBase = ""
    if (-not [string]::IsNullOrWhiteSpace($documentName)) {
        $documentBase = [System.IO.Path]::GetFileNameWithoutExtension($documentName)
    }

    try {
        $files = @(Get-ChildItem -LiteralPath $PdfOutDir -Filter "*.pdf" -File -ErrorAction Stop |
            Where-Object {
                -not $script:HandledPdfPaths.ContainsKey($_.FullName) -and
                ($_.CreationTime -ge $threshold -or $_.LastWriteTime -ge $threshold)
            } |
            Sort-Object CreationTimeUtc, LastWriteTimeUtc, FullName)
    } catch {
        throw "Could not scan PdfOutDir '$PdfOutDir': $($_.Exception.Message)"
    }

    if ($files.Count -eq 0) {
        return $null
    }

    if (-not [string]::IsNullOrWhiteSpace($documentBase)) {
        $documentNameLower = $documentName.ToLowerInvariant()
        $documentBaseLower = $documentBase.ToLowerInvariant()
        $matched = @($files | Where-Object {
            $nameLower = $_.Name.ToLowerInvariant()
            $baseLower = $_.BaseName.ToLowerInvariant()
            $nameLower.Contains($documentNameLower) -or
                $nameLower.Contains($documentBaseLower) -or
                $baseLower.Contains($documentBaseLower)
        })
        if ($matched.Count -gt 0) {
            return $matched[0]
        }
    }

    return $files[0]
}

function Wait-PdfFileReady([string]$Path, [datetime]$Deadline) {
    $lastLength = [int64]-1
    $lastWriteUtc = $null
    $stableSince = $null

    while ((Get-Date) -lt $Deadline) {
        try {
            $item = Get-Item -LiteralPath $Path -ErrorAction Stop
            $length = [int64]$item.Length
            $writeUtc = $item.LastWriteTimeUtc

            if ($length -gt 0 -and $length -eq $lastLength -and $writeUtc -eq $lastWriteUtc) {
                if ($null -eq $stableSince) {
                    $stableSince = Get-Date
                }

                if (((Get-Date) - $stableSince).TotalMilliseconds -ge $PdfStableMilliseconds) {
                    $stream = $null
                    try {
                        $stream = [System.IO.File]::Open($item.FullName, [System.IO.FileMode]::Open, [System.IO.FileAccess]::Read, [System.IO.FileShare]::None)
                        return [pscustomobject]@{
                            path = $item.FullName
                            length = $length
                            last_write_time = $item.LastWriteTime.ToString("o")
                        }
                    } catch {
                    } finally {
                        if ($stream) {
                            $stream.Dispose()
                        }
                    }
                }
            } else {
                $lastLength = $length
                $lastWriteUtc = $writeUtc
                $stableSince = Get-Date
            }
        } catch {
        }

        Start-Sleep -Milliseconds $PdfPollMilliseconds
    }

    throw "Timed out waiting for PDF to become complete: $Path"
}

function Wait-GeneratedPdfFile([object]$Submission) {
    $submittedAt = Get-ObjectPropertyValue $Submission "submitted_at" $null
    if (-not ($submittedAt -is [datetime])) {
        $submittedAt = Get-Date
    }

    $deadline = (Get-Date).AddSeconds($PdfWaitTimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        $candidate = Get-PdfCandidateForSubmission $Submission $submittedAt
        if ($candidate) {
            return Wait-PdfFileReady $candidate.FullName $deadline
        }
        Start-Sleep -Milliseconds $PdfPollMilliseconds
    }

    throw "Timed out waiting for generated PDF in '$PdfOutDir'"
}

function Remove-PrintedPdfIfConfigured([object]$Submission, [string]$PrintStatus) {
    if (-not $DeletePrintedPdf) {
        return New-PdfCleanupResult "disabled" "" "PDF cleanup disabled"
    }
    if ($DryRun) {
        return New-PdfCleanupResult "skipped" "" "dry run"
    }
    if ($PrintStatus -ne "printed" -and $PrintStatus -ne "submitted") {
        return New-PdfCleanupResult "skipped" "" "print status is $PrintStatus"
    }

    try {
        $pdf = Wait-GeneratedPdfFile $Submission
        $path = [string]$pdf.path
        try {
            Remove-Item -LiteralPath $path -Force -ErrorAction Stop
            $script:HandledPdfPaths[$path] = $true
            Write-RunLog "PDF_DELETED iteration=$($Submission.iteration) attempt=$($Submission.attempt) path=$path"
            return New-PdfCleanupResult "deleted" $path "deleted" $pdf
        } catch {
            $script:HandledPdfPaths[$path] = $true
            $message = $_.Exception.Message
            Write-RunLog "PDF_DELETE_FAILED iteration=$($Submission.iteration) attempt=$($Submission.attempt) path=$path message=$message"
            return New-PdfCleanupResult "delete_failed" $path $message $pdf
        }
    } catch {
        $message = $_.Exception.Message
        Write-RunLog "PDF_CLEANUP_FAILED iteration=$($Submission.iteration) attempt=$($Submission.attempt) message=$message"
        return New-PdfCleanupResult "failed" "" $message
    }
}

function Write-AttemptSuccess([object]$Submission, [object]$Result) {
    $printService = Get-ObjectPropertyValue $Result "print_service" $null
    $status = "submitted"
    if ([bool](Get-ObjectPropertyValue $Submission "dry_run" $false)) {
        $status = "dry_run"
    } elseif ($printService -and (Get-ObjectPropertyValue $printService "event_id" 0) -eq 307) {
        $status = "printed"
    }

    $iteration = [int](Get-ObjectPropertyValue $Submission "iteration" 0)
    $attempt = [int](Get-ObjectPropertyValue $Submission "attempt" 0)
    $documentName = [string](Get-ObjectPropertyValue $Result "document_name" "")
    $textPath = [string](Get-ObjectPropertyValue $Result "text_path" "")
    $message = [string](Get-ObjectPropertyValue $Result "message" "")
    $submittedAt = Get-ObjectPropertyValue $Submission "submitted_at" $null
    if ($submittedAt -is [datetime]) {
        $submittedAt = $submittedAt.ToString("o")
    }
    $pdfCleanup = Remove-PrintedPdfIfConfigured $Submission $status

    Write-PrintResultRecord @{
        time = (Get-Date -Format o)
        iteration = $iteration
        attempt = $attempt
        status = $status
        success = $true
        printer = $PrinterName
        engine = $Engine
        document_name = $documentName
        text_path = $textPath
        submitted_at = $submittedAt
        baseline_record_id = Get-ObjectPropertyValue $Submission "baseline_record_id" ""
        print_service = New-PrintServiceLogObject $printService
        pdf_cleanup = $pdfCleanup
        message = $message
    }
    Append-Summary $iteration $attempt "ok" $documentName $textPath $message
    Write-RunLog "OK iteration=$iteration attempt=$attempt document=$documentName $message"
}

function Write-AttemptFailure(
    [int]$Iteration,
    [int]$Attempt,
    [object]$CaughtError,
    [object]$Submission = $null,
    [string]$DocumentName = "",
    [string]$TextPath = "",
    [object]$PrintServiceResult = $null
) {
    if ([string]::IsNullOrWhiteSpace($DocumentName)) {
        $DocumentName = [string](Get-ObjectPropertyValue $Submission "document_name" "")
    }
    if ([string]::IsNullOrWhiteSpace($TextPath)) {
        $TextPath = [string](Get-ObjectPropertyValue $Submission "text_path" "")
    }

    $message = ""
    $exceptionType = "System.Exception"
    $scriptStackTrace = ""
    try {
        $message = $CaughtError.Exception.Message
        $exceptionType = $CaughtError.Exception.GetType().FullName
        $scriptStackTrace = [string]$CaughtError.ScriptStackTrace
    } catch {
        $message = [string]$CaughtError
    }

    $submittedAt = Get-ObjectPropertyValue $Submission "submitted_at" $null
    if ($submittedAt -is [datetime]) {
        $submittedAt = $submittedAt.ToString("o")
    }

    $record = @{
        time = (Get-Date -Format o)
        iteration = $Iteration
        attempt = $Attempt
        printer = $PrinterName
        engine = $Engine
        document_name = $DocumentName
        text_path = $TextPath
        exception_type = $exceptionType
        message = $message
        script_stack_trace = $scriptStackTrace
    }
    Write-ErrorRecord $record
    Write-PrintResultRecord @{
        time = (Get-Date -Format o)
        iteration = $Iteration
        attempt = $Attempt
        status = "failed"
        success = $false
        printer = $PrinterName
        engine = $Engine
        document_name = $DocumentName
        text_path = $TextPath
        submitted_at = $submittedAt
        baseline_record_id = Get-ObjectPropertyValue $Submission "baseline_record_id" ""
        print_service = New-PrintServiceLogObject $PrintServiceResult
        pdf_cleanup = New-PdfCleanupResult "skipped" "" "print failed"
        exception_type = $exceptionType
        message = $message
    }
    Append-Summary $Iteration $Attempt "failed" $DocumentName $TextPath $message
    Write-RunLog "FAILED iteration=$Iteration attempt=$Attempt message=$message"
}

function Write-AttemptFailureMessage([int]$Iteration, [int]$Attempt, [string]$Message) {
    $record = @{
        time = (Get-Date -Format o)
        iteration = $Iteration
        attempt = $Attempt
        printer = $PrinterName
        engine = $Engine
        exception_type = "System.Exception"
        message = $Message
        script_stack_trace = ""
    }
    Write-ErrorRecord $record
    Write-PrintResultRecord @{
        time = (Get-Date -Format o)
        iteration = $Iteration
        attempt = $Attempt
        status = "failed"
        success = $false
        printer = $PrinterName
        engine = $Engine
        document_name = ""
        text_path = ""
        submitted_at = ""
        baseline_record_id = ""
        print_service = $null
        pdf_cleanup = New-PdfCleanupResult "skipped" "" "print failed"
        exception_type = "System.Exception"
        message = $Message
    }
    Append-Summary $Iteration $Attempt "failed" "" "" $Message
    Write-RunLog "FAILED iteration=$Iteration attempt=$Attempt message=$Message"
}

function Invoke-IterationWithRetries([int]$Iteration) {
    $success = $false
    $maxAttempt = [Math]::Max(1, $MaxRetries + 1)
    for ($attempt = 1; $attempt -le $maxAttempt; $attempt++) {
        $submission = $null
        try {
            $submission = New-PrintSubmission $Iteration $attempt
            Start-PrintSubmission $submission
            $result = Complete-OnePrintAttempt $submission
            $success = $true
            Write-AttemptSuccess $submission $result
            break
        } catch {
            Write-AttemptFailure $Iteration $attempt $_ -Submission $submission

            if ($attempt -lt $maxAttempt) {
                Start-Sleep -Milliseconds ([Math]::Max(0, $RetryDelayMs))
            }
        }
    }

    if (-not $success) {
        Write-RunLog "iteration=$Iteration exhausted retries=$MaxRetries"
    }
}

Write-RunLog "starting printer=$PrinterName engine=$Engine iterations=$Iterations parallelism=$Parallelism verify=$($VerifyPrintService.IsPresent) out_dir=$OutDir dry_run=$($DryRun.IsPresent) delete_pdf=$($DeletePrintedPdf.IsPresent) pdf_out_dir=$PdfOutDir"

if (-not $DryRun) {
    $printer = Get-PrinterByName $PrinterName
    if (-not $printer) {
        throw "Printer not found: $PrinterName"
    }
    Write-RunLog "printer found: $PrinterName"
}

$iteration = 0
if ($Parallelism -eq 1) {
    while ($true) {
        $iteration++
        if ($Iterations -gt 0 -and $iteration -gt $Iterations) {
            break
        }

        Invoke-IterationWithRetries $iteration

        if ($IntervalMs -gt 0) {
            Start-Sleep -Milliseconds $IntervalMs
        }
    }
} else {
    $pending = @()
    while ($true) {
        while ($pending.Count -lt $Parallelism -and ($Iterations -eq 0 -or $iteration -lt $Iterations)) {
            $iteration++
            $pending += [pscustomobject]@{
                iteration = $iteration
                attempt = 1
            }
        }

        if ($pending.Count -eq 0) {
            break
        }

        $batch = @($pending | Select-Object -First $Parallelism)
        $pending = @($pending | Select-Object -Skip $batch.Count)
        $retryItems = @()
        $submissions = @()
        $batchBaselineRecordId = Get-LatestPrintServiceRecordId
        $batchSubmittedAt = Get-Date

        foreach ($item in $batch) {
            $submission = $null
            try {
                $submission = New-PrintSubmission $item.iteration $item.attempt
                Start-PrintSubmission $submission
                $submissions += $submission
                if ($DryRun) {
                    Write-RunLog "SUBMITTED iteration=$($item.iteration) attempt=$($item.attempt) document=$($submission.document_name) dry-run"
                } else {
                    Write-RunLog "SUBMITTED iteration=$($item.iteration) attempt=$($item.attempt) document=$($submission.document_name)"
                }
            } catch {
                Write-AttemptFailure $item.iteration $item.attempt $_ -Submission $submission
                if ($item.attempt -le $MaxRetries) {
                    $retryItems += [pscustomobject]@{
                        iteration = $item.iteration
                        attempt = $item.attempt + 1
                    }
                } else {
                    Write-RunLog "iteration=$($item.iteration) exhausted retries=$MaxRetries"
                }
            }
        }

        if ($submissions.Count -gt 0) {
            if ($VerifyPrintService -and -not $DryRun) {
                try {
                    $events = Wait-PrintServiceBatchResults $batchBaselineRecordId $batchSubmittedAt $submissions.Count
                    for ($idx = 0; $idx -lt $submissions.Count; $idx++) {
                        $submission = $submissions[$idx]
                        $event = $events[$idx]
                        try {
                            $result = Convert-BatchEventToAttemptResult $submission $event
                            Write-AttemptSuccess $submission $result
                        } catch {
                            Write-AttemptFailure $submission.iteration $submission.attempt $_ -Submission $submission -PrintServiceResult $event
                            if ($submission.attempt -le $MaxRetries) {
                                $retryItems += [pscustomobject]@{
                                    iteration = $submission.iteration
                                    attempt = $submission.attempt + 1
                                }
                            } else {
                                Write-RunLog "iteration=$($submission.iteration) exhausted retries=$MaxRetries"
                            }
                        }
                    }
                } catch {
                    foreach ($submission in $submissions) {
                        Write-AttemptFailure $submission.iteration $submission.attempt $_ -Submission $submission
                        if ($submission.attempt -le $MaxRetries) {
                            $retryItems += [pscustomobject]@{
                                iteration = $submission.iteration
                                attempt = $submission.attempt + 1
                            }
                        } else {
                            Write-RunLog "iteration=$($submission.iteration) exhausted retries=$MaxRetries"
                        }
                    }
                }
            } else {
                foreach ($submission in $submissions) {
                    try {
                        $result = Complete-OnePrintAttempt $submission
                        Write-AttemptSuccess $submission $result
                    } catch {
                        Write-AttemptFailure $submission.iteration $submission.attempt $_ -Submission $submission
                        if ($submission.attempt -le $MaxRetries) {
                            $retryItems += [pscustomobject]@{
                                iteration = $submission.iteration
                                attempt = $submission.attempt + 1
                            }
                        } else {
                            Write-RunLog "iteration=$($submission.iteration) exhausted retries=$MaxRetries"
                        }
                    }
                }
            }
        }

        if ($retryItems.Count -gt 0) {
            Start-Sleep -Milliseconds ([Math]::Max(0, $RetryDelayMs))
            $pending = @($retryItems) + @($pending)
        }

        if ($IntervalMs -gt 0) {
            Start-Sleep -Milliseconds $IntervalMs
        }
    }
}

Write-RunLog "finished iterations=$Iterations summary=$SummaryCsvPath results=$PrintResultJsonlPath errors=$ErrorJsonlPath"
