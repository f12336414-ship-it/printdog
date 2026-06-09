<#
.SYNOPSIS
printdog v4 driver — 开发机打包器：把 v4 虚拟打印机驱动打成一个无需 WDK 的
自包含部署文件夹。

.DESCRIPTION
在开发机上跑（需要 Windows WDK 提供 inf2cat / signtool；不需要管理员）。
把平时由目标机现场做的两步——inf2cat 生成驱动目录 .cat、signtool 代码签名
——挪到这里完成，于是目标机只用 Windows 自带工具即可安装。

产物：target\dist\printdog-v4-deploy\（+ 同名 zip），拷到任意干净 Windows
测试机，双击 INSTALL.cmd 即装。

各段：
  A 预检   解析路径、确认仓库根、提前找到 signtool + inf2cat。
  B 构建   cargo build --release + cargo build --release -p printdog-filter。
  C pdfium 校验 target\<Configuration>\pdfium.dll 存在。
  D 暂存   驱动文件集复制进 target\dist\v4-pkg-staging\。
  E 证书+签 DLL  找/建签名证书，signtool 签 printdog_filter.dll。
  F inf2cat 生成 PrintDog.cat。
  G 签 CAT signtool 签 PrintDog.cat。
  H 证书   导出公钥证书 PrintDog-cert.cer（DER，不含私钥）。
  H2 清单  生成 PrintDog-signing-manifest.json，绑定 INF/DLL/CAT/证书哈希。
  I 布局   按部署树拷文件、生成 INSTALL.cmd + README-DEPLOY.txt。
  J 打包   Compress-Archive 出 zip。

目标机仍需开 Windows 测试签名模式并重启一次（证书是自签的，不是 WHQL/EV）。
本脚本只消除 WDK 依赖，不消除测试签名。

.PARAMETER SkipBuild
跳过 cargo build，直接用 target\<Configuration>\ 下已有的产物。

.PARAMETER Configuration
cargo build profile，默认 release。

.PARAMETER SkipZip
不生成 zip，只留下 printdog-v4-deploy\ 文件夹。

.PARAMETER IncludeMupdf
默认不再把 MuPDF mutool.exe 放进部署包。当前生产测试链路使用
Windows PDFRenderFilter.dll 输出 PDF，printdog_filter.dll 只捕获 PDF。
需要回归旧 XPS 后端时再显式开启。

.EXAMPLE
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_package.ps1
#>
param(
    [switch]$SkipBuild,
    [string]$Configuration = "release",
    [switch]$IncludeMupdf,
    [switch]$SkipZip
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

function ConvertTo-CrLf([string]$Text) {
    return (($Text -replace "`r`n", "`n") -replace "`n", "`r`n")
}

# =======================================================================
# A. 预检
# =======================================================================
$Repo = (Resolve-Path (Join-Path $PSScriptRoot "..")).Path
$DriverInfDir = Join-Path $Repo "driver\inf"
if (-not (Test-Path $DriverInfDir)) {
    throw "看起来不是 printdog 仓库根：缺 driver\inf\。当前推断仓库根=$Repo"
}

$DistRoot  = Join-Path $Repo "target\dist"
$PkgStage  = Join-Path $DistRoot "v4-pkg-staging"
$DeployDir = Join-Path $DistRoot "printdog-v4-deploy"
$DeployZip = Join-Path $DistRoot "printdog-v4-deploy.zip"

function Assert-UnderRepoTarget([string]$Path) {
    $full = [System.IO.Path]::GetFullPath($Path)
    $target = [System.IO.Path]::GetFullPath((Join-Path $Repo "target"))
    if (-not $full.StartsWith($target, [System.StringComparison]::OrdinalIgnoreCase)) {
        throw "拒绝操作仓库 target\ 之外的路径：$full"
    }
    return $full
}

function Find-Tool([string]$name) {
    $cmd = Get-Command $name -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }

    # 回退到 Windows Kits 安装路径。
    $kit = "C:\Program Files (x86)\Windows Kits\10\bin"
    if (Test-Path $kit) {
        $hits = @(Get-ChildItem $kit -Recurse -Filter "$name.exe" -ErrorAction SilentlyContinue)
        $hit = $hits |
            Where-Object { $_.FullName -match "\\x64\\" } |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($hit) { return $hit.FullName }

        # 个别 WDK 只在 x86 下提供某些工具（例如 Inf2Cat）。优先 x64，
        # 但只有 x86 时也别因此让整个打包失败。
        $hit = $hits |
            Sort-Object FullName -Descending |
            Select-Object -First 1
        if ($hit) { return $hit.FullName }
    }
    throw "找不到打包必需的 WDK 工具：$name。请装 Windows SDK / WDK，或确认 signtool / inf2cat 在 PATH 上。"
}

function Find-OptionalMupdfExe([string]$RepoRoot, [string]$Configuration) {
    $candidates = @()
    if ($env:PRINTDOG_MUPDF_EXE) {
        $candidates += $env:PRINTDOG_MUPDF_EXE.Trim('"')
    }
    $candidates += @(
        (Join-Path $RepoRoot "tools\mupdf\mutool.exe"),
        (Join-Path $RepoRoot "target\tools\mupdf\mutool.exe"),
        (Join-Path $RepoRoot "target\$Configuration\mutool.exe"),
        "D:\github\mupdf-master\platform\win32\x64\Release\mutool.exe",
        "D:\github\mupdf-master\platform\win32\Release\mutool.exe"
    )
    foreach ($candidate in $candidates) {
        if ($candidate -and (Test-Path -LiteralPath $candidate)) {
            return (Resolve-Path -LiteralPath $candidate).Path
        }
    }
    $cmd = Get-Command "mutool.exe" -ErrorAction SilentlyContinue
    if ($cmd) { return $cmd.Source }
    return $null
}

function Update-DriverVer([string]$InfPath) {
    # pnputil /add-driver 对「INF 内容与 DriverStore 里已有包逐字节相同」的包
    # 当作「系统中已存在」，一个文件都不导入——哪怕 printdog_filter.dll 变了。
    # DriverStore 的 FileRepository 文件夹按 INF 内容哈希命名，INF 没变就复用
    # 旧文件夹（旧 DLL）。把 DriverVer 改成当前时钟值，让每次打包都是不同的
    # 包，保证新 DLL 一定被重新暂存。
    #
    # 方案：DriverVer = MM/dd/yyyy,1.<yy>.<MMdd>.<HHmm>。四个版本字段都
    # <= 65535（INF 字段是 16 位），且随时钟单调递增。
    $now  = Get-Date
    $utcNow = [DateTime]::UtcNow
    $driverDate = if ($utcNow.Date -lt $now.Date) { $utcNow } else { $now }
    # InvariantCulture: 在中文 Windows 上 "/" 会被当成区域日期分隔符渲染成
    # "-"，而 INF 的 DriverVer 必须是带斜杠的 MM/dd/yyyy。固定到不变区域性。
    #
    # inf2cat 有时按 UTC 判断 "today"。UTC+ 时区本地刚过零点时，直接写本地
    # 日期会被判成 future date。只把日期夹到不超过 UTC，版本号仍用本地时钟，
    # 保持连续构建能向前排序。
    $date = $driverDate.ToString("MM/dd/yyyy", [System.Globalization.CultureInfo]::InvariantCulture)
    $ver  = "1.{0}.{1}.{2}" -f `
        ($now.Year % 100), `
        ($now.Month * 100 + $now.Day), `
        ([int]$now.ToString("HHmm"))
    $lines = [System.IO.File]::ReadAllLines($InfPath)
    $found = $false
    for ($i = 0; $i -lt $lines.Count; $i++) {
        if ($lines[$i] -match '^\s*DriverVer\s*=') {
            $lines[$i] = "DriverVer   = $date,$ver"
            $found = $true
            break
        }
    }
    if (-not $found) { throw "INF 里找不到 DriverVer 行：$InfPath" }
    [System.IO.File]::WriteAllLines($InfPath, $lines)
    Write-Host "    DriverVer 改为 $date,$ver"
}

function Get-Sha256([string]$Path) {
    return (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToUpperInvariant()
}

function Get-DriverVerLine([string]$InfPath) {
    $match = Select-String -Path $InfPath -Pattern '^\s*DriverVer\s*=' | Select-Object -First 1
    if (-not $match) { throw "INF 里找不到 DriverVer 行：$InfPath" }
    return $match.Line.Trim()
}

function Write-SigningManifest([string]$ManifestPath, [array]$Items, [object]$SigningCert, [string]$InfPath) {
    $entries = @()
    foreach ($item in $Items) {
        $rel = [string]$item["Path"]
        $src = [string]$item["Source"]
        if (-not (Test-Path $src)) { throw "签名清单源文件缺失：$src" }
        $info = Get-Item -LiteralPath $src
        $entries += [ordered]@{
            path = $rel
            sha256 = Get-Sha256 $src
            bytes = $info.Length
        }
    }

    $manifest = [ordered]@{
        schema = "printdog.v4.signing-manifest.v1"
        created_at = (Get-Date).ToUniversalTime().ToString("o")
        driver_ver = Get-DriverVerLine $InfPath
        cert_subject = $SigningCert.Subject
        cert_thumbprint = $SigningCert.Thumbprint
        files = $entries
    }

    $utf8NoBom = New-Object System.Text.UTF8Encoding -ArgumentList $false
    $json = $manifest | ConvertTo-Json -Depth 5
    [System.IO.File]::WriteAllText($ManifestPath, (ConvertTo-CrLf $json), $utf8NoBom)
}

Write-Host ""
Write-Host "============== printdog v4 打包（无 WDK 部署包）==============" -ForegroundColor Cyan
Write-Host " 仓库: $Repo"
Write-Host " 产物: $DeployDir"
Write-Host "==============================================================" -ForegroundColor Cyan
Write-Host ""

Write-Host "==> [A] 预检：定位 signtool + inf2cat" -ForegroundColor Cyan
$SignTool = Find-Tool "signtool"
$Inf2Cat  = Find-Tool "inf2cat"
Write-Host "    signtool: $SignTool"
Write-Host "    inf2cat:  $Inf2Cat"

# =======================================================================
# B. 构建
# =======================================================================
if (-not $SkipBuild) {
    Write-Host "==> [B] cargo build --$Configuration (daemon + filter)" -ForegroundColor Cyan
    Push-Location $Repo
    try {
        $cargoArgs = @("build", "--bins")
        if ($Configuration -eq "release") { $cargoArgs += "--release" }
        & cargo @cargoArgs
        if ($LASTEXITCODE -ne 0) { throw "cargo build failed ($LASTEXITCODE)" }

        # filter 不在 default-members，必须显式 -p。
        $filterArgs = @("build", "-p", "printdog-filter")
        if ($Configuration -eq "release") { $filterArgs += "--release" }
        & cargo @filterArgs
        if ($LASTEXITCODE -ne 0) { throw "cargo build -p printdog-filter failed ($LASTEXITCODE)" }
    } finally {
        Pop-Location
    }
} else {
    Write-Host "==> [B] 跳过构建 (-SkipBuild)" -ForegroundColor Cyan
}

$BuildOut  = Join-Path $Repo "target\$Configuration"
$DaemonExe = Join-Path $BuildOut "printdog.exe"
$LogToolExe = Join-Path $BuildOut "printdog-logs.exe"
$FilterDll = Join-Path $BuildOut "printdog_filter.dll"
foreach ($f in @($DaemonExe, $LogToolExe, $FilterDll)) {
    if (-not (Test-Path $f)) {
        throw "构建产物缺失：$f`n先跑一次不带 -SkipBuild 的打包，或手动 cargo build。"
    }
}

# =======================================================================
# C. 校验 pdfium.dll
# =======================================================================
Write-Host "==> [C] 校验 pdfium.dll" -ForegroundColor Cyan
$PdfiumDll = Join-Path $BuildOut "pdfium.dll"
if (-not (Test-Path $PdfiumDll)) {
    $fetchHint = Join-Path $Repo "scripts\fetch_pdfium.ps1"
    throw @"
pdfium.dll not found: $PdfiumDll

v4 驱动的 INF 引用 pdfium.dll，没有它打不出可用的包。先获取一次：

  powershell -NoProfile -ExecutionPolicy Bypass -File "$fetchHint"
"@
}

$MupdfExe = $null
if ($IncludeMupdf) {
    $MupdfExe = Find-OptionalMupdfExe $Repo $Configuration
}
if ($MupdfExe) {
    Write-Host "==> [C2] MuPDF mutool.exe: $MupdfExe" -ForegroundColor Cyan
} elseif ($IncludeMupdf) {
    Write-Host "==> [C2] MuPDF mutool.exe 未找到；部署包仍可用，filter 会自动回退 pdfium" -ForegroundColor Yellow
} else {
    Write-Host "==> [C2] MuPDF 未打入部署包；默认链路使用 Windows PDFRenderFilter.dll" -ForegroundColor Cyan
}

# =======================================================================
# D. 暂存驱动文件（给 inf2cat 用的扁平目录）
# =======================================================================
Write-Host "==> [D] 暂存驱动文件 -> $PkgStage" -ForegroundColor Cyan
$PkgStage = Assert-UnderRepoTarget $PkgStage
if (Test-Path $PkgStage) { Remove-Item -LiteralPath $PkgStage -Recurse -Force }
New-Item -ItemType Directory -Force -Path $PkgStage | Out-Null

# inf2cat 按 INF 的 CopyFiles 把这些文件名哈希进 PrintDog.cat。
$InfFiles = @(
    "PrintDog.inf",
    "PrintDog-PDC.xml",
    "PrintDog-manifest.ini",
    "PrintDog-pipelineconfig.xml"
)
foreach ($f in $InfFiles) {
    $src = Join-Path $DriverInfDir $f
    if (-not (Test-Path $src)) { throw "缺驱动文件：$src" }
    Copy-Item -LiteralPath $src -Destination (Join-Path $PkgStage $f) -Force
}
Copy-Item -LiteralPath $FilterDll -Destination (Join-Path $PkgStage "printdog_filter.dll") -Force
Copy-Item -LiteralPath $PdfiumDll -Destination (Join-Path $PkgStage "pdfium.dll") -Force

# 把暂存的 PrintDog.inf 的 DriverVer 顶到当前时钟值，让本次打包是一个唯一的
# 驱动包（详见 Update-DriverVer 注释）。必须在 inf2cat 之前做：cat 是按这份
# INF 算的，§I 也从这个暂存目录拷 INF 进部署包，三者一致。
Update-DriverVer (Join-Path $PkgStage "PrintDog.inf")

# =======================================================================
# E. 准备签名证书 + 签 printdog_filter.dll
# =======================================================================
Write-Host "==> [E] 准备签名证书 + 签 DLL" -ForegroundColor Cyan
# 与 v4_dev_install.ps1 同一 subject —— 保证 v4_dev_uninstall.ps1
# 默认就能按 subject 把它清掉（除非显式 -KeepTestCert）。
$CertSubject = "CN=PrintDog Test Signing Cert"
$cert = Get-ChildItem Cert:\CurrentUser\My |
    Where-Object { $_.Subject -eq $CertSubject } |
    Sort-Object NotAfter -Descending |
    Select-Object -First 1

if (-not $cert) {
    Write-Host "    新建自签证书：$CertSubject"
    $cert = New-SelfSignedCertificate `
        -Subject $CertSubject `
        -CertStoreLocation "Cert:\CurrentUser\My" `
        -Type CodeSigningCert `
        -KeyUsage DigitalSignature `
        -NotAfter (Get-Date).AddYears(2)
} else {
    Write-Host "    复用已有证书，指纹 $($cert.Thumbprint)"
}

function Invoke-CodeSign([string]$Label, [string]$Path) {
    Write-Host "    signtool sign $Label"
    & $SignTool sign /sha1 $cert.Thumbprint /fd SHA256 /td SHA256 /tr "http://timestamp.digicert.com" $Path
    if ($LASTEXITCODE -eq 0) { return }

    Write-Warning "$Label 带时间戳签名失败，回退到无时间戳（开发测试签名足够）。"
    & $SignTool sign /sha1 $cert.Thumbprint /fd SHA256 $Path
    if ($LASTEXITCODE -ne 0) { throw "signtool $Label failed" }
}

$StagedDll = Join-Path $PkgStage "printdog_filter.dll"
Invoke-CodeSign "DLL" $StagedDll

# =======================================================================
# F. inf2cat -> PrintDog.cat
# =======================================================================
# 顺序：先签 DLL 再 inf2cat。inf2cat 对 PE 文件记录的是 Authenticode 哈希
# （排除签名区），所以「先签后建目录」与「先建目录后签」产出的 .cat 等价；
# 这个顺序自明正确。
Write-Host "==> [F] inf2cat /driver:$PkgStage /os:10_X64,Server10_X64" -ForegroundColor Cyan
& $Inf2Cat /driver:$PkgStage /os:10_X64,Server10_X64
if ($LASTEXITCODE -ne 0) { throw "inf2cat failed ($LASTEXITCODE)" }
$CatFile = Join-Path $PkgStage "PrintDog.cat"
if (-not (Test-Path $CatFile)) { throw "inf2cat did not produce $CatFile" }

# =======================================================================
# G. 签 PrintDog.cat
# =======================================================================
Write-Host "==> [G] 签 PrintDog.cat" -ForegroundColor Cyan
Invoke-CodeSign "CAT" $CatFile

# =======================================================================
# H. 导出公钥证书 -> PrintDog-cert.cer
# =======================================================================
Write-Host "==> [H] 导出公钥证书 PrintDog-cert.cer" -ForegroundColor Cyan
$CerFile = Join-Path $PkgStage "PrintDog-cert.cer"
# -Type CERT = DER 公钥证书，不含私钥。目标机用它建立信任即可。
Export-Certificate -Cert $cert -FilePath $CerFile -Type CERT -Force | Out-Null

# =======================================================================
# H2. 写入签名清单
# =======================================================================
Write-Host "==> [H2] 写入签名清单 PrintDog-signing-manifest.json" -ForegroundColor Cyan
$ManifestFile = Join-Path $PkgStage "PrintDog-signing-manifest.json"
$ManifestItems = @(
    @{ Path = "driver\inf\PrintDog.inf"; Source = Join-Path $PkgStage "PrintDog.inf" },
    @{ Path = "driver\inf\PrintDog-PDC.xml"; Source = Join-Path $PkgStage "PrintDog-PDC.xml" },
    @{ Path = "driver\inf\PrintDog-manifest.ini"; Source = Join-Path $PkgStage "PrintDog-manifest.ini" },
    @{ Path = "driver\inf\PrintDog-pipelineconfig.xml"; Source = Join-Path $PkgStage "PrintDog-pipelineconfig.xml" },
    @{ Path = "driver\printdog_filter.dll"; Source = $StagedDll },
    @{ Path = "driver\pdfium.dll"; Source = Join-Path $PkgStage "pdfium.dll" },
    @{ Path = "driver\PrintDog.cat"; Source = $CatFile },
    @{ Path = "driver\PrintDog-cert.cer"; Source = $CerFile }
)
Write-SigningManifest $ManifestFile $ManifestItems $cert (Join-Path $PkgStage "PrintDog.inf")

# =======================================================================
# I. 布局部署文件夹
# =======================================================================
Write-Host "==> [I] 布局 $DeployDir" -ForegroundColor Cyan
$DeployDir = Assert-UnderRepoTarget $DeployDir
if (Test-Path $DeployDir) {
    try {
        Remove-Item -LiteralPath $DeployDir -Recurse -Force -ErrorAction Stop
    } catch {
        $remaining = @(Get-ChildItem -LiteralPath $DeployDir -Force -Recurse -ErrorAction SilentlyContinue)
        if ($remaining.Count -gt 0) {
            throw
        }
        Write-Warning "    Could not remove empty deploy root '$DeployDir' (likely another shell is using it); reusing it."
    }
}
$DeployDriver  = Join-Path $DeployDir "driver"
$DeployInf     = Join-Path $DeployDriver "inf"
$DeployScripts = Join-Path $DeployDir "scripts"
$DeployDocs    = Join-Path $DeployDir "docs"
$DeployTools   = Join-Path $DeployDir "tools"
foreach ($d in @($DeployDir, $DeployDriver, $DeployInf, $DeployScripts, $DeployDocs)) {
    New-Item -ItemType Directory -Force -Path $d | Out-Null
}

function Copy-Into([string]$Source, [string]$Destination) {
    if (-not (Test-Path $Source)) { throw "缺打包源文件：$Source" }
    Copy-Item -LiteralPath $Source -Destination $Destination -Force
}

# daemon 可执行文件 -> 部署根（v4_dev_install.ps1 dist 布局在此找它）。
Copy-Into $DaemonExe (Join-Path $DeployDir "printdog.exe")
Copy-Into $LogToolExe (Join-Path $DeployDir "printdog-logs.exe")

if ($MupdfExe) {
    $DeployMupdf = Join-Path $DeployTools "mupdf"
    New-Item -ItemType Directory -Force -Path $DeployMupdf | Out-Null
    Copy-Into $MupdfExe (Join-Path $DeployMupdf "mutool.exe")
}

# 驱动文件：已签名的 DLL + cat、pdfium、公钥证书 -> driver\
Copy-Into $StagedDll (Join-Path $DeployDriver "printdog_filter.dll")
Copy-Into (Join-Path $PkgStage "pdfium.dll") (Join-Path $DeployDriver "pdfium.dll")
Copy-Into $CatFile (Join-Path $DeployDriver "PrintDog.cat")
Copy-Into $CerFile (Join-Path $DeployDriver "PrintDog-cert.cer")
Copy-Into $ManifestFile (Join-Path $DeployDriver "PrintDog-signing-manifest.json")

# INF 文件集 -> driver\inf\。从 $PkgStage 拷而不是 $DriverInfDir：暂存目录里
# 的 PrintDog.inf 已被 Update-DriverVer 顶过版本号，且 PrintDog.cat 就是按它
# 算的——必须发这份，否则部署包里 INF 与 cat 对不上，pnputil 校验会失败。
foreach ($f in $InfFiles) {
    Copy-Into (Join-Path $PkgStage $f) (Join-Path $DeployInf $f)
}

# 安装 / 自测 / 卸载脚本 -> scripts\
foreach ($s in @("v4_deploy.ps1", "v4_dev_install.ps1", "v4_dev_uninstall.ps1", "v4_full_e2e.ps1", "v4_purge_queue.ps1")) {
    Copy-Into (Join-Path $Repo "scripts\$s") (Join-Path $DeployScripts $s)
}

# 文档 -> docs\
foreach ($doc in @("V4_DOGFOOD_TEST.md", "V4_TROUBLESHOOTING.md")) {
    Copy-Into (Join-Path $Repo "docs\$doc") (Join-Path $DeployDocs $doc)
}

# INSTALL.cmd —— 纯 ASCII 入口，双击即跑 v4_deploy.ps1。
$installCmd = @'
@echo off
REM printdog v4 driver - one-click deploy launcher (pre-signed, no WDK needed).
REM Runs scripts\v4_deploy.ps1: self-elevates via UAC, installs the driver +
REM daemon, then runs a smoke test. Re-run after a reboot if it asks you to.
setlocal
cd /d "%~dp0"
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\v4_deploy.ps1"
echo.
echo (If a UAC prompt appeared, the install continues in the elevated window.)
pause
'@
$asciiEnc = New-Object System.Text.ASCIIEncoding
[System.IO.File]::WriteAllText((Join-Path $DeployDir "INSTALL.cmd"), (ConvertTo-CrLf $installCmd), $asciiEnc)

# INSTALL-PDFCreator01.cmd —— 业务环境常用队列名入口，避免安装后再手动改名。
$installPdfCreatorCmd = @'
@echo off
REM printdog v4 driver - one-click deploy launcher for printer queue PDFCreator01.
setlocal
cd /d "%~dp0"
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\v4_deploy.ps1" -PrinterName "PDFCreator01" -CapturePdfDir "D:\JHCAServices\JHEmrPadOperaTool\PrintPdfTempFiles"
echo.
echo (If a UAC prompt appeared, the install continues in the elevated window.)
pause
'@
[System.IO.File]::WriteAllText((Join-Path $DeployDir "INSTALL-PDFCreator01.cmd"), (ConvertTo-CrLf $installPdfCreatorCmd), $asciiEnc)

# UNINSTALL.cmd —— 和 INSTALL.cmd 并排放在部署包根目录，避免目标机用户翻
# scripts\ 目录。实际卸载逻辑仍在 v4_dev_uninstall.ps1，那里负责 UAC 提权、
# 服务/打印机/驱动/证书/数据目录清理。
$uninstallCmd = @'
@echo off
REM printdog v4 driver - one-click uninstall launcher.
REM Runs scripts\v4_dev_uninstall.ps1: self-elevates via UAC and removes
REM the service, printer, v4 driver package, test cert, and C:\printdog data.
setlocal
cd /d "%~dp0"
powershell -NoProfile -ExecutionPolicy Bypass -File "%~dp0scripts\v4_dev_uninstall.ps1"
echo.
echo (If a UAC prompt appeared, the uninstall continues in the elevated window.)
pause
'@
[System.IO.File]::WriteAllText((Join-Path $DeployDir "UNINSTALL.cmd"), (ConvertTo-CrLf $uninstallCmd), $asciiEnc)

# README-DEPLOY.txt —— 含中文，必须 UTF-8 带 BOM。
$readme = @'
printdog v4 虚拟打印机 —— 部署包说明
=====================================

这是一个自包含的部署文件夹：已经在开发机上用 WDK 把驱动签好名、生成好
驱动目录（.cat）。目标机不需要装 Windows WDK，也不需要 Rust 或 git 仓库。
driver\PrintDog-signing-manifest.json 记录了本次包内 INF/DLL/CAT/证书的
SHA256；安装脚本会先校验它，避免误用旧的 PrintDog.cat。

【怎么装】
  1. 把整个 printdog-v4-deploy 文件夹拷到目标机任意位置。
  2. 双击 INSTALL.cmd（会弹一次 UAC 确认框，点“是”）。
     如果业务程序固定打印到 PDFCreator01，双击 INSTALL-PDFCreator01.cmd。
     这个入口会自动把业务 PDF 输出目录设为：
       D:\JHCAServices\JHEmrPadOperaTool\PrintPdfTempFiles
     安装成功后会自动打开本机管理页 http://127.0.0.1:631/admin/。
  3. 如果提示“刚开启了 Windows 测试签名模式，需要重启”：
     重启电脑，然后再双击一次 INSTALL.cmd。脚本是幂等的，会自动跳过
     已完成的步骤并接着做冒烟自测。
  4. 看到绿色 “[OK] 部署 + 冒烟自测全部通过。PrintDog V4 已就绪。”即完成。

【为什么还要重启 / 测试签名】
  驱动用的是自签证书（不是 WHQL/EV），Windows 必须在“测试签名模式”下
  才肯加载。首次安装脚本会自动 bcdedit /set testsigning on，这需要重启
  一次才生效。本部署包只消除了 WDK 依赖，不消除测试签名。
  如果机器开着 Secure Boot，Windows 会拒绝开启 testsigning。请先在
  BIOS/UEFI 里关闭 Secure Boot，重启后再运行 INSTALL.cmd；否则只能换
  WHQL/EV 正式签名驱动包。

【装完怎么用】
  在任意应用的打印对话框里选 “PrintDog V4”。
  如果使用 INSTALL-PDFCreator01.cmd，则在应用里选 “PDFCreator01”，PDF 会输出到：
    D:\JHCAServices\JHEmrPadOperaTool\PrintPdfTempFiles

  PDF 转换后端：
    当前 v4 包默认走 Windows 内置 PDFRenderFilter.dll：
      XPS/OpenXPS -> PDFRenderFilter.dll -> printdog_filter.dll 捕获 PDF。
    因此正常打印不会调用 MuPDF。只有回归旧 XPS 后端时，才需要重新
    打包时加 -IncludeMupdf，或手动配置 PRINTDOG_FILTER_PDF_BACKEND。

  本机管理页：
    http://127.0.0.1:631/admin/
  INSTALL.cmd 默认会自动打开它；静默部署可改用 scripts\v4_deploy.ps1 -NoOpenAdmin。

  业务输出路径由 C:\printdog\printdog.toml 的 [capture].pdf_dir 决定：
    [capture]
    pdf_dir = "D:/PrintDogOut"
    log_dir = "C:/printdog/logs/filter"
    retention_days = 0
    log_level = "error"

  配了 pdf_dir 后，daemon 进入 capture-only 模式：PDF 直接平铺写到这个
  业务目录，文件名来自源文件名（例如 1111.txt -> 1111.pdf），job 只记录
  hash/目标路径等属性并标记 completed，不再额外保存一份内部 jobs/<id> PDF。
  如果没有配置 pdf_dir，才会使用 C:\printdog\files\jobs\<job_id>\ 作为
  daemon 的内部任务存储。不要把 pdf_dir 指到 log_dir；否则业务 PDF 会和日志
  混在同一个目录里。

  默认不采样每次打印的诊断元数据。需要临时排查打印链路时，把 retention_days 改成
  7 并重启 Print Spooler，之后每次打印会写：
    C:\printdog\logs\filter\diagnostics\<job_uuid>\metadata.json
    C:\printdog\logs\filter\diagnostics\<job_uuid>\ticket.json
  metadata/redb 日志记录 hash、大小、日期、文档名、票据属性和各阶段耗时，
  不再把 input.pdf/input.xps 正文写到日志目录。排查结束后，把 retention_days
  改回 0 并重启 Print Spooler。

【升级 / 卸载注意】
  不要手动删除 C:\printdog 当作卸载。Windows 打印机队列、驱动对象、
  DriverStore 里的 printdog_filter.dll 不在这个目录里。请运行同目录的
  UNINSTALL.cmd；如果提示打印机正在使用，先关闭正在打印/占用该打印机的
  应用，再重跑 UNINSTALL.cmd 或 INSTALL.cmd。

【自检 / 排错】
  管理: http://127.0.0.1:631/admin/
  自检: C:\printdog\printdog.exe --config C:\printdog\printdog.toml driver doctor
  排错: 见 docs\V4_TROUBLESHOOTING.md
  详细测试步骤: 见 docs\V4_DOGFOOD_TEST.md

【常用入口】
  双击 INSTALL.cmd                           （根目录一键安装入口：创建 PrintDog V4 队列）
  双击 INSTALL-PDFCreator01.cmd              （根目录一键安装入口：创建 PDFCreator01 队列）
  双击 UNINSTALL.cmd                         （根目录一键卸载入口，和 INSTALL.cmd 并排）
  scripts\v4_dev_uninstall.ps1               （一键彻底卸载：服务 + 驱动 + 打印机
                                              + 端口 + 测试证书 + C:\printdog 数据）
  scripts\v4_dev_uninstall.ps1 -KeepData     （保留 C:\printdog 数据目录）
  scripts\v4_dev_uninstall.ps1 -KeepTestCert （保留签名证书，便于重装）
'@
$utf8Bom = New-Object System.Text.UTF8Encoding $true
[System.IO.File]::WriteAllText((Join-Path $DeployDir "README-DEPLOY.txt"), (ConvertTo-CrLf $readme), $utf8Bom)

# =======================================================================
# J. 打包 zip
# =======================================================================
if ($SkipZip) {
    Write-Host "==> [J] 跳过 zip (-SkipZip)" -ForegroundColor Cyan
} else {
    Write-Host "==> [J] 压缩 -> $DeployZip" -ForegroundColor Cyan
    $DeployZip = Assert-UnderRepoTarget $DeployZip
    if (Test-Path $DeployZip) { Remove-Item -LiteralPath $DeployZip -Force }
    Compress-Archive -Path (Join-Path $DeployDir "*") -DestinationPath $DeployZip -Force
}

Write-Host ""
Write-Host "======================================================" -ForegroundColor Green
Write-Host " [OK] 打包完成。" -ForegroundColor Green
Write-Host "======================================================" -ForegroundColor Green
Write-Host " 部署文件夹: $DeployDir"
if (-not $SkipZip) { Write-Host " 部署 zip:   $DeployZip" }
Write-Host ""
Write-Host " 下一步：把上面的文件夹（或 zip）拷到目标测试机，双击 INSTALL.cmd。"
Write-Host ""
