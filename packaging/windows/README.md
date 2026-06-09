# PrintDog Windows 安装包

这个安装包把 PrintDog 安装成一台 Windows 可见的 **v4 虚拟打印机**。旧的 IPP 网络打印机入口已经移除；Windows 应用打印到 `PrintDog V4` 后，v4 render filter 会把作业渲染为 PDF，并通过本机 named pipe 交给 `printdog.exe` daemon。

安装完成后：

- `printdog.exe` 位于 `C:\printdog`
- 独立日志查询工具 `printdog-logs.exe` 位于 `C:\printdog`
- Windows 打印机列表里出现 `PrintDog V4`
- daemon 以 Windows 服务 `PrintDog` 开机自启
- v4 filter 使用 `\\.\pipe\printdog\spool\v1` 连接 daemon
- 默认 `print.mode = "dry-run"`，先验证收件、落盘、入库和 worker 链路

## 包内文件

- `install.ps1`: 产品安装入口，委托 `scripts\v4_dev_install.ps1` 安装 v4 driver + daemon
- `uninstall.ps1`: 清理服务、v4/legacy 打印机、端口和安装目录
- `print-test.ps1`: 通过 Windows 打印系统提交测试页
- `default-printer-bench.ps1`: 临时切默认打印机做端到端耗时基准
- `printdog.example.toml`: 配置示例
- `driver\`: v4 driver INF、filter DLL、pdfium.dll 等
- `scripts\v4_dev_install.ps1`: v4 driver 安装实现
- `scripts\v4_dev_uninstall.ps1`: v4 driver 卸载实现

## 安装

在解压目录打开管理员 PowerShell：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1 -ForceConfig
```

常用参数：

```powershell
.\install.ps1 -PrinterName "PrintDog V4"
.\install.ps1 -PrintMode system -ForceConfig
.\install.ps1 -ApiToken "replace-with-a-long-random-token" -ForceConfig
.\install.ps1 -SkipBuild
.\install.ps1 -SkipDaemonAutoStart
```

旧 IPP 安装器参数（例如 `-PrinterInstallMethod`、`-IppHost`、`-SkipFirewall`）会被接受但忽略，并打印迁移提示。它们不会再创建 IPP 端口、IPP 防火墙规则或 `Microsoft IPP Class Driver` 打印机。

## 验证

```powershell
C:\printdog\printdog.exe driver doctor --printer-name "PrintDog V4"
.\print-test.ps1 -InstallDir "C:\printdog" -PrinterName "PrintDog V4"
C:\printdog\printdog.exe --config C:\printdog\printdog.toml jobs --limit 5
C:\printdog\printdog-logs.exe --limit 100
```

`driver doctor` 管理员态应为 `10 OK / 0 FAIL`。非管理员态下 testsigning 检查可能是 `SKIP`，不代表打印链路失败。

`printdog-logs.exe` 在独立进程中查询 redb 快照，不占用 daemon 内存。redb 在 Windows
上会锁定运行中的业务数据库；若服务正在运行，请先复制数据库文件或停止服务后查询。

如果 Windows 打印队列里出现删不掉的 `Deleting` / `Retained` 作业，先用管理员
PowerShell 执行软清：

```powershell
C:\printdog\printdog.exe driver purge-queue --printer-name "PrintDog V4"
```

软清后仍有残留时，再显式允许硬复位（会重启 Spooler，并清空本机全局 spool 文件）：

```powershell
C:\printdog\printdog.exe driver purge-queue --printer-name "PrintDog V4" --hard-reset-if-needed
```

## 配置重点

v4 链路需要：

```toml
[server]
host = "127.0.0.1"
port = 631

[pipe]
enabled = true
name_prefix = "\\\\.\\pipe\\printdog\\spool"
target_printer = "default"
```

`target_printer` 是 v4 source 的本地路由配置。未来 Linux/CUPS source 会有自己的入口模块和路由配置，不会复用 Windows pipe 的实现细节。

## 卸载

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\uninstall.ps1
```

保留数据：

```powershell
.\uninstall.ps1 -KeepData
```

## 排障

优先看：

- `docs\V4_TROUBLESHOOTING.md`
- `docs\WINDOWS_PRODUCTION_TEST.md`
- `C:\printdog\logs\printdog.log.<date>`
- `%ProgramData%\PrintDog\filter\filter-<pid>.<date>.log`
