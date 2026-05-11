<#
.SYNOPSIS
Connects to PrintDog's v4 named pipe and writes a single mock frame.

.DESCRIPTION
Stand-in for the real Render Filter (printdog_filter.dll) until the C++
build is ready. Encodes the wire v1 frame defined in
src/sources/pipe/frame.rs, with a configurable PrintTicket and PDF body.

Useful for:
- Local manual test: run the daemon with [pipe].enabled = true, then
  invoke this script to push a job through the v4 path.
- e2e harness (scripts/e2e.ps1): exercises sources/pipe end-to-end.

.PARAMETER PipeName
Pipe path relative to \\.\pipe\. Defaults to printdog\spool\v1, which
matches the daemon's default name_prefix + version suffix.

.PARAMETER JobUuid
UUID written into ticket.job_uuid. Defaults to a fresh GUID.

.PARAMETER JobName
Human-readable name written into ticket.job_name. Defaults to a stamp
that contains $JobUuid for traceability.

.PARAMETER PdfPath
Optional path to a real PDF file. If not supplied, a minimal valid
PDF stub is sent.

.PARAMETER Abort
If set, sends a frame with the ABORT flag and an empty PDF body. Used
to test the filter-side abort handling.

.PARAMETER ConnectTimeoutMs
Pipe connect timeout. Defaults to 5000 ms.
#>
param(
    [string]$PipeName = "printdog\spool\v1",
    [string]$JobUuid = [guid]::NewGuid().ToString(),
    [string]$JobName = "",
    [string]$PdfPath = "",
    [switch]$Abort,
    [int]$ConnectTimeoutMs = 5000
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

# Wire v1 constants (must match src/sources/pipe/frame.rs).
$MAGIC         = [uint32]0x50440001
$VERSION       = [uint16]1
$TRAILER_MAGIC = [Convert]::ToUInt32("E0F1F2F3", 16)
$FLAG_ABORT    = [uint16]0x0001

if ([string]::IsNullOrWhiteSpace($JobName)) {
    $JobName = "mock-$JobUuid"
}

function ConvertTo-BeBytes-U16([uint16]$value) {
    return [byte[]]@(
        [byte](($value -shr 8) -band 0xFF),
        [byte]($value -band 0xFF)
    )
}

function ConvertTo-BeBytes-U32([uint32]$value) {
    return [byte[]]@(
        [byte](($value -shr 24) -band 0xFF),
        [byte](($value -shr 16) -band 0xFF),
        [byte](($value -shr 8) -band 0xFF),
        [byte]($value -band 0xFF)
    )
}

function ConvertTo-BeBytes-U64([uint64]$value) {
    return [byte[]]@(
        [byte](($value -shr 56) -band 0xFF),
        [byte](($value -shr 48) -band 0xFF),
        [byte](($value -shr 40) -band 0xFF),
        [byte](($value -shr 32) -band 0xFF),
        [byte](($value -shr 24) -band 0xFF),
        [byte](($value -shr 16) -band 0xFF),
        [byte](($value -shr 8) -band 0xFF),
        [byte]($value -band 0xFF)
    )
}

# Build ticket JSON
$ticket = @{
    version       = 1
    job_uuid      = $JobUuid
    job_name      = $JobName
    source_app    = "v4_mock_filter.ps1"
    machine_name  = $env:COMPUTERNAME
    user_name     = $env:USERNAME
    page_count    = 1
    color_mode    = "color"
    duplex        = "none"
    copies        = 1
    paper_size_mm = @(210.0, 297.0)
}
if ($Abort) {
    $ticket["extra"] = @{ reason = "mock-abort" }
}
$ticketJson  = $ticket | ConvertTo-Json -Compress
$ticketBytes = [System.Text.Encoding]::UTF8.GetBytes($ticketJson)

# Resolve PDF body.
$pdfBytes = [byte[]]@()
if (-not $Abort) {
    if ($PdfPath -and (Test-Path $PdfPath)) {
        $pdfBytes = [System.IO.File]::ReadAllBytes($PdfPath)
    } else {
        $stub = @"
%PDF-1.7
1 0 obj
<< /Type /Catalog /Pages 2 0 R >>
endobj
2 0 obj
<< /Type /Pages /Count 0 /Kids [] >>
endobj
xref
0 3
0000000000 65535 f
0000000010 00000 n
0000000060 00000 n
trailer
<< /Size 3 /Root 1 0 R >>
startxref
115
%%EOF
"@
        $pdfBytes = [System.Text.Encoding]::ASCII.GetBytes($stub)
    }
}

$flags = if ($Abort) { $FLAG_ABORT } else { [uint16]0 }
$ticketLen = [uint32]$ticketBytes.Length
$pdfLen    = [uint64]$pdfBytes.Length

Write-Host "v4_mock_filter: pipe=\\.\pipe\$PipeName job_uuid=$JobUuid name=$JobName ticket=$ticketLen pdf=$pdfLen abort=$($Abort.IsPresent)"

$client = New-Object System.IO.Pipes.NamedPipeClientStream(
    ".",
    $PipeName,
    [System.IO.Pipes.PipeDirection]::Out,
    [System.IO.Pipes.PipeOptions]::None
)
try {
    $client.Connect($ConnectTimeoutMs)

    # Header
    $header = New-Object System.Collections.Generic.List[byte]
    $header.AddRange([byte[]](ConvertTo-BeBytes-U32 $MAGIC))
    $header.AddRange([byte[]](ConvertTo-BeBytes-U16 $VERSION))
    $header.AddRange([byte[]](ConvertTo-BeBytes-U16 $flags))
    $header.AddRange([byte[]](ConvertTo-BeBytes-U32 $ticketLen))
    $header.AddRange([byte[]](ConvertTo-BeBytes-U64 $pdfLen))
    $headerArray = $header.ToArray()
    $client.Write($headerArray, 0, $headerArray.Length)

    if ($ticketBytes.Length -gt 0) {
        $client.Write($ticketBytes, 0, $ticketBytes.Length)
    }
    if ($pdfBytes.Length -gt 0) {
        $client.Write($pdfBytes, 0, $pdfBytes.Length)
    }

    $trailer = ConvertTo-BeBytes-U32 $TRAILER_MAGIC
    $client.Write($trailer, 0, $trailer.Length)
    $client.Flush()
    Write-Host "v4_mock_filter: frame written"
} finally {
    $client.Dispose()
}

# Emit job_uuid for the caller (e.g., e2e harness) on stdout.
Write-Output $JobUuid
