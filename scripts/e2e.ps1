param(
    [string]$VsVars = "D:\Program Files\Microsoft Visual Studio\18\Insiders\VC\Auxiliary\Build\vcvars64.bat",
    [switch]$SkipBuild
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$Repo = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$Root = Join-Path $Repo "target\e2e-full"
$Exe = Join-Path $Repo "target\release\printdog.exe"
$Token = "e2e-secret-token"
$StartedProcesses = New-Object System.Collections.Generic.List[System.Diagnostics.Process]
$env:NO_PROXY = "127.0.0.1,localhost,::1"
$env:no_proxy = $env:NO_PROXY

function Write-Step([string]$Message) {
    Write-Host ""
    Write-Host "==> $Message"
}

function Assert([bool]$Condition, [string]$Message) {
    if (-not $Condition) {
        throw "ASSERTION FAILED: $Message"
    }
    Write-Host "PASS: $Message"
}

function Import-VsDevEnv {
    if (-not (Test-Path $VsVars)) {
        throw "vcvars64.bat not found: $VsVars"
    }

    $lines = cmd.exe /s /c "call `"$VsVars`" >nul && set"
    foreach ($line in $lines) {
        $index = $line.IndexOf("=")
        if ($index -gt 0) {
            $name = $line.Substring(0, $index)
            $value = $line.Substring($index + 1)
            [Environment]::SetEnvironmentVariable($name, $value, "Process")
        }
    }
}

function Invoke-Checked([string]$File, [string[]]$CommandArgs, [string]$WorkingDirectory = $Repo) {
    $oldErrorActionPreference = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $output = & $File @CommandArgs 2>&1 | Out-String
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $oldErrorActionPreference
    }
    if ($exitCode -ne 0) {
        throw "Command failed ($File $($CommandArgs -join ' '))`n$output"
    }
    return $output
}

function Invoke-PrintdogJson([string]$Config, [string[]]$CommandArgs) {
    $pdArgs = @("--config", $Config) + $CommandArgs
    $output = Invoke-Checked $Exe $pdArgs
    return $output | ConvertFrom-Json
}

function Invoke-PrintdogFailure([string]$Config, [string[]]$CommandArgs, [string]$ExpectedText) {
    $pdArgs = @("--config", $Config) + $CommandArgs
    $oldErrorActionPreference = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $output = & $Exe @pdArgs 2>&1 | Out-String
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $oldErrorActionPreference
    }
    Assert ($exitCode -ne 0) "command fails as expected: $($CommandArgs -join ' ')"
    Assert ($output.Contains($ExpectedText)) "failure contains '$ExpectedText'"
    return $output
}

function Wait-Until([string]$Name, [scriptblock]$Condition, [int]$TimeoutSeconds = 20) {
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        if (& $Condition) {
            Write-Host "PASS: $Name"
            return
        }
        Start-Sleep -Milliseconds 200
    }
    throw "Timed out waiting for: $Name"
}

function SqlScalar([string]$DbPath, [string]$Sql) {
    $oldErrorActionPreference = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $output = & sqlite3 $DbPath $Sql 2>&1
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $oldErrorActionPreference
    }
    $value = @($output) | Select-Object -First 1
    if ($exitCode -ne 0) {
        throw "sqlite query failed: $Sql`n$($output | Out-String)"
    }
    return "$value".Trim()
}

function New-Pdf([string]$Path, [string]$Text) {
    $pdf = @"
%PDF-1.4
1 0 obj
<< /Type /Catalog /Pages 2 0 R >>
endobj
2 0 obj
<< /Type /Pages /Kids [3 0 R] /Count 1 >>
endobj
3 0 obj
<< /Type /Page /Parent 2 0 R /MediaBox [0 0 300 144] /Contents 4 0 R >>
endobj
4 0 obj
<< /Length 64 >>
stream
BT /F1 18 Tf 40 90 Td ($Text) Tj ET
endstream
endobj
%%EOF
"@
    [System.IO.File]::WriteAllText($Path, $pdf, [System.Text.Encoding]::ASCII)
}

function Write-Config(
    [string]$Path,
    [int]$Port,
    [string]$Name,
    [bool]$WorkerEnabled = $true,
    [string]$PrintMode = "dry-run",
    [string]$CommandProgram = "",
    [string[]]$CommandArgs = @(),
    [bool]$MaintenanceEnabled = $false,
    [int]$RetentionDays = 30,
    [int64]$BodyLimitBytes = 536870912,
    [string[]]$LocalFileAllowedRoots = @(),
    [bool]$PipeEnabled = $false,
    [string]$PipeNamePrefix = ""
) {
    $dbPath = "target/e2e-full/$Name/data/printdog.db"
    $filesPath = "target/e2e-full/$Name/files"
    $workerEnabledText = $WorkerEnabled.ToString().ToLowerInvariant()
    $maintenanceEnabledText = $MaintenanceEnabled.ToString().ToLowerInvariant()
    $localFileEnabledText = ($LocalFileAllowedRoots.Count -gt 0).ToString().ToLowerInvariant()
    $localFileRoots = ($LocalFileAllowedRoots | ForEach-Object { '"' + ($_ -replace '\\', '/' -replace '"', '\"') + '"' }) -join ", "
    $commandBlock = ""
    if ($CommandProgram.Trim().Length -gt 0) {
        $quotedArgs = ($CommandArgs | ForEach-Object { '"' + ($_ -replace '"', '\"') + '"' }) -join ", "
        $commandBlock = @"

[print.command]
program = "$CommandProgram"
args = [$quotedArgs]
"@
    }

    $config = @"
[server]
host = "127.0.0.1"
port = $Port
body_limit_bytes = $BodyLimitBytes

[database]
driver = "sqlite"
path = "$dbPath"

[storage]
driver = "local"
path = "$filesPath"

[queue]
driver = "sqlite"

[worker]
enabled = $workerEnabledText
poll_interval_ms = 100
batch_size = 8
max_attempts = 2
processing_timeout_secs = 1

[print]
mode = "$PrintMode"
timeout_secs = 5
$commandBlock

[ipp]
enabled = true
printer_name = "PrintDog"
printer_info = "PrintDog E2E Virtual Printer"
printer_make_and_model = "PrintDog IPP Virtual Printer"
uri_path = "/ipp/printdog"
target_printer = "default"
document_formats = ["application/pdf", "image/pwg-raster", "image/jpeg"]

[webhook]
timeout_secs = 2
max_attempts = 2
poll_interval_ms = 100
batch_size = 8

[security]
require_auth = true
api_token = "$Token"

[maintenance]
enabled = $maintenanceEnabledText
retention_days = $RetentionDays
cleanup_interval_secs = 60
cleanup_batch_size = 100

[local_file]
enabled = $localFileEnabledText
allowed_roots = [$localFileRoots]

[pipe]
enabled = $($PipeEnabled.ToString().ToLowerInvariant())
name_prefix = '$PipeNamePrefix'

[client]
api_url = "http://127.0.0.1:$Port"
api_token = "$Token"

[[printers]]
name = "default"
driver = "system"
enabled = true

[[printers]]
name = "office-a"
driver = "system"
enabled = true
"@
    $dir = Split-Path $Path -Parent
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    [System.IO.File]::WriteAllText($Path, $config, [System.Text.UTF8Encoding]::new($false))
}

function Start-Printdog([string]$Config, [int]$Port, [string]$Name) {
    $logDir = Join-Path $Root "$Name\logs"
    New-Item -ItemType Directory -Force -Path $logDir | Out-Null
    $out = Join-Path $logDir "server.out.log"
    $err = Join-Path $logDir "server.err.log"
    $proc = Start-Process -FilePath $Exe -ArgumentList @("serve", "--config", $Config) -WorkingDirectory $Repo -RedirectStandardOutput $out -RedirectStandardError $err -WindowStyle Hidden -PassThru
    $StartedProcesses.Add($proc) | Out-Null
    Wait-Until "server $Name listens on $Port" {
        try {
            $health = Invoke-RestMethod -Uri "http://127.0.0.1:$Port/health" -Method Get -TimeoutSec 2
            return $health.status -eq "ok"
        } catch {
            return $false
        }
    } 20
    return $proc
}

function Stop-TrackedProcess([System.Diagnostics.Process]$Process) {
    try {
        if ($null -ne $Process -and -not $Process.HasExited) {
            Stop-Process -Id $Process.Id -Force -ErrorAction SilentlyContinue
            $Process.WaitForExit(5000) | Out-Null
        }
    } catch {
    }
}

function Stop-AllStarted {
    foreach ($proc in $StartedProcesses) {
        Stop-TrackedProcess $proc
    }
}

function Wait-JobStatus([string]$Config, [string]$JobId, [string]$Status, [int]$TimeoutSeconds = 20) {
    $script:LastJobResponse = $null
    Wait-Until "job $JobId reaches $Status" {
        $jobResponse = Invoke-PrintdogJson $Config @("job", $JobId)
        $script:LastJobResponse = $jobResponse
        return $jobResponse.job.status -eq $Status
    } $TimeoutSeconds
    return $script:LastJobResponse
}

function Invoke-CurlMultipart([int]$Port, [string]$FilePath, [string]$Printer, [string]$ContentType = "application/pdf", [string]$Name = "curl-test") {
    $header = "Authorization: Bearer $Token"
    $oldErrorActionPreference = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $output = & curl.exe --noproxy "*" -H "Expect:" -s -S -w "`n%{http_code}" -H $header -F "printer=$Printer" -F "name=$Name" -F "file=@$FilePath;type=$ContentType" "http://127.0.0.1:$Port/jobs" 2>&1 | Out-String
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $oldErrorActionPreference
    }
    if ($exitCode -ne 0) {
        throw "curl multipart upload failed with exit code $exitCode`n$output"
    }
    $lines = @($output -split "`r?`n" | Where-Object { $_ -ne "" })
    if ($lines.Count -lt 1) {
        throw "curl returned no status line"
    }
    $status = [int]$lines[-1]
    $body = if ($lines.Count -gt 1) { ($lines[0..($lines.Count - 2)] -join "`n") } else { "" }
    return [pscustomobject]@{ Status = $status; Body = $body }
}

function Write-U16BE([System.IO.Stream]$Stream, [int]$Value) {
    $Stream.WriteByte(($Value -shr 8) -band 0xff)
    $Stream.WriteByte($Value -band 0xff)
}

function Write-U32BE([System.IO.Stream]$Stream, [int64]$Value) {
    $Stream.WriteByte(($Value -shr 24) -band 0xff)
    $Stream.WriteByte(($Value -shr 16) -band 0xff)
    $Stream.WriteByte(($Value -shr 8) -band 0xff)
    $Stream.WriteByte($Value -band 0xff)
}

function Add-IppStringAttr([System.IO.Stream]$Stream, [byte]$Tag, [string]$Name, [string]$Value) {
    $nameBytes = [System.Text.Encoding]::ASCII.GetBytes($Name)
    $valueBytes = [System.Text.Encoding]::UTF8.GetBytes($Value)
    $Stream.WriteByte($Tag)
    Write-U16BE $Stream $nameBytes.Length
    $Stream.Write($nameBytes, 0, $nameBytes.Length)
    Write-U16BE $Stream $valueBytes.Length
    $Stream.Write($valueBytes, 0, $valueBytes.Length)
}

function Add-IppIntegerAttr([System.IO.Stream]$Stream, [byte]$Tag, [string]$Name, [int]$Value) {
    $nameBytes = [System.Text.Encoding]::ASCII.GetBytes($Name)
    $Stream.WriteByte($Tag)
    Write-U16BE $Stream $nameBytes.Length
    $Stream.Write($nameBytes, 0, $nameBytes.Length)
    Write-U16BE $Stream 4
    Write-U32BE $Stream $Value
}

function New-IppGetPrinterAttributesRequest {
    $stream = [System.IO.MemoryStream]::new()
    $stream.WriteByte(0x02)
    $stream.WriteByte(0x00)
    Write-U16BE $stream 0x000b
    Write-U32BE $stream 101
    $stream.WriteByte(0x01)
    Add-IppStringAttr $stream 0x47 "attributes-charset" "utf-8"
    Add-IppStringAttr $stream 0x48 "attributes-natural-language" "en-us"
    Add-IppStringAttr $stream 0x45 "printer-uri" "ipp://127.0.0.1:18642/ipp/printdog"
    $stream.WriteByte(0x03)
    return $stream.ToArray()
}

function New-IppValidateJobRequest([string]$Format, [string]$JobName, [int]$RequestId = 201) {
    $stream = [System.IO.MemoryStream]::new()
    $stream.WriteByte(0x02)
    $stream.WriteByte(0x00)
    Write-U16BE $stream 0x0004
    Write-U32BE $stream $RequestId
    $stream.WriteByte(0x01)
    Add-IppStringAttr $stream 0x47 "attributes-charset" "utf-8"
    Add-IppStringAttr $stream 0x48 "attributes-natural-language" "en-us"
    Add-IppStringAttr $stream 0x45 "printer-uri" "ipp://127.0.0.1:18642/ipp/printdog"
    Add-IppStringAttr $stream 0x42 "requesting-user-name" "printdog-e2e"
    Add-IppStringAttr $stream 0x42 "job-name" $JobName
    Add-IppStringAttr $stream 0x49 "document-format" $Format
    $stream.WriteByte(0x03)
    return $stream.ToArray()
}

function New-IppPrintJobRequestBytes([byte[]]$DocumentBytes, [string]$Format, [string]$JobName, [string]$DocumentName, [int]$RequestId = 202) {
    $stream = [System.IO.MemoryStream]::new()
    $stream.WriteByte(0x02)
    $stream.WriteByte(0x00)
    Write-U16BE $stream 0x0002
    Write-U32BE $stream $RequestId
    $stream.WriteByte(0x01)
    Add-IppStringAttr $stream 0x47 "attributes-charset" "utf-8"
    Add-IppStringAttr $stream 0x48 "attributes-natural-language" "en-us"
    Add-IppStringAttr $stream 0x45 "printer-uri" "ipp://127.0.0.1:18642/ipp/printdog"
    Add-IppStringAttr $stream 0x42 "requesting-user-name" "printdog-e2e"
    Add-IppStringAttr $stream 0x42 "job-name" $JobName
    Add-IppStringAttr $stream 0x49 "document-format" $Format
    Add-IppStringAttr $stream 0x42 "document-name" $DocumentName
    $stream.WriteByte(0x03)
    $stream.Write($DocumentBytes, 0, $DocumentBytes.Length)
    return $stream.ToArray()
}

function New-IppPrintJobRequest([string]$PdfPath, [string]$JobName) {
    $pdfBytes = [System.IO.File]::ReadAllBytes($PdfPath)
    return New-IppPrintJobRequestBytes $pdfBytes "application/pdf" $JobName "$JobName.pdf" 102
}

function New-IppPrintJobNoDocumentRequest([string]$Format, [string]$JobName, [string]$DocumentName, [int]$RequestId = 203) {
    return New-IppPrintJobRequestBytes ([byte[]]@()) $Format $JobName $DocumentName $RequestId
}

function New-IppCreateJobRequest([string]$Format, [string]$JobName, [string]$DocumentName, [int]$RequestId = 204) {
    $stream = [System.IO.MemoryStream]::new()
    $stream.WriteByte(0x02)
    $stream.WriteByte(0x00)
    Write-U16BE $stream 0x0005
    Write-U32BE $stream $RequestId
    $stream.WriteByte(0x01)
    Add-IppStringAttr $stream 0x47 "attributes-charset" "utf-8"
    Add-IppStringAttr $stream 0x48 "attributes-natural-language" "en-us"
    Add-IppStringAttr $stream 0x45 "printer-uri" "ipp://127.0.0.1:18642/ipp/printdog"
    Add-IppStringAttr $stream 0x42 "requesting-user-name" "printdog-e2e"
    Add-IppStringAttr $stream 0x42 "job-name" $JobName
    Add-IppStringAttr $stream 0x49 "document-format" $Format
    Add-IppStringAttr $stream 0x42 "document-name" $DocumentName
    $stream.WriteByte(0x03)
    return $stream.ToArray()
}

function New-IppSendDocumentRequest([int]$JobId, [byte[]]$DocumentBytes, [int]$RequestId = 205) {
    $stream = [System.IO.MemoryStream]::new()
    $stream.WriteByte(0x02)
    $stream.WriteByte(0x00)
    Write-U16BE $stream 0x0006
    Write-U32BE $stream $RequestId
    $stream.WriteByte(0x01)
    Add-IppStringAttr $stream 0x47 "attributes-charset" "utf-8"
    Add-IppStringAttr $stream 0x48 "attributes-natural-language" "en-us"
    Add-IppStringAttr $stream 0x45 "printer-uri" "ipp://127.0.0.1:18642/ipp/printdog"
    Add-IppIntegerAttr $stream 0x21 "job-id" $JobId
    Add-IppStringAttr $stream 0x42 "requesting-user-name" "printdog-e2e"
    $stream.WriteByte(0x03)
    $stream.Write($DocumentBytes, 0, $DocumentBytes.Length)
    return $stream.ToArray()
}

function New-IppGetJobAttributesRequest([int]$JobId, [int]$RequestId = 206) {
    $stream = [System.IO.MemoryStream]::new()
    $stream.WriteByte(0x02)
    $stream.WriteByte(0x00)
    Write-U16BE $stream 0x0009
    Write-U32BE $stream $RequestId
    $stream.WriteByte(0x01)
    Add-IppStringAttr $stream 0x47 "attributes-charset" "utf-8"
    Add-IppStringAttr $stream 0x48 "attributes-natural-language" "en-us"
    Add-IppStringAttr $stream 0x45 "printer-uri" "ipp://127.0.0.1:18642/ipp/printdog"
    Add-IppIntegerAttr $stream 0x21 "job-id" $JobId
    $stream.WriteByte(0x03)
    return $stream.ToArray()
}

function New-IppGetJobsRequest([int]$RequestId = 207) {
    $stream = [System.IO.MemoryStream]::new()
    $stream.WriteByte(0x02)
    $stream.WriteByte(0x00)
    Write-U16BE $stream 0x000a
    Write-U32BE $stream $RequestId
    $stream.WriteByte(0x01)
    Add-IppStringAttr $stream 0x47 "attributes-charset" "utf-8"
    Add-IppStringAttr $stream 0x48 "attributes-natural-language" "en-us"
    Add-IppStringAttr $stream 0x45 "printer-uri" "ipp://127.0.0.1:18642/ipp/printdog"
    $stream.WriteByte(0x03)
    return $stream.ToArray()
}

function New-IppCancelJobRequest([int]$JobId, [int]$RequestId = 208) {
    $stream = [System.IO.MemoryStream]::new()
    $stream.WriteByte(0x02)
    $stream.WriteByte(0x00)
    Write-U16BE $stream 0x0008
    Write-U32BE $stream $RequestId
    $stream.WriteByte(0x01)
    Add-IppStringAttr $stream 0x47 "attributes-charset" "utf-8"
    Add-IppStringAttr $stream 0x48 "attributes-natural-language" "en-us"
    Add-IppStringAttr $stream 0x45 "printer-uri" "ipp://127.0.0.1:18642/ipp/printdog"
    Add-IppIntegerAttr $stream 0x21 "job-id" $JobId
    $stream.WriteByte(0x03)
    return $stream.ToArray()
}

function New-IppUnsupportedOperationRequest([int]$RequestId = 209) {
    $stream = [System.IO.MemoryStream]::new()
    $stream.WriteByte(0x02)
    $stream.WriteByte(0x00)
    Write-U16BE $stream 0x7fff
    Write-U32BE $stream $RequestId
    $stream.WriteByte(0x01)
    Add-IppStringAttr $stream 0x47 "attributes-charset" "utf-8"
    Add-IppStringAttr $stream 0x48 "attributes-natural-language" "en-us"
    Add-IppStringAttr $stream 0x45 "printer-uri" "ipp://127.0.0.1:18642/ipp/printdog"
    $stream.WriteByte(0x03)
    return $stream.ToArray()
}

function Get-IppIntegerAttribute([byte[]]$Bytes, [string]$Name) {
    $position = 8
    $lastName = ""
    while ($position -lt $Bytes.Length) {
        $tag = $Bytes[$position]
        $position += 1
        if ($tag -eq 0x03) { break }
        if ($tag -in @(0x01, 0x02, 0x04, 0x05)) { continue }
        if ($position + 2 -gt $Bytes.Length) { break }
        $nameLen = (([int]$Bytes[$position]) -shl 8) -bor ([int]$Bytes[$position + 1])
        $position += 2
        if ($position + $nameLen + 2 -gt $Bytes.Length) { break }
        if ($nameLen -gt 0) {
            $lastName = [System.Text.Encoding]::ASCII.GetString($Bytes, $position, $nameLen)
        }
        $position += $nameLen
        $valueLen = (([int]$Bytes[$position]) -shl 8) -bor ([int]$Bytes[$position + 1])
        $position += 2
        if ($position + $valueLen -gt $Bytes.Length) { break }
        if (($lastName -eq $Name) -and ($valueLen -eq 4) -and ($tag -in @(0x21, 0x23))) {
            return ((([int]$Bytes[$position]) -shl 24) -bor (([int]$Bytes[$position + 1]) -shl 16) -bor (([int]$Bytes[$position + 2]) -shl 8) -bor ([int]$Bytes[$position + 3]))
        }
        $position += $valueLen
    }
    throw "IPP integer attribute not found: $Name"
}

function Resolve-RepoPath([string]$PathValue) {
    if ([System.IO.Path]::IsPathRooted($PathValue)) {
        return $PathValue
    }
    return [System.IO.Path]::GetFullPath((Join-Path $Repo $PathValue))
}

function Count-TmpUploads([string]$StorageDir) {
    $tmpDir = Join-Path $StorageDir "tmp"
    if (-not (Test-Path $tmpDir)) { return 0 }
    return (Get-ChildItem $tmpDir -File -ErrorAction SilentlyContinue | Measure-Object).Count
}

function Assert-IppStoredDocument([string]$DbPath, [string]$DocumentName, [string]$ContentType, [byte[]]$ExpectedBytes, [string]$Message) {
    Wait-Until "$Message reaches completed" {
        (SqlScalar $DbPath "select status from jobs where original_filename='$DocumentName';") -eq "completed"
    } 20
    $jobId = SqlScalar $DbPath "select id from jobs where original_filename='$DocumentName';"
    Assert ((SqlScalar $DbPath "select content_type from jobs where id='$jobId';") -eq $ContentType) "$Message records content type"
    $filePath = Resolve-RepoPath (SqlScalar $DbPath "select file_path from jobs where id='$jobId';")
    Assert (Test-Path $filePath) "$Message stored file exists"
    $storedBytes = [System.IO.File]::ReadAllBytes($filePath)
    Assert ($storedBytes.Length -eq $ExpectedBytes.Length) "$Message stored byte length matches"
    Assert ([Convert]::ToBase64String($storedBytes) -eq [Convert]::ToBase64String($ExpectedBytes)) "$Message stored bytes match"
    return $jobId
}

function Invoke-IppRequest([int]$Port, [byte[]]$Bytes, [string]$Name) {
    $dir = Join-Path $Root "ipp-requests"
    New-Item -ItemType Directory -Force -Path $dir | Out-Null
    $requestPath = Join-Path $dir "$Name.req"
    $responsePath = Join-Path $dir "$Name.resp"
    [System.IO.File]::WriteAllBytes($requestPath, $Bytes)
    $oldErrorActionPreference = $ErrorActionPreference
    $ErrorActionPreference = "Continue"
    try {
        $httpStatus = & curl.exe --noproxy "*" -s -S -o $responsePath -w "%{http_code}" -H "Content-Type: application/ipp" --data-binary "@$requestPath" "http://127.0.0.1:$Port/ipp/printdog" 2>&1 | Out-String
        $exitCode = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $oldErrorActionPreference
    }
    if ($exitCode -ne 0) {
        throw "IPP request failed with curl exit code $exitCode`n$httpStatus"
    }
    $responseBytes = [System.IO.File]::ReadAllBytes($responsePath)
    if ($responseBytes.Length -lt 8) {
        throw "IPP response is too short"
    }
    $ippStatus = (([int]$responseBytes[2]) -shl 8) -bor ([int]$responseBytes[3])
    return [pscustomobject]@{
        HttpStatus = [int]$httpStatus.Trim()
        IppStatus = $ippStatus
        Bytes = $responseBytes
        Text = [System.Text.Encoding]::UTF8.GetString($responseBytes)
    }
}

function Start-WebhookServer([int]$Port, [string]$OutDir) {
    New-Item -ItemType Directory -Force -Path $OutDir | Out-Null
    $scriptPath = Join-Path $OutDir "tcp-webhook.ps1"
    $script = @'
param([int]$Port, [string]$OutDir)
$listener = [System.Net.Sockets.TcpListener]::new([System.Net.IPAddress]::Parse("127.0.0.1"), $Port)
$listener.Start()
while ($true) {
    $client = $listener.AcceptTcpClient()
    try {
        $stream = $client.GetStream()
        $buffer = New-Object byte[] 65536
        $bytes = New-Object System.Collections.Generic.List[byte]
        $deadline = (Get-Date).AddSeconds(5)
        while ((Get-Date) -lt $deadline) {
            if ($stream.DataAvailable) {
                $n = $stream.Read($buffer, 0, $buffer.Length)
                if ($n -le 0) { break }
                for ($i = 0; $i -lt $n; $i++) { $bytes.Add($buffer[$i]) }
                $text = [System.Text.Encoding]::UTF8.GetString($bytes.ToArray())
                if ($text.Contains("`r`n`r`n")) { break }
            } else {
                Start-Sleep -Milliseconds 20
            }
        }
        $text = [System.Text.Encoding]::UTF8.GetString($bytes.ToArray())
        $headerEnd = $text.IndexOf("`r`n`r`n")
        $contentLength = 0
        if ($text -match "Content-Length:\s*(\d+)") {
            $contentLength = [int]$Matches[1]
        }
        while ($headerEnd -ge 0 -and (($text.Length - ($headerEnd + 4)) -lt $contentLength) -and ((Get-Date) -lt $deadline)) {
            if ($stream.DataAvailable) {
                $n = $stream.Read($buffer, 0, $buffer.Length)
                if ($n -le 0) { break }
                for ($i = 0; $i -lt $n; $i++) { $bytes.Add($buffer[$i]) }
                $text = [System.Text.Encoding]::UTF8.GetString($bytes.ToArray())
            } else {
                Start-Sleep -Milliseconds 20
            }
        }
        $body = ""
        if ($headerEnd -ge 0) {
            $body = $text.Substring($headerEnd + 4)
        }
        $path = Join-Path $OutDir ("webhook-" + [guid]::NewGuid().ToString("N") + ".json")
        [System.IO.File]::WriteAllText($path, $body, [System.Text.UTF8Encoding]::new($false))
        $response = [System.Text.Encoding]::ASCII.GetBytes("HTTP/1.1 200 OK`r`nContent-Length: 2`r`nConnection: close`r`n`r`nOK")
        $stream.Write($response, 0, $response.Length)
    } finally {
        $client.Close()
    }
}
'@
    [System.IO.File]::WriteAllText($scriptPath, $script, [System.Text.UTF8Encoding]::new($false))
    $proc = Start-Process -FilePath "powershell.exe" -ArgumentList @("-NoProfile", "-ExecutionPolicy", "Bypass", "-File", $scriptPath, "-Port", "$Port", "-OutDir", $OutDir) -WindowStyle Hidden -PassThru
    $StartedProcesses.Add($proc) | Out-Null
    Start-Sleep -Milliseconds 500
    return $proc
}

try {
    Write-Step "checking required tools"
    Assert (Test-Path $VsVars) "VS developer environment exists"
    Assert ($null -ne (Get-Command sqlite3 -ErrorAction SilentlyContinue)) "sqlite3 is available"
    Assert ($null -ne (Get-Command curl.exe -ErrorAction SilentlyContinue)) "curl.exe is available"

    if (-not $SkipBuild) {
        Write-Step "building and running unit tests"
        Import-VsDevEnv
        Invoke-Checked "cargo" @("fmt", "--", "--check") | Out-Null
        Invoke-Checked "cargo" @("test", "--", "--nocapture") | Out-Null
        Invoke-Checked "cargo" @("build", "--release") | Out-Null
    }
    Assert (Test-Path $Exe) "release binary exists"

    Write-Step "preparing fixtures"
    Stop-Process -Name printdog -Force -ErrorAction SilentlyContinue
    if (Test-Path $Root) {
        Remove-Item -LiteralPath $Root -Recurse -Force
    }
    New-Item -ItemType Directory -Force -Path $Root | Out-Null
    $pdfDir = Join-Path $Root "pdfs"
    New-Item -ItemType Directory -Force -Path $pdfDir | Out-Null
    $pdf1 = Join-Path $pdfDir "invoice-001.pdf"
    $pdf2 = Join-Path $pdfDir "invoice-002.pdf"
    $txt = Join-Path $pdfDir "not-pdf.txt"
    $empty = Join-Path $pdfDir "empty.pdf"
    $large = Join-Path $pdfDir "large-25m.pdf"
    $oversized = Join-Path $pdfDir "oversized-11m.pdf"
    $jpeg = Join-Path $pdfDir "tiny.jpg"
    $pwg = Join-Path $pdfDir "tiny.pwg"
    New-Pdf $pdf1 "printdog e2e invoice-001"
    New-Pdf $pdf2 "printdog e2e invoice-002"
    [System.IO.File]::WriteAllText($txt, "not a pdf", [System.Text.Encoding]::ASCII)
    [System.IO.File]::WriteAllBytes($empty, [byte[]]@())
    $jpegBytes = [byte[]](0xff, 0xd8, 0xff, 0xe0, 0x00, 0x10, 0x4a, 0x46, 0x49, 0x46, 0x00, 0x01, 0x01, 0x01, 0x00, 0x48, 0x00, 0x48, 0x00, 0x00, 0xff, 0xd9)
    $pwgBytes = [byte[]]([System.Text.Encoding]::ASCII.GetBytes("RaS2printdog-e2e-pwg-raster-placeholder"))
    [System.IO.File]::WriteAllBytes($jpeg, $jpegBytes)
    [System.IO.File]::WriteAllBytes($pwg, $pwgBytes)
    $largeBytes = New-Object byte[] (25 * 1024 * 1024)
    [System.Text.Encoding]::ASCII.GetBytes("%PDF-1.4`n") | ForEach-Object -Begin { $i = 0 } -Process { $largeBytes[$i++] = $_ }
    [System.IO.File]::WriteAllBytes($large, $largeBytes)
    $oversizedBytes = New-Object byte[] (11 * 1024 * 1024)
    [System.Text.Encoding]::ASCII.GetBytes("%PDF-1.4`n") | ForEach-Object -Begin { $i = 0 } -Process { $oversizedBytes[$i++] = $_ }
    [System.IO.File]::WriteAllBytes($oversized, $oversizedBytes)

    $dryConfig = Join-Path $Root "dry\printdog.toml"
    # Per-run unique pipe name avoids collision with prior crashed runs.
    $script:DryPipePrefix = "printdog\e2e\$([guid]::NewGuid().ToString('N'))"
    Write-Config $dryConfig 18642 "dry" $true "dry-run" "" @() $false 30 536870912 @($pdfDir) $true ('\\.\pipe\' + $script:DryPipePrefix)
    $failConfig = Join-Path $Root "fail\printdog.toml"
    Write-Config $failConfig 18643 "fail" $true "command" "cmd.exe" @("/C", "exit /B 7")
    $cancelConfig = Join-Path $Root "cancel\printdog.toml"
    Write-Config $cancelConfig 18644 "cancel" $false
    $recoveryDisabled = Join-Path $Root "recovery\disabled.toml"
    $recoveryEnabled = Join-Path $Root "recovery\enabled.toml"
    Write-Config $recoveryDisabled 18645 "recovery" $false
    Write-Config $recoveryEnabled 18645 "recovery" $true
    $maintenanceConfig = Join-Path $Root "maintenance\printdog.toml"
    Write-Config $maintenanceConfig 18646 "maintenance" $true "dry-run" "" @() $true 1
    $smallLimitConfig = Join-Path $Root "small-limit\printdog.toml"
    Write-Config $smallLimitConfig 18647 "small-limit" $true "dry-run" "" @() $false 30 10485760

    Write-Step "main dry-run service: health, auth, validation, success, idempotency, webhooks"
    $webhookDir = Join-Path $Root "webhook"
    Start-WebhookServer 18700 $webhookDir | Out-Null
    $dry = Start-Printdog $dryConfig 18642 "dry"

    $health = Invoke-PrintdogJson $dryConfig @("health")
    Assert ($health.status -eq "ok") "health returns ok"

    try {
        Invoke-RestMethod -Uri "http://127.0.0.1:18642/printers" -Method Get -TimeoutSec 5 | Out-Null
        throw "unauthorized request unexpectedly succeeded"
    } catch {
        Assert ($_.Exception.Response.StatusCode.value__ -eq 401) "protected endpoint rejects missing token"
    }

    $printers = Invoke-PrintdogJson $dryConfig @("printers")
    Assert (@($printers.printers | Where-Object { $_.name -eq "office-a" }).Count -eq 1) "authorized printers lists office-a"

    $emptyResult = Invoke-CurlMultipart 18642 $empty "office-a"
    Assert ($emptyResult.Status -eq 400) "empty PDF upload rejected"
    $txtResult = Invoke-CurlMultipart 18642 $txt "office-a" "text/plain"
    Assert ($txtResult.Status -eq 400) "non-PDF upload rejected"

    $job1 = Invoke-PrintdogJson $dryConfig @("submit", $pdf1, "--printer", "office-a", "--name", "invoice-001", "--idempotency-key", "idem-main-001")
    Assert (-not $job1.idempotent) "first submit is not idempotent"
    $job1Id = $job1.job.id
    $job1Done = Wait-JobStatus $dryConfig $job1Id "completed" 20
    Assert ($job1Done.job.attempts -eq 1) "dry-run job completes after one attempt"
    $events = Invoke-PrintdogJson $dryConfig @("job", $job1Id, "--events")
    $eventStatuses = @($events.events | ForEach-Object { $_.status })
    foreach ($status in @("received", "stored", "queued", "processing", "dispatching", "printing", "completed")) {
        Assert ($eventStatuses -contains $status) "event chain contains $status"
    }
    $jobDir = Join-Path $Root "dry\files\jobs\$job1Id"
    Assert (Test-Path (Join-Path $jobDir "input.pdf")) "stored input.pdf exists"
    Assert (Test-Path (Join-Path $jobDir "metadata.json")) "stored metadata.json exists"

    $largeJob = Invoke-PrintdogJson $dryConfig @("submit", $large, "--printer", "office-a", "--name", "large-25m", "--idempotency-key", "idem-large-25m")
    $largeJobId = $largeJob.job.id
    Wait-JobStatus $dryConfig $largeJobId "completed" 30 | Out-Null
    $largeStoredFile = Join-Path $Root "dry\files\jobs\$largeJobId\input.pdf"
    Assert ((Get-Item $largeStoredFile).Length -eq $largeBytes.Length) "25 MiB PDF upload is stored intact"

    $localPathJob = Invoke-PrintdogJson $dryConfig @("submit-path", $pdf1, "--printer", "office-a", "--name", "local-path-001", "--idempotency-key", "idem-local-path-001")
    Assert (-not $localPathJob.idempotent) "local path submit is not idempotent on first submit"
    $localPathJobId = $localPathJob.job.id
    Wait-JobStatus $dryConfig $localPathJobId "completed" 20 | Out-Null
    $localPathStoredFile = Join-Path $Root "dry\files\jobs\$localPathJobId\invoice-001.pdf"
    Assert (Test-Path $localPathStoredFile) "local path submit stores source filename"
    Assert ((Get-Item $localPathStoredFile).Length -eq (Get-Item $pdf1).Length) "local path submit stores source bytes"

    Invoke-PrintdogFailure $dryConfig @("submit-path", $Exe, "--printer", "office-a", "--name", "forbidden-local-path") "server returned 400" | Out-Null

    $repeat = Invoke-PrintdogJson $dryConfig @("submit", $pdf2, "--printer", "office-a", "--name", "invoice-001-repeat", "--idempotency-key", "idem-main-001")
    Assert ($repeat.idempotent) "repeat submit reports idempotent"
    Assert ($repeat.job.id -eq $job1Id) "repeat submit returns same job id"
    $dryDb = Join-Path $Root "dry\data\printdog.db"
    Assert ((SqlScalar $dryDb "select count(*) from jobs where idempotency_key='idem-main-001';") -eq "1") "idempotency key created one job"

    $ippAttrs = Invoke-IppRequest 18642 (New-IppGetPrinterAttributesRequest) "get-printer-attributes"
    Assert ($ippAttrs.HttpStatus -eq 200) "IPP Get-Printer-Attributes returns HTTP 200"
    Assert ($ippAttrs.IppStatus -eq 0) "IPP Get-Printer-Attributes returns successful-ok"
    Assert ($ippAttrs.Text.Contains("PrintDog")) "IPP printer attributes include PrintDog name"

    $ippPrint = Invoke-IppRequest 18642 (New-IppPrintJobRequest $pdf1 "ipp-e2e") "print-job"
    Assert ($ippPrint.HttpStatus -eq 200) "IPP Print-Job returns HTTP 200"
    Assert ($ippPrint.IppStatus -eq 0) "IPP Print-Job returns successful-ok"
    $ippProtocolJobId = Get-IppIntegerAttribute $ippPrint.Bytes "job-id"
    Wait-Until "IPP Print-Job creates completed printdog job" {
        (SqlScalar $dryDb "select status from jobs where original_filename='ipp-e2e.pdf';") -eq "completed"
    } 20
    $ippJobId = SqlScalar $dryDb "select id from jobs where original_filename='ipp-e2e.pdf';"
    Assert (Test-Path (Join-Path $Root "dry\files\jobs\$ippJobId\ipp-e2e.pdf")) "IPP document stored under job directory"

    $ippJobAttrs = Invoke-IppRequest 18642 (New-IppGetJobAttributesRequest $ippProtocolJobId) "get-job-attributes"
    Assert ($ippJobAttrs.IppStatus -eq 0) "IPP Get-Job-Attributes returns successful-ok"
    $ippJobs = Invoke-IppRequest 18642 (New-IppGetJobsRequest) "get-jobs"
    Assert ($ippJobs.IppStatus -eq 0) "IPP Get-Jobs returns successful-ok"

    $pdfBytes = [System.IO.File]::ReadAllBytes($pdf1)
    $formatCases = @(
        [pscustomobject]@{ Format = "application/pdf"; Name = "ipp-format-pdf"; DocumentName = "ipp-format-pdf.pdf"; Bytes = $pdfBytes },
        [pscustomobject]@{ Format = "image/jpeg"; Name = "ipp-format-jpeg"; DocumentName = "ipp-format-jpeg.jpg"; Bytes = $jpegBytes },
        [pscustomobject]@{ Format = "image/pwg-raster"; Name = "ipp-format-pwg"; DocumentName = "ipp-format-pwg.pwg"; Bytes = $pwgBytes }
    )
    foreach ($case in $formatCases) {
        $validate = Invoke-IppRequest 18642 (New-IppValidateJobRequest $case.Format $case.Name) "validate-$($case.Name)"
        Assert ($validate.IppStatus -eq 0) "IPP Validate-Job accepts $($case.Format)"
        $print = Invoke-IppRequest 18642 (New-IppPrintJobRequestBytes $case.Bytes $case.Format $case.Name $case.DocumentName) "print-$($case.Name)"
        Assert ($print.IppStatus -eq 0) "IPP Print-Job accepts $($case.Format)"
        Assert-IppStoredDocument $dryDb $case.DocumentName $case.Format $case.Bytes "IPP $($case.Format)" | Out-Null
    }

    $dryStorage = Join-Path $Root "dry\files"
    $tmpBeforeInvalidIpp = Count-TmpUploads $dryStorage
    $unsupportedValidate = Invoke-IppRequest 18642 (New-IppValidateJobRequest "application/postscript" "ipp-unsupported-validate") "validate-unsupported"
    Assert ($unsupportedValidate.IppStatus -eq 0x040a) "IPP Validate-Job rejects unsupported document format"
    $postScriptBytes = [System.Text.Encoding]::ASCII.GetBytes("%!PS-Adobe-3.0`nshowpage`n")
    $unsupportedPrint = Invoke-IppRequest 18642 (New-IppPrintJobRequestBytes $postScriptBytes "application/postscript" "ipp-unsupported-print" "ipp-unsupported.ps") "print-unsupported"
    Assert ($unsupportedPrint.IppStatus -eq 0x040a) "IPP Print-Job rejects unsupported document format"
    Assert ((SqlScalar $dryDb "select count(*) from jobs where original_filename='ipp-unsupported.ps';") -eq "0") "unsupported IPP document is not persisted as a job"
    Assert ((Count-TmpUploads $dryStorage) -eq $tmpBeforeInvalidIpp) "unsupported IPP document leaves no tmp upload"

    $emptyIppPrint = Invoke-IppRequest 18642 (New-IppPrintJobNoDocumentRequest "application/pdf" "ipp-empty" "ipp-empty.pdf") "print-empty"
    Assert ($emptyIppPrint.IppStatus -eq 0x0400) "IPP Print-Job rejects empty document"
    Assert ((SqlScalar $dryDb "select count(*) from jobs where original_filename='ipp-empty.pdf';") -eq "0") "empty IPP document is not persisted as a job"
    Assert ((Count-TmpUploads $dryStorage) -eq $tmpBeforeInvalidIpp) "empty IPP document leaves no tmp upload"

    $create = Invoke-IppRequest 18642 (New-IppCreateJobRequest "application/pdf" "ipp-create-send" "ipp-create-send.pdf") "create-job"
    Assert ($create.IppStatus -eq 0) "IPP Create-Job returns successful-ok"
    $createdIppJobId = Get-IppIntegerAttribute $create.Bytes "job-id"
    $send = Invoke-IppRequest 18642 (New-IppSendDocumentRequest $createdIppJobId $pdfBytes) "send-document"
    Assert ($send.IppStatus -eq 0) "IPP Send-Document returns successful-ok"
    Assert-IppStoredDocument $dryDb "ipp-create-send.pdf" "application/pdf" $pdfBytes "IPP Create-Job/Send-Document" | Out-Null

    $unknownSend = Invoke-IppRequest 18642 (New-IppSendDocumentRequest 999999 $jpegBytes) "send-document-unknown-job"
    Assert ($unknownSend.IppStatus -eq 0x0406) "IPP Send-Document rejects unknown job-id"
    Assert ((Count-TmpUploads $dryStorage) -eq $tmpBeforeInvalidIpp) "unknown IPP job-id leaves no tmp upload"
    $unsupportedOperation = Invoke-IppRequest 18642 (New-IppUnsupportedOperationRequest) "unsupported-operation"
    Assert ($unsupportedOperation.IppStatus -eq 0x0501) "IPP unsupported operation returns operation-not-supported"

    Invoke-PrintdogFailure $dryConfig @("submit", $pdf2, "--printer", "missing-printer", "--name", "bad-printer") "unknown or disabled printer" | Out-Null

    $webhookJob = Invoke-PrintdogJson $dryConfig @("submit", $pdf2, "--printer", "default", "--name", "webhook-ok", "--idempotency-key", "idem-webhook-ok", "--webhook-url", "http://127.0.0.1:18700/hook")
    $webhookJobId = $webhookJob.job.id
    Wait-JobStatus $dryConfig $webhookJobId "completed" 20 | Out-Null
    Wait-Until "webhook success delivered" {
        (SqlScalar $dryDb "select status from webhook_outbox where job_id='$webhookJobId';") -eq "delivered"
    } 20
    Assert ((Get-ChildItem $webhookDir -Filter "webhook-*.json" | Measure-Object).Count -ge 1) "webhook success server received payload"

    $badWebhook = Invoke-PrintdogJson $dryConfig @("submit", $pdf2, "--printer", "default", "--name", "webhook-fail", "--idempotency-key", "idem-webhook-fail", "--webhook-url", "http://127.0.0.1:19999/hook")
    $badWebhookId = $badWebhook.job.id
    Wait-JobStatus $dryConfig $badWebhookId "completed" 20 | Out-Null
    Wait-Until "webhook failure marked failed after retries" {
        (SqlScalar $dryDb "select status || ':' || attempts from webhook_outbox where job_id='$badWebhookId';") -eq "failed:2"
    } 20
    Assert ((SqlScalar $dryDb "select count(*) from webhook_deliveries where job_id='$badWebhookId';") -eq "2") "webhook failure records two deliveries"

    $parallelJobs = New-Object System.Collections.Generic.List[string]
    $parallelOutDir = Join-Path $Root "parallel-output"
    New-Item -ItemType Directory -Force -Path $parallelOutDir | Out-Null
    $parallelWork = 1..5 | ForEach-Object {
        $outPath = Join-Path $parallelOutDir "parallel-$_.json"
        Start-Job -ScriptBlock {
            param($exe, $config, $pdf, $idx, $outPath)
            $output = & $exe --config $config submit $pdf --printer office-a --name "parallel-$idx" --idempotency-key "parallel-$idx" 2>&1 | Out-String
            if ($LASTEXITCODE -ne 0) {
                throw $output
            }
            [System.IO.File]::WriteAllText($outPath, $output, [System.Text.UTF8Encoding]::new($false))
        } -ArgumentList $Exe, $dryConfig, $pdf1, $_, $outPath
    }
    Receive-Job -Job $parallelWork -Wait -AutoRemoveJob | Out-Null
    foreach ($outFile in Get-ChildItem $parallelOutDir -Filter "parallel-*.json") {
        $parsed = Get-Content -Raw -Path $outFile.FullName | ConvertFrom-Json
        $parallelJobs.Add($parsed.job.id) | Out-Null
    }
    foreach ($work in $parallelWork) {
        if ($work.State -ne "Completed") {
            throw "parallel submit job failed: $($work.State)"
        }
    }
    Assert ($parallelJobs.Count -eq 5) "parallel submissions all returned jobs"
    foreach ($id in $parallelJobs) {
        Wait-JobStatus $dryConfig $id "completed" 20 | Out-Null
    }

    # NOTE: this segment is the *mock-filter* v4 smoke (PowerShell writes wire
    # frames straight into the daemon's pipe). It validates the daemon side of
    # the v4 contract without needing an installed driver. The full
    # spooler → PrintFilterPipelineSvc → real filter DLL → pipe → daemon path
    # is exercised by scripts\v4_full_e2e.ps1 (admin-only; install + .NET
    # PrintDocument + jobs verification + optional uninstall). That script
    # writes its report to target\p3_6-report-YYYY-MM-DD\ and is not invoked
    # from here on purpose: it requires admin and touches real driver state.
    Write-Step "v4 pipe intake: mock filter writes a frame, daemon ingests as job"
    $mockFilter = Join-Path $Repo "scripts\v4_mock_filter.ps1"
    Assert (Test-Path $mockFilter) "v4_mock_filter.ps1 exists"
    $pipeName = $script:DryPipePrefix + "\v1"
    $pipeJobUuid = & powershell -NoProfile -ExecutionPolicy Bypass -File $mockFilter `
        -PipeName $pipeName -JobName "e2e-v4-job" 2>&1 | Where-Object {
            $_ -is [string] -and $_ -match '^[0-9a-fA-F-]{36}$'
        } | Select-Object -Last 1
    Assert (-not [string]::IsNullOrWhiteSpace($pipeJobUuid)) "mock filter returned a job_uuid"

    # Daemon doesn't expose ticket.job_uuid via API, so identify the new job by
    # name + most-recent created_at on the dry-run service.
    $pipeJob = $null
    Wait-Until "v4 pipe job appears" {
        $listing = Invoke-PrintdogJson $dryConfig @("jobs", "--limit", "20")
        $candidate = $listing.jobs | Where-Object { $_.name -eq "e2e-v4-job" } | Select-Object -First 1
        if ($candidate) {
            $script:pipeJob = $candidate
            return $true
        }
        return $false
    } 20 | Out-Null
    $pipeJob = $script:pipeJob
    Assert ($null -ne $pipeJob) "v4 pipe job is visible via REST"
    Assert ($pipeJob.printer -eq "default") "v4 pipe job targets default printer"
    Assert ($pipeJob.size_bytes -gt 0) "v4 pipe job has non-zero size"
    Wait-JobStatus $dryConfig $pipeJob.id "completed" 20 | Out-Null

    Stop-TrackedProcess $dry

    Write-Step "small body limit service: oversized upload rejected"
    $smallLimit = Start-Printdog $smallLimitConfig 18647 "small-limit"
    $oversizedResult = Invoke-CurlMultipart 18647 $oversized "office-a"
    Assert ($oversizedResult.Status -eq 413) "11 MiB upload rejected when body limit is 10 MiB"
    Stop-TrackedProcess $smallLimit

    Write-Step "worker disabled service: queued cancel and retry"
    $cancel = Start-Printdog $cancelConfig 18644 "cancel"
    $queued = Invoke-PrintdogJson $cancelConfig @("submit", $pdf1, "--printer", "default", "--name", "queued-cancel", "--idempotency-key", "idem-cancel")
    $queuedId = $queued.job.id
    $queuedJob = Invoke-PrintdogJson $cancelConfig @("job", $queuedId)
    Assert ($queuedJob.job.status -eq "queued") "worker-disabled job stays queued"
    $canceled = Invoke-PrintdogJson $cancelConfig @("cancel", $queuedId)
    Assert ($canceled.job.status -eq "canceled") "queued job can be canceled"
    $retried = Invoke-PrintdogJson $cancelConfig @("retry", $queuedId)
    Assert ($retried.job.status -eq "queued") "canceled job can be retried"
    $ippQueued = Invoke-IppRequest 18644 (New-IppPrintJobRequestBytes $pdfBytes "application/pdf" "ipp-cancel" "ipp-cancel.pdf") "cancel-service-print-job"
    Assert ($ippQueued.IppStatus -eq 0) "IPP Print-Job queues when worker is disabled"
    $ippQueuedJobId = Get-IppIntegerAttribute $ippQueued.Bytes "job-id"
    $cancelDb = Join-Path $Root "cancel\data\printdog.db"
    Wait-Until "IPP queued job is visible before cancel" {
        (SqlScalar $cancelDb "select status from jobs where original_filename='ipp-cancel.pdf';") -eq "queued"
    } 20
    $ippCancel = Invoke-IppRequest 18644 (New-IppCancelJobRequest $ippQueuedJobId) "cancel-service-cancel-job"
    Assert ($ippCancel.IppStatus -lt 0x0400) "IPP Cancel-Job returns successful status"
    Assert ((SqlScalar $cancelDb "select status from jobs where original_filename='ipp-cancel.pdf';") -eq "canceled") "IPP Cancel-Job cancels queued printdog job"
    Stop-TrackedProcess $cancel

    Write-Step "failing command service: retries to failed"
    $fail = Start-Printdog $failConfig 18643 "fail"
    $failedSubmit = Invoke-PrintdogJson $failConfig @("submit", $pdf1, "--printer", "default", "--name", "fail-command", "--idempotency-key", "idem-fail")
    $failedId = $failedSubmit.job.id
    $failedJob = Wait-JobStatus $failConfig $failedId "failed" 30
    Assert ($failedJob.job.attempts -eq 2) "failing command reaches max attempts"
    $failDb = Join-Path $Root "fail\data\printdog.db"
    Assert ((SqlScalar $failDb "select count(*) from job_attempts where job_id='$failedId';") -eq "2") "failing command records two attempts"
    Stop-TrackedProcess $fail

    Write-Step "restart recovery: stale processing returns to queue and completes"
    $recoveryDisabledProc = Start-Printdog $recoveryDisabled 18645 "recovery-disabled"
    $recoverySubmit = Invoke-PrintdogJson $recoveryDisabled @("submit", $pdf1, "--printer", "default", "--name", "recover-me", "--idempotency-key", "idem-recovery")
    $recoveryId = $recoverySubmit.job.id
    Stop-TrackedProcess $recoveryDisabledProc
    $recoveryDb = Join-Path $Root "recovery\data\printdog.db"
    & sqlite3 $recoveryDb "update jobs set status='processing', updated_at='2000-01-01T00:00:00.000Z', started_at='2000-01-01T00:00:00.000Z' where id='$recoveryId';"
    Assert ($LASTEXITCODE -eq 0) "manually marked job stale processing"
    $recoveryEnabledProc = Start-Printdog $recoveryEnabled 18645 "recovery-enabled"
    Wait-JobStatus $recoveryEnabled $recoveryId "completed" 20 | Out-Null
    Assert ((SqlScalar $recoveryDb "select count(*) from job_events where job_id='$recoveryId' and message like 'job recovered%';") -eq "1") "stale job recovery event recorded"
    Stop-TrackedProcess $recoveryEnabledProc

    Write-Step "maintenance cleanup: old terminal job and files removed"
    $maintenance = Start-Printdog $maintenanceConfig 18646 "maintenance"
    $maintenanceSubmit = Invoke-PrintdogJson $maintenanceConfig @("submit", $pdf1, "--printer", "default", "--name", "cleanup-me", "--idempotency-key", "idem-cleanup")
    $maintenanceId = $maintenanceSubmit.job.id
    Wait-JobStatus $maintenanceConfig $maintenanceId "completed" 20 | Out-Null
    Stop-TrackedProcess $maintenance
    $maintenanceDb = Join-Path $Root "maintenance\data\printdog.db"
    & sqlite3 $maintenanceDb "update jobs set updated_at='2000-01-01T00:00:00.000Z', completed_at='2000-01-01T00:00:00.000Z' where id='$maintenanceId';"
    Assert ($LASTEXITCODE -eq 0) "marked maintenance job older than retention"
    $maintenance = Start-Printdog $maintenanceConfig 18646 "maintenance-restart"
    Wait-Until "maintenance deletes old terminal job" {
        (SqlScalar $maintenanceDb "select count(*) from jobs where id='$maintenanceId';") -eq "0"
    } 20
    $maintenanceJobDir = Join-Path $Root "maintenance\files\jobs\$maintenanceId"
    Assert (-not (Test-Path $maintenanceJobDir)) "maintenance removes job files"
    Stop-TrackedProcess $maintenance

    Write-Step "final database sanity"
    Assert ((SqlScalar $dryDb "select version from schema_migrations where version=1;") -eq "1") "schema migration version recorded"
    Assert ([int](SqlScalar $dryDb "select count(*) from jobs where status='completed';") -ge 8) "dry-run database has completed jobs"

    Write-Host ""
    Write-Host "ALL E2E CHECKS PASSED"
} finally {
    Stop-AllStarted
}
