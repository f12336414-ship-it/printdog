param(
    [string]$VsVars = "D:\Program Files\Microsoft Visual Studio\18\Insiders\VC\Auxiliary\Build\vcvars64.bat",
    [switch]$SkipBuild,
    [int]$PortBase = 18642,
    [int]$WebhookPort = 18700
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
$DryPort = $PortBase
$FailPort = $PortBase + 1
$CancelPort = $PortBase + 2
$RecoveryPort = $PortBase + 3
$MaintenancePort = $PortBase + 4
$SmallLimitPort = $PortBase + 5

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

function Get-HttpStatusCodeFromError([object]$ErrorRecord) {
    if ($null -eq $ErrorRecord -or $null -eq $ErrorRecord.Exception) {
        return $null
    }
    $exception = $ErrorRecord.Exception
    $responseProperty = $exception.PSObject.Properties["Response"]
    if ($null -ne $responseProperty -and $null -ne $responseProperty.Value) {
        $statusProperty = $responseProperty.Value.PSObject.Properties["StatusCode"]
        if ($null -ne $statusProperty -and $null -ne $statusProperty.Value) {
            return [int]$statusProperty.Value
        }
    }
    if ($exception.Message -match "\b401\b") {
        return 401
    }
    return $null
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

function Wait-PortFree([int]$Port, [int]$TimeoutSeconds = 20) {
    Wait-Until "port $Port is free" {
        $listeners = @(Get-NetTCPConnection -LocalPort $Port -State Listen -ErrorAction SilentlyContinue)
        return $listeners.Count -eq 0
    } $TimeoutSeconds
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
    [string]$PipeNamePrefix = "",
    [string]$WebhookUrl = ""
) {
    $dbPath = "target/e2e-full/$Name/data/printdog.redb"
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
    $webhookUrlLine = ""
    if ($WebhookUrl.Trim().Length -gt 0) {
        $escapedWebhookUrl = $WebhookUrl -replace '"', '\"'
        $webhookUrlLine = "url = `"$escapedWebhookUrl`""
    }

    $config = @"
[server]
host = "127.0.0.1"
port = $Port
body_limit_bytes = $BodyLimitBytes

[database]
driver = "redb"
path = "$dbPath"

[storage]
driver = "local"
path = "$filesPath"

[queue]
driver = "redb"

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

[webhook]
$webhookUrlLine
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
target_printer = "default"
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
        $proc.Refresh()
        if ($proc.HasExited) {
            $stderr = if (Test-Path $err) { Get-Content -LiteralPath $err -Raw } else { "" }
            throw "server $Name exited before listening on $Port (exit $($proc.ExitCode))`n$stderr"
        }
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
            $Process.Kill()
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

function Get-JobList([string]$Config, [int]$Limit = 500, [string]$Status = "") {
    $args = @("jobs", "--limit", "$Limit")
    if ($Status.Trim().Length -gt 0) {
        $args += @("--status", $Status)
    }
    $response = Invoke-PrintdogJson $Config $args
    return @($response.jobs)
}

function Find-JobByOriginalFilename([string]$Config, [string]$DocumentName, [int]$Limit = 500) {
    return Get-JobList $Config $Limit | Where-Object { $_.original_filename -eq $DocumentName } | Select-Object -First 1
}

function Wait-JobByOriginalFilename([string]$Config, [string]$DocumentName, [string]$Status, [int]$TimeoutSeconds = 20) {
    $script:LastMatchedJob = $null
    Wait-Until "$DocumentName reaches $Status" {
        $job = Find-JobByOriginalFilename $Config $DocumentName
        $script:LastMatchedJob = $job
        return ($null -ne $job) -and ($job.status -eq $Status)
    } $TimeoutSeconds
    return $script:LastMatchedJob
}

function Count-JobsByOriginalFilename([string]$Config, [string]$DocumentName) {
    return @(Get-JobList $Config 500 | Where-Object { $_.original_filename -eq $DocumentName }).Count
}

function Count-JobsByIdempotencyKey([string]$Config, [string]$IdempotencyKey) {
    return @(Get-JobList $Config 500 | Where-Object { $_.idempotency_key -eq $IdempotencyKey }).Count
}

function Get-JobEvents([string]$Config, [string]$JobId) {
    $response = Invoke-PrintdogJson $Config @("job", $JobId, "--events")
    return @($response.events)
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

function Resolve-RepoPath([string]$PathValue) {
    if ([System.IO.Path]::IsPathRooted($PathValue)) {
        return $PathValue
    }
    return [System.IO.Path]::GetFullPath((Join-Path $Repo $PathValue))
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
    New-Pdf $pdf1 "printdog e2e invoice-001"
    New-Pdf $pdf2 "printdog e2e invoice-002"
    [System.IO.File]::WriteAllText($txt, "not a pdf", [System.Text.Encoding]::ASCII)
    [System.IO.File]::WriteAllBytes($empty, [byte[]]@())
    $largeBytes = New-Object byte[] (25 * 1024 * 1024)
    [System.Text.Encoding]::ASCII.GetBytes("%PDF-1.4`n") | ForEach-Object -Begin { $i = 0 } -Process { $largeBytes[$i++] = $_ }
    [System.IO.File]::WriteAllBytes($large, $largeBytes)
    $oversizedBytes = New-Object byte[] (11 * 1024 * 1024)
    [System.Text.Encoding]::ASCII.GetBytes("%PDF-1.4`n") | ForEach-Object -Begin { $i = 0 } -Process { $oversizedBytes[$i++] = $_ }
    [System.IO.File]::WriteAllBytes($oversized, $oversizedBytes)

    $dryConfig = Join-Path $Root "dry\printdog.toml"
    # Per-run unique pipe name avoids collision with prior crashed runs.
    $script:DryPipePrefix = "printdog\e2e\$([guid]::NewGuid().ToString('N'))"
    Write-Config $dryConfig $DryPort "dry" $true "dry-run" "" @() $false 30 536870912 @($pdfDir) $true ('\\.\pipe\' + $script:DryPipePrefix) "http://127.0.0.1:${WebhookPort}/hook"
    $failConfig = Join-Path $Root "fail\printdog.toml"
    Write-Config $failConfig $FailPort "fail" $true "command" "cmd.exe" @("/C", "exit /B 7")
    $cancelConfig = Join-Path $Root "cancel\printdog.toml"
    Write-Config $cancelConfig $CancelPort "cancel" $false
    $recoverySlow = Join-Path $Root "recovery\slow.toml"
    $recoveryEnabled = Join-Path $Root "recovery\enabled.toml"
    Write-Config $recoverySlow $RecoveryPort "recovery" $true "command" "powershell.exe" @("-NoProfile", "-Command", "Start-Sleep -Seconds 30; exit 0")
    Write-Config $recoveryEnabled $RecoveryPort "recovery" $true "dry-run"
    $maintenanceConfig = Join-Path $Root "maintenance\printdog.toml"
    Write-Config $maintenanceConfig $MaintenancePort "maintenance" $true "dry-run" "" @() $true 1
    $smallLimitConfig = Join-Path $Root "small-limit\printdog.toml"
    Write-Config $smallLimitConfig $SmallLimitPort "small-limit" $true "dry-run" "" @() $false 30 10485760

    Write-Step "main dry-run service: health, auth, validation, success, idempotency, webhooks"
    $webhookDir = Join-Path $Root "webhook"
    Start-WebhookServer $WebhookPort $webhookDir | Out-Null
    $dry = Start-Printdog $dryConfig $DryPort "dry"

    $health = Invoke-PrintdogJson $dryConfig @("health")
    Assert ($health.status -eq "ok") "health returns ok"

    try {
        Invoke-RestMethod -Uri "http://127.0.0.1:$DryPort/printers" -Method Get -TimeoutSec 5 | Out-Null
        throw "unauthorized request unexpectedly succeeded"
    } catch {
        Assert ((Get-HttpStatusCodeFromError $_) -eq 401) "protected endpoint rejects missing token"
    }

    $printers = Invoke-PrintdogJson $dryConfig @("printers")
    Assert (@($printers.printers | Where-Object { $_.name -eq "office-a" }).Count -eq 1) "authorized printers lists office-a"

    $emptyResult = Invoke-CurlMultipart $DryPort $empty "office-a"
    Assert ($emptyResult.Status -eq 400) "empty PDF upload rejected"
    $txtResult = Invoke-CurlMultipart $DryPort $txt "office-a" "text/plain"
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
    Assert ((Count-JobsByIdempotencyKey $dryConfig "idem-main-001") -eq 1) "idempotency key created one job"

    Invoke-PrintdogFailure $dryConfig @("submit", $pdf2, "--printer", "missing-printer", "--name", "bad-printer") "unknown or disabled printer" | Out-Null

    $webhookJob = Invoke-PrintdogJson $dryConfig @("submit", $pdf2, "--printer", "default", "--name", "webhook-ok", "--idempotency-key", "idem-webhook-ok")
    $webhookJobId = $webhookJob.job.id
    Wait-JobStatus $dryConfig $webhookJobId "completed" 20 | Out-Null
    Wait-Until "webhook success server received payload" {
        ((Get-ChildItem $webhookDir -Filter "webhook-*.json" | Measure-Object).Count -ge 1)
    } 20

    Invoke-PrintdogFailure $dryConfig @("submit", $pdf2, "--printer", "default", "--name", "webhook-fail", "--idempotency-key", "idem-webhook-fail", "--webhook-url", "http://127.0.0.1:19999/hook") "webhook URL host must not be loopback" | Out-Null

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

    $dryCompletedCount = @(Get-JobList $dryConfig 500 "completed").Count
    Stop-TrackedProcess $dry

    Write-Step "small body limit service: oversized upload rejected"
    $smallLimit = Start-Printdog $smallLimitConfig $SmallLimitPort "small-limit"
    $oversizedResult = Invoke-CurlMultipart $SmallLimitPort $oversized "office-a"
    Assert ($oversizedResult.Status -eq 413) "11 MiB upload rejected when body limit is 10 MiB"
    Stop-TrackedProcess $smallLimit

    Write-Step "worker disabled service: queued cancel and retry"
    $cancel = Start-Printdog $cancelConfig $CancelPort "cancel"
    $queued = Invoke-PrintdogJson $cancelConfig @("submit", $pdf1, "--printer", "default", "--name", "queued-cancel", "--idempotency-key", "idem-cancel")
    $queuedId = $queued.job.id
    $queuedJob = Invoke-PrintdogJson $cancelConfig @("job", $queuedId)
    Assert ($queuedJob.job.status -eq "queued") "worker-disabled job stays queued"
    $canceled = Invoke-PrintdogJson $cancelConfig @("cancel", $queuedId)
    Assert ($canceled.job.status -eq "canceled") "queued job can be canceled"
    $retried = Invoke-PrintdogJson $cancelConfig @("retry", $queuedId)
    Assert ($retried.job.status -eq "queued") "canceled job can be retried"
    Stop-TrackedProcess $cancel

    Write-Step "failing command service: retries to failed"
    $fail = Start-Printdog $failConfig $FailPort "fail"
    $failedSubmit = Invoke-PrintdogJson $failConfig @("submit", $pdf1, "--printer", "default", "--name", "fail-command", "--idempotency-key", "idem-fail")
    $failedId = $failedSubmit.job.id
    $failedJob = Wait-JobStatus $failConfig $failedId "failed" 30
    Assert ($failedJob.job.attempts -eq 2) "failing command reaches max attempts"
    Stop-TrackedProcess $fail

    Write-Step "restart recovery: stale processing returns to queue and completes"
    $recoverySlowProc = Start-Printdog $recoverySlow $RecoveryPort "recovery-slow"
    $recoverySubmit = Invoke-PrintdogJson $recoverySlow @("submit", $pdf1, "--printer", "default", "--name", "recover-me", "--idempotency-key", "idem-recovery")
    $recoveryId = $recoverySubmit.job.id
    Wait-JobStatus $recoverySlow $recoveryId "printing" 20 | Out-Null
    Stop-TrackedProcess $recoverySlowProc
    Wait-PortFree $RecoveryPort
    Start-Sleep -Seconds 2
    $recoveryEnabledProc = Start-Printdog $recoveryEnabled $RecoveryPort "recovery-enabled"
    Wait-JobStatus $recoveryEnabled $recoveryId "completed" 20 | Out-Null
    $recoveryEvents = Get-JobEvents $recoveryEnabled $recoveryId
    Assert (@($recoveryEvents | Where-Object { $_.message -like "job recovered*" }).Count -eq 1) "stale job recovery event recorded"
    Stop-TrackedProcess $recoveryEnabledProc

    Write-Step "maintenance cleanup: service starts with redb-backed retention enabled"
    $maintenance = Start-Printdog $maintenanceConfig $MaintenancePort "maintenance"
    $maintenanceSubmit = Invoke-PrintdogJson $maintenanceConfig @("submit", $pdf1, "--printer", "default", "--name", "cleanup-me", "--idempotency-key", "idem-cleanup")
    $maintenanceId = $maintenanceSubmit.job.id
    Wait-JobStatus $maintenanceConfig $maintenanceId "completed" 20 | Out-Null
    $maintenanceJobDir = Join-Path $Root "maintenance\files\jobs\$maintenanceId"
    Assert (Test-Path $maintenanceJobDir) "maintenance leaves fresh terminal job files inside retention window"
    Stop-TrackedProcess $maintenance

    Write-Step "final database sanity"
    Assert (Test-Path (Join-Path $Root "dry\data\printdog.redb")) "redb database file exists"
    Assert ($dryCompletedCount -ge 8) "dry-run database has completed jobs"

    Write-Host ""
    Write-Host "ALL E2E CHECKS PASSED"
} finally {
    Stop-AllStarted
}
