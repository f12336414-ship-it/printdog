# Windows v4 生产/准生产验证

本文验证当前 Windows 主链路：

```text
Windows application
  -> PrintDog V4 printer
  -> printdog_filter.dll
  -> \\.\pipe\printdog\spool\v1
  -> printdog.exe daemon
  -> redb/storage/worker
```

旧 IPP 虚拟打印机路径已经移除。系统里仍然会有 PrintDog 打印机，只是驱动从 `Microsoft IPP Class Driver` 换成 PrintDog v4 driver。

## 0. 前置条件

- Windows 10 / Windows Server 2016 或更新版本
- 管理员 PowerShell
- `target\release\printdog.exe`
- `target\release\printdog_filter.dll`
- `target\release\pdfium.dll`

准备构建：

```powershell
cargo build --release -p printdog -p printdog-filter
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\fetch_pdfium.ps1
```

## 1. 干净安装

发行包：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1 -ForceConfig
```

源码仓库：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\packaging\windows\install.ps1 -ForceConfig
```

默认会：

- 安装/刷新 PrintDog v4 driver
- 创建 `PrintDog V4` 打印机
- 写入 `C:\printdog\printdog.toml`
- 安装并启动 Windows 服务 `PrintDog`
- 设置 `PRINTDOG_CONFIG`

## 2. 配置不变量

`C:\printdog\printdog.toml` 至少包含：

```toml
[server]
host = "127.0.0.1"
port = 631

[pipe]
enabled = true
name_prefix = "\\\\.\\pipe\\printdog\\spool"
target_printer = "default"
```

默认打印模式是 `dry-run`。要转发到真实系统打印机：

```toml
[print]
mode = "system"
```

然后重启服务：

```powershell
C:\printdog\printdog.exe service restart
```

## 3. Doctor

```powershell
C:\printdog\printdog.exe driver doctor --printer-name "PrintDog V4"
```

管理员态期望：

```text
10 OK / 0 FAIL
```

非管理员态下 testsigning 检查可能是 `SKIP`，其余项应为 OK。

## 4. Windows 打印 smoke

```powershell
.\packaging\windows\print-test.ps1 `
  -InstallDir "C:\printdog" `
  -PrinterName "PrintDog V4"
```

或在发行包目录：

```powershell
.\print-test.ps1 -InstallDir "C:\printdog" -PrinterName "PrintDog V4"
```

验收：

- Windows 打印队列没有永久卡住的 retained job
- `printdog jobs --limit 5` 能看到新 job
- 新 job 进入 `completed`
- `C:\printdog\data\files\jobs\<job_id>\` 有输入文件和 metadata

## 5. 日志

Daemon：

```powershell
Get-ChildItem C:\printdog\logs\printdog.log.* | Sort-Object LastWriteTime -Descending | Select-Object -First 1
```

Filter：

```powershell
Get-ChildItem "$env:ProgramData\PrintDog\filter" -Filter "filter-*.log" |
  Sort-Object LastWriteTime -Descending |
  Select-Object -First 1
```

重点事件：

- `pipe.connection`
- `pipe.job_received`
- `job.create`
- `worker.claim`
- `print.dispatch`
- `webhook.delivery`

## 6. 回滚/卸载

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\packaging\windows\uninstall.ps1
```

保留数据：

```powershell
.\packaging\windows\uninstall.ps1 -KeepData
```

`uninstall.ps1` 也会清理 legacy IPP 打印机和防火墙规则，便于从旧部署迁移。

## 7. 常见失败

- `driver doctor` #3 FAIL：`[pipe].enabled` 没开，重跑 `install.ps1 -ForceConfig`
- #4 FAIL：daemon 未监听 pipe，重启 `PrintDog` 服务
- #5/#7 FAIL：driver package 没装好，重跑安装器
- #8 FAIL：缺 `pdfium.dll`，先跑 `scripts\fetch_pdfium.ps1`
- #9 FAIL：testsigning 关闭，管理员执行 `bcdedit /set testsigning on` 后重启
- 打印队列 retained：先清队列，再看 `docs\V4_TROUBLESHOOTING.md`

## 8. 验收清单

- [ ] `Get-Printer -Name "PrintDog V4"` 存在
- [ ] `driver doctor` 无 FAIL
- [ ] `Invoke-RestMethod http://127.0.0.1:631/health` 返回 ok
- [ ] `print-test.ps1` 成功
- [ ] `jobs --limit 5` 看到新 job completed
- [ ] 重启后 `PrintDog` 服务自动恢复
