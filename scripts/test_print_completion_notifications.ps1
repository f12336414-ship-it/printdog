param(
    [string]$PrintdogExe = "C:\printdog\printdog.exe",
    [int]$ServerPort = 18644,
    [int]$WebhookPort = 18743,
    [string]$OutDir = ""
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest
Add-Type -AssemblyName System.Net.Http

$Repo = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
if ([string]::IsNullOrWhiteSpace($OutDir)) {
    $stamp = Get-Date -Format "yyyyMMdd-HHmmss"
    $OutDir = Join-Path $Repo "target\test-runs\print-completion-notifications\$stamp"
}
$OutDir = [System.IO.Path]::GetFullPath($OutDir)
New-Item -ItemType Directory -Force -Path $OutDir | Out-Null

if (-not (Test-Path $PrintdogExe)) {
    $fallback = Join-Path $Repo "target\debug\printdog.exe"
    if (Test-Path $fallback) {
        $PrintdogExe = $fallback
    } else {
        throw "printdog.exe not found: $PrintdogExe"
    }
}
$PrintdogExe = (Resolve-Path $PrintdogExe).Path

$serverUrl = "http://127.0.0.1:$ServerPort"
$webhookUrl = "http://127.0.0.1:$WebhookPort/printdog/callback"
$secret = "printdog-test-secret"
$configPath = Join-Path $OutDir "printdog.toml"
$dbPath = (Join-Path $OutDir "printdog.redb").Replace("\", "/")
$storagePath = (Join-Path $OutDir "files").Replace("\", "/")
$stdoutPath = Join-Path $OutDir "printdog.stdout.log"
$stderrPath = Join-Path $OutDir "printdog.stderr.log"
$callbackPath = Join-Path $OutDir "webhook-request.json"
$callbackScriptPath = Join-Path $OutDir "webhook-server.cjs"
$callbackStdoutPath = Join-Path $OutDir "webhook.stdout.log"
$callbackStderrPath = Join-Path $OutDir "webhook.stderr.log"
$callbackReadyPath = Join-Path $OutDir "webhook-ready.txt"
$pdfPath = Join-Path $OutDir "callback-test.pdf"
$submitBodyPath = Join-Path $OutDir "submit-response.json"
$resultPath = Join-Path $OutDir "result.json"

$curl = Get-Command curl.exe -ErrorAction Stop
$node = Get-Command node.exe -ErrorAction Stop

@"
[server]
host = "127.0.0.1"
port = $ServerPort

[security]
require_auth = false

[database]
driver = "redb"
path = "$dbPath"

[storage]
driver = "local"
path = "$storagePath"

[queue]
driver = "redb"

[worker]
enabled = true
poll_interval_ms = 100
batch_size = 16
max_attempts = 3
processing_timeout_secs = 60

[print]
mode = "dry-run"
timeout_secs = 30
dry_run_delay_ms = 0

[webhook]
url = "$webhookUrl"
signing_secret = "$secret"
timeout_secs = 5
max_attempts = 3
poll_interval_ms = 250
batch_size = 16

[[printers]]
name = "default"
driver = "system"
enabled = true
"@ | Set-Content -Encoding UTF8 -Path $configPath

@"
%PDF-1.4
1 0 obj
<< /Type /Catalog /Pages 2 0 R >>
endobj
2 0 obj
<< /Type /Pages /Kids [3 0 R] /Count 1 >>
endobj
3 0 obj
<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>
endobj
trailer
<< /Root 1 0 R >>
%%EOF
"@ | Set-Content -Encoding ASCII -NoNewline -Path $pdfPath

function Wait-HttpOk([string]$Uri, [int]$TimeoutSeconds) {
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        try {
            $response = Invoke-WebRequest -UseBasicParsing -Uri $Uri -TimeoutSec 2
            if ($response.StatusCode -ge 200 -and $response.StatusCode -lt 300) {
                return
            }
        } catch {
            Start-Sleep -Milliseconds 200
        }
    }
    throw "Timed out waiting for $Uri"
}

function Wait-FileExists([string]$Path, [int]$TimeoutSeconds) {
    $deadline = (Get-Date).AddSeconds($TimeoutSeconds)
    while ((Get-Date) -lt $deadline) {
        if (Test-Path $Path) {
            return
        }
        Start-Sleep -Milliseconds 100
    }
    throw "Timed out waiting for $Path"
}

function Invoke-JsonGet([string]$Uri) {
    $body = & $curl.Source --noproxy "*" -sS -f $Uri
    if ($LASTEXITCODE -ne 0) {
        throw "GET failed for $Uri"
    }
    $body | ConvertFrom-Json
}

function ConvertTo-Hex([byte[]]$Bytes) {
    -join ($Bytes | ForEach-Object { $_.ToString("x2") })
}

$callbackProcess = $null
$daemon = $null

try {
    @'
const http = require("node:http");
const fs = require("node:fs");

const port = Number(process.argv[2]);
const outputPath = process.argv[3];
const readyPath = process.argv[4];

const server = http.createServer((req, res) => {
  const chunks = [];
  req.on("data", chunk => chunks.push(chunk));
  req.on("end", () => {
    const body = Buffer.concat(chunks).toString("utf8");
    const record = {
      received_at: new Date().toISOString(),
      request_line: `${req.method} ${req.url} HTTP/${req.httpVersion}`,
      headers: req.headers,
      body
    };
    fs.writeFileSync(outputPath, JSON.stringify(record, null, 2), "utf8");
    res.statusCode = 204;
    res.end(() => server.close(() => process.exit(0)));
  });
});

server.listen(port, "127.0.0.1", () => {
  fs.writeFileSync(readyPath, new Date().toISOString(), "utf8");
});
setTimeout(() => server.close(() => process.exit(2)), 30000);
'@ | Set-Content -Encoding UTF8 -Path $callbackScriptPath

    $callbackProcess = Start-Process `
        -FilePath $node.Source `
        -ArgumentList @($callbackScriptPath, "$WebhookPort", $callbackPath, $callbackReadyPath) `
        -WorkingDirectory $OutDir `
        -RedirectStandardOutput $callbackStdoutPath `
        -RedirectStandardError $callbackStderrPath `
        -PassThru `
        -WindowStyle Hidden
    Wait-FileExists $callbackReadyPath 10

    $previousRustLog = $env:RUST_LOG
    $previousNoProxy = $env:NO_PROXY
    $previousNoProxyLower = $env:no_proxy
    $env:RUST_LOG = "printdog=debug,tower_http=info"
    $env:NO_PROXY = "localhost,127.0.0.1"
    $env:no_proxy = "localhost,127.0.0.1"
    $daemon = Start-Process `
        -FilePath $PrintdogExe `
        -ArgumentList @("--config", $configPath, "serve") `
        -WorkingDirectory (Split-Path $PrintdogExe) `
        -RedirectStandardOutput $stdoutPath `
        -RedirectStandardError $stderrPath `
        -PassThru `
        -WindowStyle Hidden
    $env:RUST_LOG = $previousRustLog
    $env:NO_PROXY = $previousNoProxy
    $env:no_proxy = $previousNoProxyLower

    Wait-HttpOk "$serverUrl/health" 20

    $submitStatus = & $curl.Source `
        --noproxy "*" `
        -sS `
        -o $submitBodyPath `
        -w "%{http_code}" `
        -H "Expect:" `
        -F "printer=default" `
        -F "file=@$pdfPath;type=application/pdf" `
        "$serverUrl/jobs"
    if ($LASTEXITCODE -ne 0 -or $submitStatus -lt 200 -or $submitStatus -ge 300) {
        $submitBody = if (Test-Path $submitBodyPath) { Get-Content -Raw -Path $submitBodyPath } else { "" }
        throw "submit failed: http=$submitStatus body=$submitBody"
    }

    $submitBody = Get-Content -Raw -Path $submitBodyPath
    $submitJson = $submitBody | ConvertFrom-Json
    $jobId = [string]$submitJson.job.id
    if ([string]::IsNullOrWhiteSpace($jobId)) {
        throw "submit response did not include job.id: $submitBody"
    }

    $terminal = @("completed", "failed", "canceled")
    $queryResponse = $null
    $deadline = (Get-Date).AddSeconds(20)
    while ((Get-Date) -lt $deadline) {
        $queryResponse = Invoke-JsonGet "$serverUrl/jobs/$jobId"
        if ($terminal -contains [string]$queryResponse.job.status) {
            break
        }
        Start-Sleep -Milliseconds 250
    }
    if ($null -eq $queryResponse) {
        throw "query returned no response"
    }
    if ([string]$queryResponse.job.status -ne "completed") {
        throw "expected completed job, got $($queryResponse.job.status)"
    }

    $deadline = (Get-Date).AddSeconds(20)
    while ((Get-Date) -lt $deadline -and -not (Test-Path $callbackPath)) {
        Start-Sleep -Milliseconds 250
    }
    if (-not (Test-Path $callbackPath)) {
        throw "webhook callback was not received"
    }

    $callback = Get-Content -Raw -Path $callbackPath | ConvertFrom-Json
    $payload = $callback.body | ConvertFrom-Json
    if ([string]$payload.event -ne "completed") {
        throw "expected webhook event completed, got $($payload.event)"
    }
    if ([string]$payload.job.id -ne $jobId) {
        throw "webhook job id mismatch: expected $jobId got $($payload.job.id)"
    }
    if ([string]$payload.job.status -ne "completed") {
        throw "expected webhook job status completed, got $($payload.job.status)"
    }

    $signature = [string]$callback.headers.'x-printdog-signature'
    if ([string]::IsNullOrWhiteSpace($signature)) {
        throw "webhook signature header missing"
    }
    $sigParts = @{}
    foreach ($part in ($signature -split ",")) {
        $pieces = $part.Split("=", 2)
        if ($pieces.Length -eq 2) {
            $sigParts[$pieces[0]] = $pieces[1]
        }
    }
    if (-not $sigParts.ContainsKey("t") -or -not $sigParts.ContainsKey("v1")) {
        throw "webhook signature header has unexpected format: $signature"
    }
    $signedPayload = "$($sigParts["t"]).$($callback.body)"
    $hmac = [System.Security.Cryptography.HMACSHA256]::new([System.Text.Encoding]::UTF8.GetBytes($secret))
    $expectedSignature = ConvertTo-Hex $hmac.ComputeHash([System.Text.Encoding]::UTF8.GetBytes($signedPayload))
    $signatureValid = $expectedSignature -eq $sigParts["v1"]
    if (-not $signatureValid) {
        throw "webhook signature mismatch"
    }

    $result = [pscustomobject]@{
        ok = $true
        printdog_exe = $PrintdogExe
        server_url = $serverUrl
        webhook_url = $webhookUrl
        job_id = $jobId
        query_status = [string]$queryResponse.job.status
        query_completed_at = [string]$queryResponse.job.completed_at
        webhook_request_line = [string]$callback.request_line
        webhook_event = [string]$payload.event
        webhook_job_status = [string]$payload.job.status
        webhook_signature_valid = $signatureValid
        out_dir = $OutDir
    }
    $result | ConvertTo-Json -Depth 20 | Set-Content -Encoding UTF8 -Path $resultPath
    $result | ConvertTo-Json -Depth 20
} finally {
    if ($null -ne $daemon -and -not $daemon.HasExited) {
        Stop-Process -Id $daemon.Id -Force -ErrorAction SilentlyContinue
    }
    if ($null -ne $callbackProcess -and -not $callbackProcess.HasExited) {
        Stop-Process -Id $callbackProcess.Id -Force -ErrorAction SilentlyContinue
    }
}
