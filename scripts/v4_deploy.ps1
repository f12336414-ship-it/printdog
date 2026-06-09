<#
.SYNOPSIS
printdog v4 — 一键部署测试应用（自动 UAC 提权 + 安装 + 冒烟自测）。

.DESCRIPTION
给 P3-7 dogfood 用。一条命令（或在资源管理器里右键“使用 PowerShell 运行”）
即可完成整套部署：

  1. 自动 UAC 提权 —— 不需要你先手动开管理员 PowerShell。
  2. 调用 scripts\v4_dev_install.ps1：
     编译 filter → 装 v4 驱动 → 装 daemon + 注册开机自启 + 启动并等 /health=ok。
  3. 若本次安装刚开启 Windows 测试签名模式：提示重启；重启后再跑一次本脚本
     即可完成剩下的部署 + 自测（脚本是幂等的，可反复跑）。
  4. 否则调用 scripts\v4_full_e2e.ps1 -SkipSanity -SkipInstall 做冒烟自测：
     driver doctor 自检 + 真打印一份探针文档 + 校验落库。
  5. 解析自测报告，打印一目了然的成功 / 失败总结。

改完 filter 代码后想重新部署，直接再跑一次本脚本即可。

.PARAMETER SkipSmokeTest
只装，不跑冒烟自测。验证留给之后手动跑 v4_full_e2e.ps1。

.PARAMETER ForceConfig
重写 C:\printdog\printdog.toml。默认保留现有配置，避免覆盖用户手工设置的
`[capture] pdf_dir/log_dir`。

.PARAMETER PrinterName
要创建/验证的 v4 打印机队列名。默认 "PrintDog V4"。

.PARAMETER CapturePdfDir
业务 PDF 输出目录。传入后会写入 C:\printdog\printdog.toml 的 [capture].pdf_dir。

.PARAMETER PortName
要创建/复用的本地端口名。默认 "PRINTDOGV4PORT"。

.PARAMETER Port
daemon HTTP/admin 端口。默认 631。

.PARAMETER Relaunched
内部参数：标记本进程是 UAC 提权后新开的副本，结束时暂停窗口让你看清结果。
正常使用不要手动传这个参数。

.PARAMETER NoOpenAdmin
安装成功后不自动打开本机管理页。用于静默部署或自动化测试。

.EXAMPLE
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_deploy.ps1
#>
param(
    [switch]$SkipSmokeTest,
    [switch]$ForceConfig,
    [string]$PrinterName = "PrintDog V4",
    [string]$CapturePdfDir = "",
    [string]$PortName = "PRINTDOGV4PORT",
    [int]$Port = 631,
    [switch]$NoOpenAdmin,
    [switch]$Relaunched
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

$RepoRoot = Split-Path -Parent $PSScriptRoot

# -----------------------------------------------------------------------
# UAC 自提权
# -----------------------------------------------------------------------
function Test-Admin {
    $id = [Security.Principal.WindowsIdentity]::GetCurrent()
    $principal = [Security.Principal.WindowsPrincipal]::new($id)
    return $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
}

function Join-ProcessArguments([string[]]$Args) {
    $quoted = foreach ($arg in $Args) {
        $value = [string]$arg
        if ($value -match '[\s"]') {
            '"' + $value.Replace('"', '\"') + '"'
        } else {
            $value
        }
    }
    return ($quoted -join " ")
}

if (-not (Test-Admin)) {
    Write-Host "需要管理员权限，正在请求 UAC 提权（会弹一个确认框）..." -ForegroundColor Yellow
    $argList = @(
        "-NoProfile", "-ExecutionPolicy", "Bypass",
        "-File", $PSCommandPath, "-Relaunched"
    )
    if ($SkipSmokeTest) { $argList += "-SkipSmokeTest" }
    if ($ForceConfig) { $argList += "-ForceConfig" }
    if ($NoOpenAdmin) { $argList += "-NoOpenAdmin" }
    $argList += "-PrinterName"
    $argList += $PrinterName
    if (-not [string]::IsNullOrWhiteSpace($CapturePdfDir)) {
        $argList += "-CapturePdfDir"
        $argList += $CapturePdfDir
    }
    $argList += "-PortName"
    $argList += $PortName
    $argList += "-Port"
    $argList += $Port
    try {
        Start-Process -FilePath "powershell.exe" -ArgumentList (Join-ProcessArguments $argList) -Verb RunAs | Out-Null
    } catch {
        Write-Host "UAC 提权被取消或失败：$($_.Exception.Message)" -ForegroundColor Red
        exit 1
    }
    Write-Host "已在新的管理员窗口继续，本窗口可以关闭。"
    exit 0
}

# 提权后的副本结束时暂停，避免窗口一闪而过看不到结果。
function Stop-Here([int]$code) {
    if ($Relaunched) {
        Write-Host ""
        Read-Host "按回车键关闭此窗口"
    }
    exit $code
}

function Open-AdminPage {
    if ($NoOpenAdmin) { return }
    $url = "http://127.0.0.1:$Port/admin/"
    Write-Host "==> 打开本机管理页: $url" -ForegroundColor Cyan
    try {
        Start-Process -FilePath $url -ErrorAction Stop | Out-Null
    } catch {
        Write-Warning "无法自动打开管理页：$($_.Exception.Message)。请手动打开 $url"
    }
}

# -----------------------------------------------------------------------
# 部署
# -----------------------------------------------------------------------
Write-Host ""
Write-Host "================ printdog v4 一键部署 ================" -ForegroundColor Cyan
Write-Host " 仓库:     $RepoRoot"
Write-Host " 打印机:   $PrinterName"
Write-Host " 冒烟自测: $(if ($SkipSmokeTest) { '跳过 (-SkipSmokeTest)' } else { '启用' })"
Write-Host " 配置:     $(if ($ForceConfig) { '重写 (-ForceConfig)' } else { '保留现有配置' })"
Write-Host "======================================================" -ForegroundColor Cyan
Write-Host ""

Set-Location $RepoRoot

# 干净测试机上没有 cargo 产物目录；v4_full_e2e.ps1 起手会 Resolve-Path target\，
# 不存在就抛错。预签名部署不需要编译，这里先把空目录补上。
$targetDir = Join-Path $RepoRoot "target"
if (-not (Test-Path $targetDir)) {
    New-Item -ItemType Directory -Force -Path $targetDir | Out-Null
}

function Get-TestSigningEnabled {
    # bcdedit 只在 testsigning 被设置过时才显示这一行；值显示为 Yes / No。
    $out = & bcdedit /enum '{current}' 2>$null
    $line = $out | Where-Object { $_ -match '^\s*testsigning\s' }
    return [bool]($line -and ($line -match 'Yes'))
}

$tsBefore = Get-TestSigningEnabled

# 1) 安装：编译 filter + 装 v4 驱动 + 装 daemon。
Write-Host "==> [1/3] 安装 v4 驱动 + daemon (v4_dev_install.ps1)" -ForegroundColor Cyan
$installScript = Join-Path $PSScriptRoot "v4_dev_install.ps1"
$installArgs = @(
    "-NoProfile", "-ExecutionPolicy", "Bypass",
    "-File", $installScript,
    "-PrinterName", $PrinterName,
    "-PortName", $PortName,
    "-Port", $Port
)
if (-not [string]::IsNullOrWhiteSpace($CapturePdfDir)) {
    $installArgs += "-CapturePdfDir"
    $installArgs += $CapturePdfDir
}
if ($ForceConfig) { $installArgs += "-ForceConfig" }
$installArgs += "-NoOpenAdmin"
& powershell.exe @installArgs
$installExit = $LASTEXITCODE
if ($installExit -ne 0) {
    Write-Host ""
    Write-Host "[失败] 安装失败 (exit=$installExit)。上方有 v4_dev_install.ps1 的报错详情。" -ForegroundColor Red
    Stop-Here 1
}
Write-Host "[OK] 安装步骤完成。" -ForegroundColor Green
Open-AdminPage

# 2) 测试签名刚开启 → 必须重启后才能继续。
$tsAfter = Get-TestSigningEnabled
if ((-not $tsBefore) -and $tsAfter) {
    Write-Host ""
    Write-Host "======================================================" -ForegroundColor Yellow
    Write-Host " [!] 本次安装刚刚开启了 Windows 测试签名模式。" -ForegroundColor Yellow
    Write-Host "     v4 驱动在重启之前不会真正生效。" -ForegroundColor Yellow
    Write-Host ""
    Write-Host "     下一步：重启电脑，然后再运行一次本脚本" -ForegroundColor Yellow
    Write-Host "     (scripts\v4_deploy.ps1)，它会自动跳过已完成的步骤" -ForegroundColor Yellow
    Write-Host "     并继续做冒烟自测。" -ForegroundColor Yellow
    Write-Host "======================================================" -ForegroundColor Yellow
    Stop-Here 0
}

# 3) 冒烟自测。
if ($SkipSmokeTest) {
    Write-Host ""
    Write-Host "==> 已跳过冒烟自测 (-SkipSmokeTest)。"
    Write-Host "    手动验证: powershell -File scripts\v4_full_e2e.ps1 -PrinterName `"$PrinterName`" -SkipSanity -SkipInstall"
    Write-Host ""
    Write-Host "[OK] 部署完成。$PrinterName 已就绪。" -ForegroundColor Green
    Stop-Here 0
}

Write-Host ""
Write-Host "==> [2/3] 冒烟自测 (v4_full_e2e.ps1 -SkipSanity -SkipInstall)" -ForegroundColor Cyan
$stamp = Get-Date -Format "yyyyMMdd-HHmmss"
$reportDir = Join-Path $RepoRoot "target\v4-deploy-report-$stamp"
$e2eScript = Join-Path $PSScriptRoot "v4_full_e2e.ps1"
& powershell.exe -NoProfile -ExecutionPolicy Bypass -File $e2eScript `
    -PrinterName $PrinterName -SkipSanity -SkipInstall -ReportDir $reportDir

Write-Host ""
Write-Host "==> [3/3] 检查自测结果" -ForegroundColor Cyan
$reportPath = Join-Path $reportDir "P3_6_VERIFY_REPORT.md"
if (-not (Test-Path $reportPath)) {
    Write-Host "[失败] 冒烟自测没有生成报告：$reportPath" -ForegroundColor Red
    Write-Host "       v4_full_e2e.ps1 可能在生成报告前就异常退出，回看上方输出。" -ForegroundColor Red
    Stop-Here 1
}

# v4_full_e2e.ps1 把每段结果写进报告表格，不靠退出码；这里解析报告找 FAIL 行。
$reportLines = Get-Content $reportPath
$failRows = @($reportLines | Where-Object { $_ -cmatch '\| FAIL \|' })

if ($failRows.Count -gt 0) {
    Write-Host ""
    Write-Host "======================================================" -ForegroundColor Red
    Write-Host " [失败] 冒烟自测有 $($failRows.Count) 个失败项：" -ForegroundColor Red
    foreach ($row in $failRows) { Write-Host "   $row" -ForegroundColor Red }
    Write-Host "======================================================" -ForegroundColor Red
    Write-Host ""
    Write-Host " 完整报告: $reportPath"
    Write-Host " 诊断日志: $(Join-Path $reportDir '06_diag')  (失败时自动抓取)"
    Write-Host " 排查时把整个目录发出来即可定位:"
    Write-Host "   $reportDir"
    Stop-Here 1
}

Write-Host ""
Write-Host "======================================================" -ForegroundColor Green
Write-Host " [OK] 部署 + 冒烟自测全部通过。$PrinterName 已就绪。" -ForegroundColor Green
Write-Host "======================================================" -ForegroundColor Green
Write-Host ""
Write-Host " 自测报告: $reportPath"
Write-Host " 下一步:   按 docs\V4_DOGFOOD_TEST.md 的阶段 C（重启自启验证）"
Write-Host "           和阶段 D（日常 dogfood）继续测。"
Stop-Here 0
