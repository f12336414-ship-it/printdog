<#
.SYNOPSIS
P3-6 v4 真机全功能 e2e（install → 真打印 → 落库校验 → 可选 uninstall）。

.DESCRIPTION
现有 scripts/e2e.ps1 的 v4 段是 mock filter（写 wire 帧直接进 pipe acceptor），
不覆盖 spooler → PrintFilterPipelineSvc → 真 filter DLL → pipe → daemon 的真链路。
本脚本把 P3-3 真机验收时人肉走过的那条链路自动化，配合 -SkipInstall / -CleanupAfter
让它既能首装首测，也能在日常 dogfood 改完代码后回归。

体例与 p1e4 / p2_2_verify 一致：

  §0 prerequisites         admin / rustc / pdfium.dll / testsigning
  §0.5 purge stale queue   Remove-PrintJob + spooler bounce if Error/Retained remains
                          （default ON, -KeepStaleQueue to opt out；上一次跑残留的
                          Error/Retained 会卡在 Position 1，挡住后续测试 job）
  §1 sanity (optional)     cargo fmt / cargo test --workspace / cargo build --release
                          （-SkipSanity 全跳；CI 不在这里跑 cargo，预期手动确认过）
  §2 install               scripts\v4_dev_install.ps1 -SkipBuild -ForceConfig
                          （-SkipInstall 跳；适合驱动已装好）
  §3 doctor                C:\printdog\printdog.exe driver doctor 期望 10 OK / 0 FAIL
                          （服务状态走 CIM 查询，非 admin 也能拿到；只有 testsigning
                            那项需要 admin，非 admin 期望 9 OK / 1 SKIP）
  §4 baseline              GET /jobs?limit=50，记下当前 job id 集合
  §5 print                 .NET PrintDocument 直接打到 "PrintDog V4"，不动默认打印机；
                          内容含本次 run 的 marker，方便事后从 metadata.json 反查
  §6 verify                轮询 /jobs，等到一个不在 baseline 里、status=completed 的 job
                          （默认超时 90s；可 -PrintTimeoutSec 调整）
  §7 cleanup (optional)    -CleanupAfter 才跑 v4_dev_uninstall.ps1（默认彻底清理）
                          默认保留装好的 v4 给后续 dogfood 用
  §8 report                target\p3_6-report-YYYY-MM-DD\P3_6_VERIFY_REPORT.md

每一步独立 log；失败不阻塞后续诊断步骤（除非依赖明确，如 §4-§6 依赖 §3 健康的 daemon）。

.PARAMETER ReportDir
显式指定报告目录；默认 target\p3_6-report-YYYY-MM-DD。

.PARAMETER PrinterName
v4 打印机名；默认 "PrintDog V4"（与 v4_dev_install.ps1 默认一致）。

.PARAMETER InstallDir
v4 daemon 安装目录；默认 C:\printdog（与 v4_dev_install.ps1 默认一致）。

.PARAMETER HealthUrl
daemon health/jobs endpoint base；默认 http://127.0.0.1:631。

.PARAMETER PrintTimeoutSec
§6 等新 job 进 completed 的超时秒数；默认 90。

.PARAMETER SkipSanity
跳过 §1（cargo fmt/test/build）。日常回归改完代码已 cargo test 通过时建议加。

.PARAMETER SkipInstall
跳过 §2。复跑或驱动已装好时用。

.PARAMETER SkipBuildInInstall
转发给 v4_dev_install.ps1 的 -SkipBuild（默认会传，保留显式参数以便日后切换）。

.PARAMETER CleanupAfter
§7 跑 v4_dev_uninstall.ps1（默认彻底清理）。默认不跑（保留 v4 给 dogfood）。

.PARAMETER KeepStaleQueue
跳过 §0.5 stale queue 清理。默认会清是因为上一次跑残留的 Error/Retained job 会卡
在 Position 1 让 spooler 永远在那个 retry 循环里出不来，新提交的 e2e probe 就被
queue 在 Position 2 永远跑不到 — 现象是 filter 只打到 ClassFactory::CreateInstance
就再无后续 log。需要保留卡住的 job 手动验证时再加这个开关。

.EXAMPLE
# 首装首测全流程
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_full_e2e.ps1

.EXAMPLE
# 驱动已装，回归改了 filter 之后重新跑 doctor + 真打印
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_full_e2e.ps1 -SkipSanity -SkipInstall
#>
param(
    [string]$ReportDir          = "",
    [string]$PrinterName        = "PrintDog V4",
    [string]$InstallDir         = "C:\printdog",
    [string]$HealthUrl          = "http://127.0.0.1:631",
    [int]$PrintTimeoutSec       = 90,
    [switch]$SkipSanity,
    [switch]$SkipInstall,
    [switch]$SkipBuildInInstall = $true,
    [switch]$CleanupAfter,
    [switch]$KeepStaleQueue
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

# -----------------------------------------------------------------------
# Setup
# -----------------------------------------------------------------------
$Repo = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$Today = (Get-Date).ToString("yyyy-MM-dd")
if (-not $ReportDir) {
    $ReportDir = Join-Path $Repo "target\p3_6-report-$Today"
}
if (-not (Test-Path $ReportDir)) {
    New-Item -ItemType Directory -Force -Path $ReportDir | Out-Null
}
$ReportDir = (Resolve-Path $ReportDir).Path

$repoTarget = (Resolve-Path (Join-Path $Repo "target")).Path
if (-not $ReportDir.StartsWith($repoTarget, [System.StringComparison]::OrdinalIgnoreCase)) {
    throw "Report dir must be under target/. Got: $ReportDir"
}

$script:Summary = New-Object System.Collections.ArrayList
function Add-Summary([string]$Section, [string]$Status, [string]$Note = "") {
    [void]$script:Summary.Add([pscustomobject]@{
        Section = $Section
        Status  = $Status
        Note    = $Note
    })
}

function Write-Step([string]$Title) {
    Write-Host ""
    Write-Host "============================================================"
    Write-Host "==> $Title"
    Write-Host "============================================================"
}

function Invoke-Logged([string]$LogName, [scriptblock]$Block) {
    $log = Join-Path $ReportDir $LogName
    "START $(Get-Date -Format o)" | Out-File -FilePath $log -Encoding utf8
    try {
        & $Block 2>&1 | Tee-Object -FilePath $log -Append
        $ok = ($LASTEXITCODE -eq 0 -or $null -eq $LASTEXITCODE)
        "END   $(Get-Date -Format o) exit=$LASTEXITCODE" | Out-File -FilePath $log -Append -Encoding utf8
        return $ok
    } catch {
        "EXCEPTION $($_ | Out-String)" | Out-File -FilePath $log -Append -Encoding utf8
        return $false
    }
}

function Resolve-PwshLauncher() {
    $candidates = @("pwsh.exe", "powershell.exe")
    foreach ($c in $candidates) {
        $cmd = Get-Command $c -ErrorAction SilentlyContinue
        if ($cmd) { return $cmd.Source }
    }
    throw "Neither pwsh.exe nor powershell.exe found"
}

# -----------------------------------------------------------------------
# §0 prerequisites
# -----------------------------------------------------------------------
Write-Step "§0 prerequisites"
$prereqLog = Join-Path $ReportDir "00_prereq.log"
$prereq = @()
$prereq += "report_dir = $ReportDir"
$prereq += "today = $Today"
$prereq += "repo = $Repo"
$prereq += "printer_name = $PrinterName"
$prereq += "install_dir = $InstallDir"
$prereq += "health_url = $HealthUrl"

$current = [Security.Principal.WindowsIdentity]::GetCurrent()
$principal = [Security.Principal.WindowsPrincipal]::new($current)
$script:IsAdmin = $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
$prereq += "admin = $script:IsAdmin"

$rustc = Get-Command rustc -ErrorAction SilentlyContinue
if ($rustc) {
    $prereq += "rustc = $($rustc.Source)"
    $prereq += "rustc_version = $(& rustc -V 2>&1)"
} else {
    # A clean target machine has no Rust toolchain. rustc is only needed
    # for the §1/§2 cargo builds; under -SkipSanity -SkipInstall it is not.
    # Set-StrictMode would throw on $rustc.Source if we dereferenced $null.
    $prereq += "rustc = (not found; only needed for §1/§2 cargo builds)"
}

$pdfiumRepo = Join-Path $Repo "target\release\pdfium.dll"
$prereq += "pdfium_dll_present = $(Test-Path $pdfiumRepo) ($pdfiumRepo)"

try {
    $bcd = & bcdedit /enum '{current}' 2>&1 | Out-String
    $tsLine = ($bcd -split "`n") | Where-Object { $_ -match "testsigning" } | Select-Object -First 1
    if ($tsLine) {
        $prereq += "bcdedit_testsigning = $($tsLine.Trim())"
    } else {
        $prereq += "bcdedit_testsigning = (line not found; bcdedit may need admin)"
    }
} catch {
    $prereq += "bcdedit_failed = $($_.Exception.Message)"
}

$prereq -join "`n" | Out-File -FilePath $prereqLog -Encoding utf8

$prereqStatus = if ($script:IsAdmin) { "OK" } else { "WARN" }
$prereqNote = if ($script:IsAdmin) {
    "admin; full doctor + install allowed"
} else {
    "non-admin; §2 install will be skipped; doctor will skip 2 checks"
}
Add-Summary "§0 prerequisites" $prereqStatus $prereqNote

# -----------------------------------------------------------------------
# §0.5 purge stale queue
#
# Why this exists: P3-6 first real-machine run got blocked because a
# successful job from a prior session left a spool entry in
# `Error, Printing, Retained` at queue position 1. The v4 filter wrote a
# valid frame to the daemon (job landed in SQLite), but it never wrote the
# spooler-facing IPrintWriteStream output that the v4 pipeline expects,
# so the spooler kept the spool file Retained and tried to retry it forever.
# Every retry loaded the DLL, called ClassFactory::CreateInstance, then
# the spooler aborted the retry before InitializeFilter (no input stream
# attached to a stale retained job). Any newly-submitted test print queued
# behind it and never ran. Symptom: filter log only shows
#   DllGetClassObject
#   ClassFactory::CreateInstance
# with nothing after, and the daemon sees no new frame.
#
# Fix: before every run, drop any pre-existing jobs on $PrinterName. Try
# the polite Remove-PrintJob first; if Error/Retained entries survive that,
# bounce the spooler service and delete %WINDIR%\System32\spool\PRINTERS\*
# (only safe on a dev box — that path is global to all printers).
# -----------------------------------------------------------------------
if ($KeepStaleQueue) {
    Add-Summary "§0.5 purge stale queue" "SKIP" "user passed -KeepStaleQueue"
} elseif (-not $script:IsAdmin) {
    Add-Summary "§0.5 purge stale queue" "SKIP" "no admin (Remove-PrintJob + spooler bounce need admin)"
} else {
    Write-Step "§0.5 purge stale queue"
    $purgeLog = Join-Path $ReportDir "00_5_queue_purge.log"
    "START $(Get-Date -Format o) printer=$PrinterName" | Out-File -FilePath $purgeLog -Encoding utf8

    function Get-V4QueueRows {
        try {
            $rows = Get-PrintJob -PrinterName $PrinterName -ErrorAction SilentlyContinue
            return @($rows)
        } catch {
            return @()
        }
    }

    $before = @(Get-V4QueueRows)
    "before_count=$($before.Count)" | Out-File -FilePath $purgeLog -Append -Encoding utf8
    if ($before.Count -gt 0) {
        $before | Format-List Id, JobStatus, DocumentName, SubmittedTime, Size |
            Out-File -FilePath $purgeLog -Append -Encoding utf8
    }

    $purgedSoft = $false
    $purgedHard = $false

    if ($before.Count -gt 0) {
        # Soft purge: Remove-PrintJob per row. This works for Normal /
        # Spooling but routinely fails for Error/Retained (spooler refuses
        # to drop a retained job that's still in retry). Swallow errors so
        # the loop runs to completion.
        foreach ($row in $before) {
            try {
                Remove-PrintJob -PrinterName $PrinterName -ID $row.Id -ErrorAction Stop
                "remove_print_job id=$($row.Id) ok" | Out-File -FilePath $purgeLog -Append -Encoding utf8
            } catch {
                "remove_print_job id=$($row.Id) failed: $($_.Exception.Message)" |
                    Out-File -FilePath $purgeLog -Append -Encoding utf8
            }
        }
        Start-Sleep -Seconds 3

        $afterSoft = @(Get-V4QueueRows)
        "after_soft_count=$($afterSoft.Count)" | Out-File -FilePath $purgeLog -Append -Encoding utf8
        if ($afterSoft.Count -gt 0) {
            $afterSoft | Format-List Id, JobStatus, DocumentName, SubmittedTime, Size |
                Out-File -FilePath $purgeLog -Append -Encoding utf8
        }
        $purgedSoft = ($afterSoft.Count -eq 0)

        if (-not $purgedSoft) {
            # Hard reset: bounce spooler and wipe the global queue dir.
            # Affects every printer on this box. Acceptable on a dev VM but
            # callers can opt out via -KeepStaleQueue.
            "hard_reset starting (Stop-Service Spooler -Force; wipe PRINTERS\*.shd/*.spl; Start-Service Spooler)" |
                Out-File -FilePath $purgeLog -Append -Encoding utf8
            try {
                Stop-Service Spooler -Force -ErrorAction Stop
                # Wait for full stop so the file handles release.
                $deadline = (Get-Date).AddSeconds(15)
                while ((Get-Date) -lt $deadline) {
                    $svc = Get-Service Spooler
                    if ($svc.Status -eq "Stopped") { break }
                    Start-Sleep -Milliseconds 250
                }

                $spoolDir = Join-Path $env:WINDIR "System32\spool\PRINTERS"
                if (Test-Path $spoolDir) {
                    Get-ChildItem $spoolDir -Include *.shd, *.spl -Force -ErrorAction SilentlyContinue |
                        ForEach-Object {
                            try {
                                Remove-Item $_.FullName -Force -ErrorAction Stop
                                "wiped $($_.FullName)" | Out-File -FilePath $purgeLog -Append -Encoding utf8
                            } catch {
                                "wipe failed $($_.FullName): $($_.Exception.Message)" |
                                    Out-File -FilePath $purgeLog -Append -Encoding utf8
                            }
                        }
                }

                Start-Service Spooler
                # Wait for spooler to start serving and for filter pipeline
                # service dependencies to come back.
                $deadline = (Get-Date).AddSeconds(15)
                while ((Get-Date) -lt $deadline) {
                    $svc = Get-Service Spooler
                    if ($svc.Status -eq "Running") { break }
                    Start-Sleep -Milliseconds 250
                }
                Start-Sleep -Seconds 2

                $afterHard = @(Get-V4QueueRows)
                "after_hard_count=$($afterHard.Count)" | Out-File -FilePath $purgeLog -Append -Encoding utf8
                if ($afterHard.Count -gt 0) {
                    $afterHard | Format-List Id, JobStatus, DocumentName, SubmittedTime, Size |
                        Out-File -FilePath $purgeLog -Append -Encoding utf8
                }
                $purgedHard = ($afterHard.Count -eq 0)
            } catch {
                "hard_reset exception: $($_ | Out-String)" |
                    Out-File -FilePath $purgeLog -Append -Encoding utf8
            }
        }
    }

    "END   $(Get-Date -Format o)" | Out-File -FilePath $purgeLog -Append -Encoding utf8

    if ($before.Count -eq 0) {
        Add-Summary "§0.5 purge stale queue" "OK" "queue empty; nothing to purge"
    } elseif ($purgedSoft) {
        Add-Summary "§0.5 purge stale queue" "OK" "$($before.Count) job(s) removed via Remove-PrintJob"
    } elseif ($purgedHard) {
        Add-Summary "§0.5 purge stale queue" "OK" "$($before.Count) job(s) removed (required spooler bounce)"
    } else {
        Add-Summary "§0.5 purge stale queue" "FAIL" "could not drain queue; see 00_5_queue_purge.log"
    }
}

# -----------------------------------------------------------------------
# §1 sanity (optional)
# -----------------------------------------------------------------------
if ($SkipSanity) {
    Add-Summary "§1 sanity" "SKIP" "user passed -SkipSanity"
} else {
    Write-Step "§1 sanity (cargo fmt / test / build)"

    $fmtOk = Invoke-Logged "01_fmt.log" {
        Push-Location $Repo
        try { & cargo fmt --all -- --check } finally { Pop-Location }
    }
    Add-Summary "§1.1 cargo fmt --check" $(if ($fmtOk) { "OK" } else { "FAIL" }) "log: 01_fmt.log"

    $testOk = Invoke-Logged "01_cargo_test.log" {
        Push-Location $Repo
        try { & cargo test --workspace } finally { Pop-Location }
    }
    Add-Summary "§1.2 cargo test --workspace" $(if ($testOk) { "OK" } else { "FAIL" }) "log: 01_cargo_test.log"

    $buildOk = Invoke-Logged "01_cargo_build.log" {
        Push-Location $Repo
        try { & cargo build --release -p printdog -p printdog-filter } finally { Pop-Location }
    }
    Add-Summary "§1.3 cargo build --release" $(if ($buildOk) { "OK" } else { "FAIL" }) "log: 01_cargo_build.log"
}

# -----------------------------------------------------------------------
# §2 install
# -----------------------------------------------------------------------
if ($SkipInstall) {
    Add-Summary "§2 v4_dev_install" "SKIP" "user passed -SkipInstall"
} elseif (-not $script:IsAdmin) {
    Add-Summary "§2 v4_dev_install" "SKIP" "no admin (re-run elevated to install)"
} else {
    Write-Step "§2 v4_dev_install.ps1"

    $launcher = Resolve-PwshLauncher
    $installScript = Join-Path $Repo "scripts\v4_dev_install.ps1"
    $installArgs = @(
        "-NoProfile", "-ExecutionPolicy", "Bypass",
        "-File", $installScript,
        "-PrinterName", $PrinterName,
        "-InstallDir", $InstallDir,
        "-ForceConfig"
    )
    if ($SkipBuildInInstall) { $installArgs += "-SkipBuild" }

    $installOk = Invoke-Logged "02_v4_install.log" {
        & $launcher @installArgs
    }
    Add-Summary "§2 v4_dev_install.ps1" $(if ($installOk) { "OK" } else { "FAIL" }) "log: 02_v4_install.log"

    if ($installOk) {
        Invoke-Logged "02_get_printer.log" {
            & Get-Printer -Name $PrinterName -ErrorAction SilentlyContinue | Format-List *
        } | Out-Null
    }
}

# -----------------------------------------------------------------------
# §3 doctor
# -----------------------------------------------------------------------
Write-Step "§3 driver doctor"

$installedExe = Join-Path $InstallDir "printdog.exe"
$installedConfig = Join-Path $InstallDir "printdog.toml"

if (-not (Test-Path $installedExe)) {
    Add-Summary "§3 driver doctor" "FAIL" "missing $installedExe (install did not run or failed)"
} else {
    $doctorLog = Join-Path $ReportDir "03_doctor.log"
    "START $(Get-Date -Format o)" | Out-File -FilePath $doctorLog -Encoding utf8
    try {
        $doctorOutput = & $installedExe --config $installedConfig driver doctor --printer-name $PrinterName 2>&1
        $doctorOutput | Out-File -FilePath $doctorLog -Append -Encoding utf8
        $doctorExit = $LASTEXITCODE
        "END   $(Get-Date -Format o) exit=$doctorExit" | Out-File -FilePath $doctorLog -Append -Encoding utf8

        $joined = $doctorOutput -join "`n"
        # doctor renders tags with `[{:<4}] message`, so OK shows as "[OK  ]" but
        # FAIL / SKIP have no trailing pad. Match the tag with optional inner
        # whitespace so all three are counted.
        $okCount   = ([regex]::Matches($joined, "(?im)^\s*\[OK\s*\]")).Count
        $failCount = ([regex]::Matches($joined, "(?im)^\s*\[FAIL\s*\]")).Count
        $skipCount = ([regex]::Matches($joined, "(?im)^\s*\[SKIP\s*\]")).Count
        # Fall back to the trailing summary line if the per-line scan misses for
        # some reason (e.g. unexpected locale wrapping); it's emitted by the
        # same render code so it can't disagree with the tag count above.
        $summaryMatch = [regex]::Match($joined, "(?im)^\s*Summary:\s*(\d+)\s+OK,\s*(\d+)\s+FAIL")
        if ($summaryMatch.Success) {
            $sumOk = [int]$summaryMatch.Groups[1].Value
            $sumFail = [int]$summaryMatch.Groups[2].Value
            if ($okCount -lt $sumOk) { $okCount = $sumOk }
            if ($failCount -lt $sumFail) { $failCount = $sumFail }
        }
        $note = "ok=$okCount fail=$failCount skip=$skipCount exit=$doctorExit"

        $expectedOk = if ($script:IsAdmin) { 10 } else { 8 }
        $coveredCount = $okCount + $skipCount
        $status = "FAIL"
        if ($failCount -eq 0 -and $coveredCount -ge $expectedOk) { $status = "OK" }
        elseif ($failCount -eq 0) { $status = "WARN" }

        Add-Summary "§3 driver doctor" $status "$note (expected ok+skip>=$expectedOk)"
    } catch {
        "EXCEPTION $($_ | Out-String)" | Out-File -FilePath $doctorLog -Append -Encoding utf8
        Add-Summary "§3 driver doctor" "FAIL" "exception; see 03_doctor.log"
    }
}

# -----------------------------------------------------------------------
# §4 baseline jobs
# -----------------------------------------------------------------------
Write-Step "§4 baseline jobs"

function Get-JobList([string]$BaseUrl) {
    $url = "$BaseUrl/jobs?limit=50"
    $resp = Invoke-RestMethod -Uri $url -Method Get -TimeoutSec 10
    if ($null -ne $resp -and ($resp.PSObject.Properties.Name -contains "jobs")) {
        return @($resp.jobs)
    }
    return @()
}

$baselineIds = @()
$baselineOk = $false
try {
    $health = Invoke-RestMethod -Uri "$HealthUrl/health" -Method Get -TimeoutSec 5
    "$($health | ConvertTo-Json -Depth 4)" | Out-File -FilePath (Join-Path $ReportDir "04_health.log") -Encoding utf8

    $baseline = Get-JobList $HealthUrl
    $baselineIds = @($baseline | ForEach-Object { $_.id })
    $baseline | ConvertTo-Json -Depth 6 | Out-File -FilePath (Join-Path $ReportDir "04_baseline_jobs.json") -Encoding utf8
    $baselineOk = $true
    Add-Summary "§4 baseline jobs" "OK" "$($baselineIds.Count) jobs in baseline"
} catch {
    "EXCEPTION $($_ | Out-String)" | Out-File -FilePath (Join-Path $ReportDir "04_baseline_jobs.err") -Encoding utf8
    Add-Summary "§4 baseline jobs" "FAIL" "daemon /health or /jobs unreachable at $HealthUrl"
}

# -----------------------------------------------------------------------
# §5 print via .NET PrintDocument
# -----------------------------------------------------------------------
Write-Step "§5 print (.NET PrintDocument → '$PrinterName')"

$marker = "PrintDog V4 e2e $((Get-Date).ToString('o')) $([guid]::NewGuid().ToString('N'))"
$markerFile = Join-Path $ReportDir "05_marker.txt"
$marker | Out-File -FilePath $markerFile -Encoding utf8

$printOk = $false
$printPageFiredFile = Join-Path $ReportDir "05_printpage_fired.txt"
$printQueueLog = Join-Path $ReportDir "05_print_queue.log"
if (-not $baselineOk) {
    Add-Summary "§5 .NET PrintDocument" "SKIP" "baseline failed; would not be able to attribute new job"
} else {
    $printLog = Join-Path $ReportDir "05_print.log"
    "START $(Get-Date -Format o) marker=$marker" | Out-File -FilePath $printLog -Encoding utf8
    try {
        Add-Type -AssemblyName System.Drawing
        $doc = New-Object System.Drawing.Printing.PrintDocument
        $doc.PrinterSettings.PrinterName = $PrinterName
        if (-not $doc.PrinterSettings.IsValid) {
            throw "Printer '$PrinterName' is not installed or not valid"
        }
        # Force the synchronous controller; the default in a Windows Forms host
        # is PrintControllerWithStatusDialog which can drop the page if no
        # dialog parent exists. StandardPrintController is fine for headless.
        $doc.PrintController = New-Object System.Drawing.Printing.StandardPrintController

        # Put state where the handler can see it. PowerShell scriptblock
        # delegates capture the enclosing scope (the script), so $script:*
        # references survive the cross-thread invocation .NET does for
        # PrintPage. Also: use a side-effect file as positive proof the
        # handler actually fired — first-run debugging showed PRINTED logged
        # but no frame ever reached the daemon, and we need to disambiguate
        # "handler never fired (empty job)" from "filter / pipe broke".
        $script:PrintMarker = $marker
        $script:PrintFiredFile = $printPageFiredFile

        $printPage = [System.Drawing.Printing.PrintPageEventHandler] {
            param($s, $e)
            try {
                "FIRED $(Get-Date -Format o)" | Out-File -FilePath $script:PrintFiredFile -Encoding utf8 -Append
            } catch {}
            $font = New-Object System.Drawing.Font("Arial", 12)
            try {
                $e.Graphics.DrawString("PrintDog V4 — automated e2e probe", $font, [System.Drawing.Brushes]::Black, 50, 50)
                $e.Graphics.DrawString("Time: $((Get-Date).ToString('o'))", $font, [System.Drawing.Brushes]::Black, 50, 80)
                $e.Graphics.DrawString("Marker: $($script:PrintMarker)", $font, [System.Drawing.Brushes]::Black, 50, 110)
                $e.HasMorePages = $false
            } finally {
                $font.Dispose()
            }
        }
        $doc.add_PrintPage($printPage)
        $doc.DocumentName = "PrintDog V4 e2e probe"
        $doc.Print()
        $doc.Dispose()
        "PRINTED $(Get-Date -Format o)" | Out-File -FilePath $printLog -Append -Encoding utf8
        $printOk = $true

        $fired = Test-Path $printPageFiredFile
        $note = if ($fired) {
            "marker in 05_marker.txt; PrintPage fired (05_printpage_fired.txt)"
        } else {
            "marker in 05_marker.txt; WARN PrintPage NEVER fired — job was empty"
        }
        Add-Summary "§5 .NET PrintDocument" "OK" $note

        # Snapshot the spooler queue immediately — a job stuck here (Error /
        # Paused / Spooling) means the issue is between PrintDocument and the
        # filter pipeline. An empty queue means the spooler already handed it
        # off (success path), so any failure must be downstream.
        try {
            $queueRows = Get-PrintJob -PrinterName $PrinterName -ErrorAction SilentlyContinue
            if ($queueRows) {
                $queueRows | Format-List * | Out-File -FilePath $printQueueLog -Encoding utf8
            } else {
                "(no jobs in spooler queue for $PrinterName at $(Get-Date -Format o))" |
                    Out-File -FilePath $printQueueLog -Encoding utf8
            }
        } catch {
            "Get-PrintJob threw: $($_.Exception.Message)" |
                Out-File -FilePath $printQueueLog -Encoding utf8
        }
    } catch {
        "EXCEPTION $($_ | Out-String)" | Out-File -FilePath $printLog -Append -Encoding utf8
        Add-Summary "§5 .NET PrintDocument" "FAIL" "log: 05_print.log"
    }
}

# -----------------------------------------------------------------------
# §6 verify new job lands as completed
# -----------------------------------------------------------------------
Write-Step "§6 verify new job (timeout ${PrintTimeoutSec}s)"

$newJob = $null
if (-not $printOk) {
    Add-Summary "§6 verify new job" "SKIP" "§5 did not print"
} else {
    $verifyLog = Join-Path $ReportDir "06_verify.log"
    "START $(Get-Date -Format o)" | Out-File -FilePath $verifyLog -Encoding utf8

    $deadline = (Get-Date).AddSeconds($PrintTimeoutSec)
    $sawNew = $null
    while ((Get-Date) -lt $deadline) {
        try {
            $current = Get-JobList $HealthUrl
        } catch {
            "poll error: $($_.Exception.Message)" | Out-File -FilePath $verifyLog -Append -Encoding utf8
            Start-Sleep -Milliseconds 1500
            continue
        }
        $candidate = $current | Where-Object { $baselineIds -notcontains $_.id } | Select-Object -First 1
        if ($candidate) {
            "saw_new_job $(Get-Date -Format o) id=$($candidate.id) status=$($candidate.status)" |
                Out-File -FilePath $verifyLog -Append -Encoding utf8
            if (-not $sawNew) { $sawNew = $candidate }
            if ($candidate.status -in @("completed", "failed", "canceled")) {
                $newJob = $candidate
                break
            }
        }
        Start-Sleep -Milliseconds 1500
    }
    "END   $(Get-Date -Format o)" | Out-File -FilePath $verifyLog -Append -Encoding utf8

    if ($newJob -and $newJob.status -eq "completed") {
        $newJob | ConvertTo-Json -Depth 6 |
            Out-File -FilePath (Join-Path $ReportDir "06_new_job.json") -Encoding utf8
        Add-Summary "§6 verify new job" "OK" "id=$($newJob.id) status=completed"
    } else {
        # Anything other than a clean completed job means the link was broken.
        # Snapshot every node along the chain so the next investigation
        # doesn't need a second run to figure out where it broke.
        $fired = Test-Path $printPageFiredFile
        $diagDir = Join-Path $ReportDir "06_diag"
        New-Item -ItemType Directory -Force -Path $diagDir | Out-Null

        try {
            Get-PrintJob -PrinterName $PrinterName -ErrorAction SilentlyContinue |
                Format-List * | Out-File -FilePath (Join-Path $diagDir "print_queue.log") -Encoding utf8
        } catch {
            "Get-PrintJob: $($_.Exception.Message)" |
                Out-File -FilePath (Join-Path $diagDir "print_queue.log") -Encoding utf8
        }

        try {
            # tracing-appender's DAILY rotation appends `.YYYY-MM-DD` to the
            # prefix (e.g. `filter.2026-05-16`), so an earlier "filter-*" glob
            # silently missed them. Look at every file in the directory and
            # pick the most recently modified one; if none match the prefix,
            # we still record what *is* there so the report doesn't lie about
            # the filter being silent when it might just be a glob mismatch.
            $filterDir = Join-Path $env:ProgramData "PrintDog\filter"
            $listingPath = Join-Path $diagDir "filter_log_dir_listing.log"
            if (Test-Path $filterDir) {
                $entries = Get-ChildItem $filterDir -Force -ErrorAction SilentlyContinue
                if ($entries) {
                    $entries | Format-Table FullName, Length, LastWriteTime -AutoSize |
                        Out-File -FilePath $listingPath -Encoding utf8
                } else {
                    "(directory exists but is empty)" |
                        Out-File -FilePath $listingPath -Encoding utf8
                }

                $latest = $entries |
                    Where-Object { $_.PSIsContainer -eq $false } |
                    Sort-Object LastWriteTime -Descending |
                    Select-Object -First 1
                if ($latest) {
                    Copy-Item $latest.FullName (Join-Path $diagDir "filter_log_tail.log") -ErrorAction SilentlyContinue
                    Get-Content $latest.FullName -Tail 200 -ErrorAction SilentlyContinue |
                        Out-File -FilePath (Join-Path $diagDir "filter_log_tail200.log") -Encoding utf8
                } else {
                    "(no log files under $filterDir — see filter_log_dir_listing.log)" |
                        Out-File -FilePath (Join-Path $diagDir "filter_log_tail.log") -Encoding utf8
                }
            } else {
                "($filterDir does not exist — tracing_init never reached the file-sink branch)" |
                    Out-File -FilePath $listingPath -Encoding utf8
                "($filterDir does not exist)" |
                    Out-File -FilePath (Join-Path $diagDir "filter_log_tail.log") -Encoding utf8
            }
        } catch {
            "filter log dump threw: $($_.Exception.Message)" |
                Out-File -FilePath (Join-Path $diagDir "filter_log_tail.log") -Encoding utf8
        }

        try {
            $daemonLog = Join-Path $InstallDir "logs\printdog.log"
            if (Test-Path $daemonLog) {
                Get-Content $daemonLog -Tail 200 |
                    Out-File -FilePath (Join-Path $diagDir "daemon_log_tail200.log") -Encoding utf8
            } else {
                "($daemonLog missing)" |
                    Out-File -FilePath (Join-Path $diagDir "daemon_log_tail200.log") -Encoding utf8
            }
        } catch {
            "daemon log dump threw: $($_.Exception.Message)" |
                Out-File -FilePath (Join-Path $diagDir "daemon_log_tail200.log") -Encoding utf8
        }

        try {
            Get-WinEvent -ProviderName "Microsoft-Windows-PrintService" -MaxEvents 50 -ErrorAction SilentlyContinue |
                Format-List TimeCreated, Id, LevelDisplayName, Message |
                Out-File -FilePath (Join-Path $diagDir "printservice_events.log") -Encoding utf8
        } catch {
            "Get-WinEvent PrintService: $($_.Exception.Message)" |
                Out-File -FilePath (Join-Path $diagDir "printservice_events.log") -Encoding utf8
        }

        $hint = if (-not $fired) {
            "PrintPage NEVER fired — empty job; .NET delegate didn't run"
        } else {
            "PrintPage fired but daemon saw nothing — break is between spooler and pipe; see 06_diag/"
        }

        if ($newJob) {
            Add-Summary "§6 verify new job" "FAIL" "id=$($newJob.id) status=$($newJob.status) (expected completed). $hint"
        } elseif ($sawNew) {
            Add-Summary "§6 verify new job" "FAIL" "saw id=$($sawNew.id) but did not reach terminal status within ${PrintTimeoutSec}s. $hint"
        } else {
            Add-Summary "§6 verify new job" "FAIL" "no new job appeared within ${PrintTimeoutSec}s. $hint"
        }
    }
}

# -----------------------------------------------------------------------
# §7 cleanup (optional)
# -----------------------------------------------------------------------
if ($CleanupAfter) {
    Write-Step "§7 v4_dev_uninstall (full cleanup)"
    if (-not $script:IsAdmin) {
        Add-Summary "§7 v4_dev_uninstall" "SKIP" "no admin"
    } else {
        $launcher = Resolve-PwshLauncher
        $uninstallScript = Join-Path $Repo "scripts\v4_dev_uninstall.ps1"
        $uninstallArgs = @(
            "-NoProfile", "-ExecutionPolicy", "Bypass",
            "-File", $uninstallScript,
            "-PrinterName", $PrinterName,
            "-InstallDir", $InstallDir,
            "-NoSelfElevate"
        )
        $uninstallOk = Invoke-Logged "07_v4_uninstall.log" {
            & $launcher @uninstallArgs
        }
        Add-Summary "§7 v4_dev_uninstall" $(if ($uninstallOk) { "OK" } else { "FAIL" }) "log: 07_v4_uninstall.log"
    }
} else {
    Add-Summary "§7 v4_dev_uninstall" "SKIP" "default: keep install (pass -CleanupAfter to remove)"
}

# -----------------------------------------------------------------------
# Report
# -----------------------------------------------------------------------
$reportPath = Join-Path $ReportDir "P3_6_VERIFY_REPORT.md"
$lines = @()
$lines += "# P3-6 v4 Full E2E Verification Report"
$lines += ""
$lines += "Generated: $(Get-Date -Format o)"
$lines += "Repo:      $Repo"
$lines += "Report:    $ReportDir"
$lines += "Printer:   $PrinterName"
$lines += "InstallDir:$InstallDir"
$lines += "HealthUrl: $HealthUrl"
$lines += "Admin:     $script:IsAdmin"
$lines += ""
$lines += "| Section | Status | Note |"
$lines += "|---------|--------|------|"
foreach ($row in $Summary) {
    $lines += "| $($row.Section) | $($row.Status) | $($row.Note) |"
}
$lines += ""
$lines += "## Marker"
$lines += ""
$lines += "Print payload contains the marker below. Cross-check against `$InstallDir\data\files\jobs\<id>\metadata.json` if needed."
$lines += ""
$lines += '```'
$lines += $marker
$lines += '```'
$lines | Out-File -FilePath $reportPath -Encoding utf8

Write-Host ""
Write-Host "==> Report at: $reportPath"
$Summary | Format-Table -AutoSize
