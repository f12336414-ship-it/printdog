# Windows 生产试部署指南

本文用于把 printdog 部署到一台 Windows 生产或准生产机器上，验证“Windows 虚拟打印机 -> printdog IPP 入口 -> 本地存储/队列/job 完成”这条链路。

当前已在本机验证通过：

- Windows 通过 `Add-Printer -IppURL` 添加 printdog 虚拟打印机
- 安装脚本对没有 `-IppURL` 参数的旧 PrintManagement 模块提供 `printui.dll` 兼容路径
- 驱动为 `Microsoft IPP Class Driver`
- `.NET PrintDocument` 真实打印测试页
- printdog 收到 IPP `Create-Job` / `Send-Document`
- 文档落盘为 PDF
- job 状态到达 `completed`
- 自动化 E2E 覆盖 `application/pdf`、`image/jpeg`、`image/pwg-raster`

## 1. 部署前准备

生产运行机器只需要：

- Windows 10/11 或 Windows Server，启用 Print Spooler 和 Internet Printing Client
- 管理员 PowerShell，用于添加打印机、防火墙规则、计划任务
- `printdog.exe`
- `printdog.toml`
- 一个可持久化目录，例如 `C:\printdog`

如果只在生产机器运行 release 包，不需要安装 Rust 或 Visual Studio。

检查 Print Spooler：

```powershell
Get-Service Spooler
```

如果没有运行：

```powershell
Start-Service Spooler
Set-Service Spooler -StartupType Automatic
```

## 2. 准备目录

在管理员 PowerShell 中执行：

```powershell
$Root = "C:\printdog"
New-Item -ItemType Directory -Force -Path $Root | Out-Null
New-Item -ItemType Directory -Force -Path "$Root\data" | Out-Null
New-Item -ItemType Directory -Force -Path "$Root\files" | Out-Null
New-Item -ItemType Directory -Force -Path "$Root\logs" | Out-Null
```

复制文件：

```powershell
Copy-Item "D:\gitSelfPro\printdog\target\release\printdog.exe" "$Root\printdog.exe" -Force
```

也可以把 `target\release\printdog.exe` 手动复制到生产机器的 `C:\printdog\printdog.exe`。

## 3. 生产试运行配置

新建 `C:\printdog\printdog.toml`：

```toml
[server]
host = "0.0.0.0"
port = 631
body_limit_bytes = 536870912

[database]
driver = "sqlite"
path = "C:/printdog/data/printdog.db"

[storage]
driver = "local"
path = "C:/printdog/files"

[queue]
driver = "sqlite"

[worker]
enabled = true
poll_interval_ms = 1000
batch_size = 16
max_attempts = 3
processing_timeout_secs = 300

[print]
# 首次生产试运行建议用 dry-run：收到 Windows 打印流、落盘、入库后直接标记 completed。
# 如果后面要转发到真实物理打印机，再切到 command 或 system。
mode = "dry-run"
timeout_secs = 60

[ipp]
enabled = true
printer_name = "PrintDog"
printer_uuid = "urn:uuid:35d5d45c-6f2d-4f90-9496-9bb05189a342"
printer_info = "PrintDog Virtual IPP Printer"
printer_make_and_model = "PrintDog IPP Virtual Printer"
uri_path = "/ipp/printdog"
target_printer = "default"
document_formats = ["application/pdf", "image/pwg-raster", "image/jpeg"]

[webhook]
# url = "https://your-system.example.com/printdog/webhook"
timeout_secs = 10
max_attempts = 3
poll_interval_ms = 1000
batch_size = 16

[security]
# 保护 REST API。注意：Windows IPP 打印入口本身不能依赖 Bearer token。
require_auth = true
api_token = "replace-with-a-long-random-token"

[maintenance]
enabled = true
retention_days = 30
cleanup_interval_secs = 3600
cleanup_batch_size = 100

[local_file]
# 本地文件快速入队默认关闭。业务系统能提供本机文件路径时，可以启用它绕开 Windows 默认打印机链路。
enabled = false
allowed_roots = []

[client]
api_url = "http://127.0.0.1:631"
api_token = "replace-with-a-long-random-token"

[[printers]]
name = "default"
driver = "system"
enabled = true
```

重要说明：

- `port = 631` 是标准 IPP 端口，也是当前真实 Windows 测通过的推荐配置。
- `host = "0.0.0.0"` 让 Windows 打印子系统可以通过本机 IP 或主机名访问。
- `printer_name` 是 Windows 里显示的打印机名，`Add-Printer -Name` 会被 Windows 忽略。
- `printer_uuid` 是 Windows 识别设备身份的稳定 ID。生产环境固定不变；测试频繁删除重装时可以换 UUID，避免 Windows 缓存旧设备。
- `security.require_auth` 保护 REST API，不保护 IPP 打印入口。IPP 端口不要暴露给不可信网络。
- 大文件上限由 `body_limit_bytes` 控制。示例为 512 MiB。

## 4. 首次手动启动

先手动启动一次，确认服务能跑：

```powershell
cd C:\printdog
.\printdog.exe serve --config .\printdog.toml
```

另开一个 PowerShell 检查健康状态：

```powershell
Invoke-RestMethod http://127.0.0.1:631/health
```

期望返回：

```json
{
  "status": "ok"
}
```

如果 631 被占用：

```powershell
Get-NetTCPConnection -LocalPort 631 -ErrorAction SilentlyContinue
```

生产建议优先释放 631。必须改端口时，也要重新验证当前 Windows 打印子系统是否接受该端口。

## 5. 添加防火墙规则

如果 Windows 添加打印机时使用本机 IP 或主机名，需要允许 631 入站：

```powershell
New-NetFirewallRule `
  -DisplayName "PrintDog IPP" `
  -Direction Inbound `
  -Action Allow `
  -Protocol TCP `
  -LocalPort 631
```

如果只允许本机或固定网段访问，可以加 `-RemoteAddress` 限制来源。

## 6. 添加 Windows 虚拟打印机

生产环境优先使用一键安装包的 `install.ps1`，它会自动选择合适的添加方式：

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -ReinstallPrinter
```

兼容顺序如下：

1. `Add-Printer -IppURL`
2. `Internet Port + Microsoft IPP Class Driver`
3. `printui.dll + Microsoft IPP Class Driver`

`connection-name` 和 `printui-connection` 仍可通过 `-PrinterInstallMethod` 手工指定，但不在默认自动链路里，因为部分 Windows 会在失败时留下 Internet Port。

如果服务已经启动，但打印机添加失败，可以用 `-KeepServiceOnPrinterFailure` 保留服务和配置，后续只排查 Windows 打印机注册问题。

如果要复现旧系统路径，可以强制指定添加方式：

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -PrinterInstallMethod internet-port -ReinstallPrinter
```

下面是手工添加方式，适合排障时使用。

先获取本机可用 IP：

```powershell
Get-NetIPAddress -AddressFamily IPv4 |
  Where-Object {
    $_.IPAddress -ne "127.0.0.1" -and
    $_.IPAddress -notlike "169.254.*"
  } |
  Select-Object IPAddress, InterfaceAlias
```

选择业务机器能访问的 IP，例如 `192.168.1.20`，然后执行：

```powershell
Add-Printer -IppURL "ipp://192.168.1.20/ipp/printdog"
```

也可以尝试主机名：

```powershell
Add-Printer -IppURL "ipp://YOUR-HOSTNAME/ipp/printdog"
```

验证：

```powershell
Get-Printer -Name "PrintDog" | Format-List Name,DriverName,PortName,PrinterStatus
```

期望：

```text
Name         : PrintDog
DriverName   : Microsoft IPP Class Driver
PrinterStatus: Normal
```

## 7. 真实打印验证

可以先用 Windows 自带方式打印测试页：

```powershell
rundll32 printui.dll,PrintUIEntry /k /n "PrintDog"
```

也可以用下面的 .NET 测试脚本，更接近普通应用调用系统打印机：

```powershell
Add-Type -AssemblyName System.Drawing

$printerName = "PrintDog"
$doc = New-Object System.Drawing.Printing.PrintDocument
$doc.PrinterSettings.PrinterName = $printerName
$doc.DocumentName = "printdog-production-test"

if (-not $doc.PrinterSettings.IsValid) {
    throw "Printer is not valid: $printerName"
}

$handler = [System.Drawing.Printing.PrintPageEventHandler] {
    param($sender, $eventArgs)
    $font = New-Object System.Drawing.Font("Arial", 16)
    $brush = [System.Drawing.Brushes]::Black
    $text = "PrintDog production test`n" + (Get-Date).ToString("yyyy-MM-dd HH:mm:ss")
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
```

查看最近 job：

```powershell
cd C:\printdog
.\printdog.exe --config .\printdog.toml jobs --limit 5
```

查看落盘文件：

```powershell
Get-ChildItem C:\printdog\files\jobs -Recurse -File |
  Sort-Object LastWriteTime -Descending |
  Select-Object -First 10 FullName, Length, LastWriteTime
```

一次成功的生产试运行应满足：

- Windows 打印机状态为 `Normal`
- printdog job 状态为 `completed`
- `content_type` 通常为 `application/pdf`
- `C:\printdog\files\jobs\<job_id>\...pdf` 存在且大小大于 0

### 默认打印机链路性能测试

如果现场反馈“从业务系统或 Windows 默认打印机打到 PrintDog 太慢”，先运行默认打印机 benchmark：

```powershell
cd D:\gitSelfPro\printdog\target\dist\printdog-windows
powershell -NoProfile -ExecutionPolicy Bypass -File .\default-printer-bench.ps1 `
  -InstallDir C:\printdog `
  -PrinterName PrintDog `
  -OutputCsv C:\printdog\logs\default-printer-bench.csv
```

脚本会保存当前默认打印机，临时把默认打印机切到 `PrintDog`，生成 TXT、RTF、PNG、JPG、BMP 测试文件，分别通过 Shell、写字板和画图调用 Windows 打印，等待 PrintDog 收到并完成 job，最后恢复原默认打印机并输出 CSV。

也可以加入真实业务样本：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\default-printer-bench.ps1 `
  -InstallDir C:\printdog `
  -PrinterName PrintDog `
  -InputPath D:\samples\a.pdf,D:\samples\b.docx
```

CSV 重点字段：

```text
total_ms              从触发 Windows 打印到 PrintDog job 完成的总耗时
invoke_ms             调用 Shell/应用打印命令本身等待耗时
wait_for_job_ms       触发打印后等待 PrintDog 新 job 完成的耗时
printdog_internal_ms  PrintDog job 从创建到完成的内部耗时
content_type          Windows 发送给 PrintDog 的文档格式
size_bytes            PrintDog 收到的文档大小
```

判断口径：

- `total_ms` 高、`printdog_internal_ms` 低：慢在关联应用启动、文档渲染、Windows spooler 或 Microsoft IPP Class Driver，PrintDog 服务端不是瓶颈。
- `printdog_internal_ms` 高：继续看 `docs/PERFORMANCE_LOGS.md` 中的 `perf ipp.read_body`、`perf job.create`、`perf worker.claim`、`perf print.dispatch`。
- PDF/DOCX/XLSX 如果经 WPS/Foxit/Office Shell Print，通常会明显慢于图片或纯文本；能拿到本地文件路径时，应优先走本地文件入队或专用快速入口，而不是默认打印机链路。

### 本地文件快速入队

如果业务系统能把生成好的 PDF 或图片文件放到 PrintDog 所在机器的某个目录，推荐走本地文件快速入队：

```toml
[local_file]
enabled = true
allowed_roots = ["C:/printdog/inbox"]
```

提交命令：

```powershell
C:\printdog\printdog.exe --config C:\printdog\printdog.toml submit-path `
  C:\printdog\inbox\a.pdf `
  --printer default `
  --name a-fast
```

也可以直接调用 REST API：

```powershell
Invoke-RestMethod `
  -Uri http://127.0.0.1:631/jobs/from-path `
  -Method Post `
  -Headers @{ Authorization = "Bearer replace-with-a-long-random-token" } `
  -ContentType "application/json" `
  -Body (@{
    path = "C:\printdog\inbox\a.pdf"
    printer = "default"
    name = "a-fast"
  } | ConvertTo-Json)
```

这条路径只复制本机文件、入库、入队，不启动 WPS/Foxit/Office/画图，也不经过 Windows 默认打印机渲染阶段。为了防止任意文件读取，PrintDog 会 canonicalize 源路径并拒绝 `allowed_roots` 之外的文件。

## 8. 配置开机自启

printdog 当前是普通控制台程序，生产上推荐先用 Windows Task Scheduler 托管。

创建启动脚本 `C:\printdog\run-printdog.ps1`：

```powershell
$Root = "C:\printdog"
$env:RUST_LOG = "printdog=info,tower_http=info"
Set-Location $Root

New-Item -ItemType Directory -Force -Path "$Root\logs" | Out-Null

& "$Root\printdog.exe" serve --config "$Root\printdog.toml" *>> "$Root\logs\printdog.log"
```

注册计划任务：

```powershell
$Root = "C:\printdog"

$Action = New-ScheduledTaskAction `
  -Execute "powershell.exe" `
  -Argument "-NoProfile -ExecutionPolicy Bypass -File `"$Root\run-printdog.ps1`"" `
  -WorkingDirectory $Root

$Trigger = New-ScheduledTaskTrigger -AtStartup
$Principal = New-ScheduledTaskPrincipal -UserId "SYSTEM" -RunLevel Highest

Register-ScheduledTask `
  -TaskName "PrintDog" `
  -Action $Action `
  -Trigger $Trigger `
  -Principal $Principal `
  -Description "PrintDog IPP virtual printer server" `
  -Force

Start-ScheduledTask -TaskName "PrintDog"
```

检查任务：

```powershell
Get-ScheduledTask -TaskName "PrintDog"
Get-ScheduledTaskInfo -TaskName "PrintDog"
Invoke-RestMethod http://127.0.0.1:631/health
```

查看日志：

```powershell
Get-Content C:\printdog\logs\printdog.log -Tail 100
```

如果后续要调用用户态打印机或网络共享资源，不建议直接用 `SYSTEM` 账号，需要改成有对应权限的服务账号。

## 9. COM 组件联调

联调时要确认三件事：

1. COM 组件所在进程能看到 Windows 打印机 `PrintDog`。
2. COM 组件实际打印目标就是 `PrintDog`，不是旧的 PDFCreator 或默认打印机。
3. printdog 收到 job 后，`jobs --limit 5` 能看到最新任务。

验证打印机是否存在：

```powershell
Get-Printer -Name "PrintDog"
```

如果 COM 组件只能打默认打印机，可以临时把 PrintDog 设为默认：

```powershell
$printer = Get-CimInstance -Class Win32_Printer -Filter "Name='PrintDog'"
Invoke-CimMethod -InputObject $printer -MethodName SetDefaultPrinter
```

## 10. 转发到真实打印命令

如果生产目标只是“接收 COM 打印并保存 PDF”，保持：

```toml
[print]
mode = "dry-run"
```

如果后续还要把文件转发给另一个程序或真实打印机，建议使用 `command`，不要拼 shell 字符串：

```toml
[print]
mode = "command"
timeout_secs = 120

[print.command]
program = "C:/path/to/your-printer-bridge.exe"
args = ["--printer", "{printer}", "--file", "{file}", "--job-id", "{job_id}"]
```

可用占位符：

- `{file}`：printdog 落盘后的文件路径
- `{printer}`：job 的目标 printer 名
- `{job_id}`：printdog job id
- `{name}`：job 名称
- `{original_filename}`：原始文件名

## 11. 备份和保留策略

必须一起备份：

- `C:\printdog\data\printdog.db`
- `C:\printdog\files\jobs\`

这两个是一组数据，恢复时要保持一致。

估算磁盘：

```text
需要空间 ~= 平均单文件大小 * 每天打印数量 * retention_days
```

如果每天文件很多或单文件很大，先调低保留期：

```toml
[maintenance]
enabled = true
retention_days = 7
cleanup_interval_secs = 3600
```

## 12. 升级流程

```powershell
Stop-ScheduledTask -TaskName "PrintDog"

Copy-Item C:\printdog\data C:\printdog-backup\data-$(Get-Date -Format yyyyMMddHHmmss) -Recurse
Copy-Item C:\printdog\printdog.exe C:\printdog-backup\printdog.exe.bak -Force

Copy-Item .\new\printdog.exe C:\printdog\printdog.exe -Force

Start-ScheduledTask -TaskName "PrintDog"
Invoke-RestMethod http://127.0.0.1:631/health
```

升级后不需要重新添加 Windows 打印机，前提是：

- `printer_name` 不变
- `printer_uuid` 不变
- IPP URL 不变

## 13. 回滚和卸载

停止服务：

```powershell
Stop-ScheduledTask -TaskName "PrintDog"
Unregister-ScheduledTask -TaskName "PrintDog" -Confirm:$false
```

删除 Windows 打印机：

```powershell
Remove-Printer -Name "PrintDog"
```

删除防火墙规则：

```powershell
Remove-NetFirewallRule -DisplayName "PrintDog IPP"
```

保留数据时不要删除：

```text
C:\printdog\data
C:\printdog\files
```

彻底卸载才删除整个 `C:\printdog`。

## 14. 常见问题

### Starting PrintDog 阶段 health 超时

如果安装日志停在 `Starting PrintDog`，并持续出现 `/health` 超时，通常不是打印机问题，而是 PrintDog 服务没有真正启动。新版安装脚本会先执行 `Verifying PrintDog startup` 前台自检，再注册计划任务；如果失败，会在安装日志中输出：

- 计划任务状态和 last result
- `printdog.exe` 进程列表
- 当前端口监听情况
- `startup-check.out.log`
- `startup-check.err.log`
- `C:\printdog\logs\printdog.log`

现场优先检查：

```powershell
C:\printdog\printdog.exe --help
C:\printdog\printdog.exe serve --config C:\printdog\printdog.toml
Get-Content C:\printdog\logs\startup-check.err.log -Tail 100
Get-Content C:\printdog\logs\printdog.log -Tail 100
```

常见原因：

- 旧的 `C:\printdog\printdog.toml` 被保留，里面的端口、数据库路径或存储路径不适合当前机器。
- 安全软件或系统策略阻止 `printdog.exe` 运行。
- 当前运行账号或计划任务账号无法读写配置里的目录。
- 二进制缺少运行库。新安装包会使用静态 CRT 构建，降低这种风险。

如果可以覆盖旧配置，直接重试：

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -Port 8631 -ForceConfig -ReinstallPrinter
```

如果 `C:\printdog\printdog.toml` 已存在但没有加 `-ForceConfig`，安装器会保留旧配置。新版脚本在发现旧配置端口和命令行 `-Port` 不一致时会直接报错，避免端口参数被旧配置静默覆盖。

### Add-Printer 提示找不到 WSD 或 IPP 打印设备

检查：

```powershell
Invoke-RestMethod http://127.0.0.1:631/health
Get-NetTCPConnection -LocalPort 631
Get-Content C:\printdog\logs\printdog.log -Tail 100
```

处理：

- 确认 printdog 正在运行
- 确认 `[server].host = "0.0.0.0"`
- 确认防火墙允许 631
- 用真实本机 IP 或主机名，不要只依赖 `127.0.0.1`
- 看日志里是否出现 `ipp request received`

### Add-Printer 提示“执行指定操作时出错”

常见于频繁删除重装同名 IPP 打印机时 Windows 缓存了旧设备身份。

处理：

- 测试环境可以临时换一个 `printer_uuid`
- 生产环境不要随意更换 `printer_uuid`
- 确认旧 `PrintDog` 打印机已经删除
- 必要时重启 Print Spooler 或重启机器

### 打印机添加成功，但没有 job

检查：

- 应用或 COM 组件是否真的打印到 `PrintDog`
- `PrintDog` 是否被设为默认打印机
- printdog 日志是否出现 `ipp request received`
- Windows 打印队列是否卡住

```powershell
Get-PrintJob -PrinterName "PrintDog"
```

### job 失败

查看最近 job 和事件：

```powershell
cd C:\printdog
.\printdog.exe --config .\printdog.toml jobs --limit 5
.\printdog.exe --config .\printdog.toml job <job_id> --events
```

如果使用 `print.mode = "command"`，重点检查外部命令路径、参数、权限和超时时间。

### 大文件失败

检查：

- `[server].body_limit_bytes`
- 磁盘剩余空间
- `C:\printdog\files\tmp`
- 日志中的 body limit 或 IO 错误

## 15. 生产试运行检查清单

- [ ] `printdog.exe` 已放到 `C:\printdog`
- [ ] `printdog.toml` 已配置绝对路径
- [ ] `host = "0.0.0.0"`
- [ ] `port = 631`
- [ ] `printer_name` 符合业务名称
- [ ] `printer_uuid` 已固定
- [ ] `api_token` 已替换为高强度随机值
- [ ] 防火墙已允许 631，且来源范围可控
- [ ] `Invoke-RestMethod http://127.0.0.1:631/health` 成功
- [ ] `install.ps1` 添加 Windows 虚拟打印机成功，或手工兼容命令添加成功
- [ ] `Get-Printer -Name "PrintDog"` 显示 `Microsoft IPP Class Driver`
- [ ] 测试页或 COM 组件打印后产生 completed job
- [ ] `C:\printdog\files\jobs` 下有落盘文件
- [ ] `C:\printdog\data` 和 `C:\printdog\files` 已纳入备份策略
- [ ] 保留期清理策略符合业务要求
