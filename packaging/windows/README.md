# PrintDog Windows 一键安装包

这个安装包用于在 Windows 上安装 PrintDog，并把它注册成一个系统可见的 IPP 虚拟打印机。

默认安装完成后：

- PrintDog 会安装到 `C:\printdog`
- Windows 会出现名为 `PrintDog` 的打印机
- 打印机驱动使用 Windows 内置的 `Microsoft IPP Class Driver`
- PrintDog 会以 Windows 服务 `PrintDog` 开机自启（不依赖 Print Spooler，崩溃自动重启）
- 默认使用 `dry-run` 模式，只接收、入库、保存打印流，不会转发到真实物理打印机

## 包内文件

- `printdog.exe`：PrintDog 服务端和命令行工具。
- `install.ps1`：一键安装脚本，包含权限提升、预检查、备份、回滚、Windows 服务注册、防火墙和虚拟打印机创建。
- `uninstall.ps1`：一键卸载脚本，默认彻底清理（含数据目录），可加 `-KeepData` 保留数据。
- `print-test.ps1`：真实调用 Windows 打印系统发送测试页，并等待 PrintDog job 完成。
- `default-printer-bench.ps1`：临时切换默认打印机到 PrintDog，批量测量 Windows 默认打印链路耗时，并输出 CSV。
- `printdog.example.toml`：配置示例。
- `docs/WINDOWS_PRODUCTION_TEST.md`：完整 Windows 生产试部署文档。

## 安装

解压安装包后，在 PowerShell 中执行：

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1
```

如果当前 PowerShell 不是管理员，脚本会自动触发 UAC 提权。

常用参数：

```powershell
.\install.ps1 -InstallDir "C:\printdog" -PrinterName "PrintDog" -Port 631
.\install.ps1 -ForceConfig
.\install.ps1 -ReinstallPrinter
.\install.ps1 -SkipPrinter
.\install.ps1 -SkipFirewall
.\install.ps1 -KeepServiceOnPrinterFailure
.\install.ps1 -ForceConfig -ReinstallPrinter
.\install.ps1 -PrinterInstallMethod internet-port -ReinstallPrinter
```

参数说明：

- `-InstallDir`：安装目录，默认 `C:\printdog`。
- `-PrinterName`：Windows 中显示的打印机名称，默认 `PrintDog`。
- `-Port`：IPP 监听端口，默认 `631`。
- `-ForceConfig`：覆盖生成新的 `printdog.toml`。
- `-ReinstallPrinter`：如果已有同名打印机，先删除再重新添加。
- `-SkipPrinter`：只安装服务，不添加 Windows 打印机。
- `-SkipFirewall`：不创建防火墙规则。
- `-SkipWindowsFeature`：不自动检查或启用 Windows Internet Printing Client。
- `-SkipStartupCheck`：跳过安装过程中的前台启动自检。一般不建议使用，除非现场需要保留失败状态手工排查。
- `-KeepServiceOnPrinterFailure`：如果服务安装成功但 Windows 打印机添加失败，保留服务和配置，便于手工添加打印机或继续排查。
- `-PrinterInstallMethod`：打印机添加方式，默认 `auto`。可选 `ipp-url`、`internet-port`、`printui-class`、`connection-name`、`printui-connection`，用于旧系统兼容测试或现场排障。

## Windows 版本兼容

安装脚本会按能力自动选择打印机添加方式：

1. 新版 Windows：优先使用 `Add-Printer -IppURL`。
2. 旧版 Windows 10 / Windows Server：如果没有 `-IppURL` 参数，改用 `Internet Port + Microsoft IPP Class Driver`。
3. 继续尝试 `printui.dll + Microsoft IPP Class Driver`。

`connection-name` 和 `printui-connection` 保留为手工排障方法，不放进默认自动链路，因为某些 Windows 会在失败时留下不容易立即删除的 Internet Port。

脚本还会自动检查并尽量启用 `Printing-Foundation-InternetPrinting-Client`。如果系统策略禁止启用 Windows 可选功能，可以先让运维手工启用，或者安装时加 `-SkipWindowsFeature`。

标准安装包面向 Windows 10 / Windows Server 2016 及以上系统。Windows 7/8.1 或更老 Server 属于 legacy 环境：打印机添加脚本会尽量兼容，但需要单独验证 `printdog.exe` 是否能在该系统运行，以及系统是否存在可用的 IPP/Internet Printing 客户端组件。

## 安装脚本做了什么

`install.ps1` 会自动完成：

- 检查管理员权限，必要时自动提权。
- 检查 Windows Print Spooler，并自动启动。
- 检查并尽量启用 Windows Internet Printing Client。
- 检查端口是否被占用。
- 创建 `C:\printdog` 目录结构。
- 备份旧的 `printdog.exe`、`printdog.toml`。
- 复制新的 `printdog.exe`。
- 生成或保留配置文件。
- 前台启动一次 PrintDog 做健康自检，提前发现配置错误、运行库缺失、权限问题或端口问题。
- 注册并启动 Windows 服务 `PrintDog`（开机自启，不依赖 Print Spooler）。
- 如检测到旧版部署遗留的 `PrintDog` 计划任务，自动迁移并删除它。
- 添加 Windows 防火墙入站规则。
- 检查服务 `/health`。
- 添加 Windows IPP 虚拟打印机，并对旧系统自动尝试多种兼容添加方式。
- 失败时尽量回滚已创建的服务、打印机、防火墙规则和文件。

安装日志会写到安装包目录下：

```text
logs/install-*.log
```

PrintDog 服务运行日志按天滚动写到（文件名带日期后缀）：

```text
C:\printdog\logs\printdog.log.<date>
```

## 打印测试

安装完成后执行：

```powershell
.\print-test.ps1 -InstallDir "C:\printdog" -PrinterName "PrintDog"
```

这个脚本会：

- 检查 PrintDog 健康状态。
- 检查 Windows 打印机是否存在。
- 通过 .NET `PrintDocument` 真实调用 Windows 打印系统。
- 等待 PrintDog 收到 job 并进入 `completed`。
- 输出保存下来的文件路径和大小。

## 默认打印机链路性能测试

如果要分析“业务应用/Windows 默认打印机 -> PrintDog”为什么慢，执行：

```powershell
.\default-printer-bench.ps1 -InstallDir "C:\printdog" -PrinterName "PrintDog"
```

脚本会自动保存当前默认打印机，临时切到 `PrintDog`，生成 TXT/RTF/PNG/JPG/BMP fixture，分别通过 Shell、写字板和画图调用 Windows 打印，等待 PrintDog 收到并完成 job，最后恢复原默认打印机并输出 CSV。

也可以加入现场文件：

```powershell
.\default-printer-bench.ps1 -InputPath "D:\samples\a.pdf","D:\samples\b.docx"
```

重点看 CSV 里的：

- `total_ms`：从触发 Windows 打印到 PrintDog job 完成的总耗时。
- `printdog_internal_ms`：PrintDog job 从创建到完成的内部耗时。
- 如果 `total_ms` 很高但 `printdog_internal_ms` 很低，瓶颈在应用启动/渲染/Windows 打印栈，不在 PrintDog 服务端。

## 本地文件快速入队

如果业务系统能拿到本机文件路径，优先走本地文件快速入队，绕开 Windows 默认打印机链路：

```powershell
C:\printdog\printdog.exe --config C:\printdog\printdog.toml submit-path `
  C:\printdog\inbox\a.pdf `
  --printer default `
  --name a-fast
```

必须先在 `printdog.toml` 中启用白名单：

```toml
[local_file]
enabled = true
allowed_roots = ["C:/printdog/inbox"]
```

PrintDog 会拒绝读取白名单目录之外的路径。

## 查看服务和日志

查看 Windows 服务：

```powershell
Get-Service -Name "PrintDog"
C:\printdog\printdog.exe service status
```

改完 `printdog.toml` 后，重启服务即可让新配置生效（不支持热加载）：

```powershell
C:\printdog\printdog.exe service restart
```

查看服务健康状态：

```powershell
Invoke-RestMethod http://127.0.0.1:631/health
```

查看最近日志（文件按天滚动，取最新一个）：

```powershell
Get-Content (Get-ChildItem C:\printdog\logs\printdog.log* |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1) -Tail 100
```

查看最近任务：

```powershell
C:\printdog\printdog.exe --config C:\printdog\printdog.toml jobs --limit 5
```

## 卸载

一键彻底卸载（默认删除 `C:\printdog` 下的所有数据）：

```powershell
.\uninstall.ps1
```

卸载但保留数据和配置：

```powershell
.\uninstall.ps1 -KeepData
```

卸载脚本默认会：

- 停止并删除 Windows 服务 `PrintDog`。
- 删除旧版部署遗留的 `PrintDog` 计划任务（若存在）。
- 停止当前安装目录下的 `printdog.exe` 进程。
- 删除 Windows 打印机。
- 删除 PrintDog 防火墙规则。
- 删除 `PRINTDOG_CONFIG` 机器环境变量。
- 删除 `C:\printdog` 和 `%ProgramData%\printdog`（含数据库、抓包文件、日志、配置）。
  加 `-KeepData` 可保留这两个目录。

## 常见问题

### Add-Printer 找不到 IPP 打印设备

如果日志里出现“找不到与参数名称 IppURL 匹配的参数”，说明这台机器的 PrintManagement 模块比较旧。新版安装脚本会自动走 `printui.dll` 兼容路径；请重新解压最新安装包后再执行：

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -ReinstallPrinter
```

如果服务已经安装成功，只是打印机添加失败，可以保留服务继续排查：

```powershell
powershell -ExecutionPolicy Bypass -File .\install.ps1 -KeepServiceOnPrinterFailure
```

先检查：

```powershell
Invoke-RestMethod http://127.0.0.1:631/health
Get-NetTCPConnection -LocalPort 631
Get-Content (Get-ChildItem C:\printdog\logs\printdog.log* |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1) -Tail 100
```

常见原因：

- PrintDog 没有启动。
- 631 端口被其他程序占用。
- 防火墙阻止访问。
- Windows 打印服务没有运行。
- IPP URL 使用了不可访问的 IP 或主机名。

### 频繁删除重装后 Add-Printer 报错

Windows 会缓存 WSD/IPP 设备身份。测试环境频繁重装时可以：

```powershell
.\install.ps1 -ForceConfig -ReinstallPrinter
```

生产环境不要随意更换 `printer_uuid`，否则 Windows 会认为这是另一台设备。

### 安装失败后怎么办

安装脚本会自动回滚大部分已创建资源。排查时先看：

```text
logs/install-*.log
C:\printdog\logs\printdog.log.<date>
```

如果失败点在 `Starting PrintDog` 或 `Verifying PrintDog startup`，新版脚本会在日志里输出服务状态、进程、端口监听和 stdout/stderr。常见原因：

- 旧的 `C:\printdog\printdog.toml` 被保留，但里面的路径、端口或配置已经不适合当前机器。
- 631 端口被系统组件或安全软件占用，但没有被常规端口检测识别出来。
- 安全软件或系统策略阻止 `printdog.exe` 运行。
- 运行账号无法读写配置里的数据库或文件存储目录。

如果确认可以覆盖旧配置，优先重试：

```powershell
.\install.ps1 -ForceConfig -ReinstallPrinter
```

如果要同时改端口，例如改成 `8631`：

```powershell
.\install.ps1 -Port 8631 -ForceConfig -ReinstallPrinter
```

注意：如果 `C:\printdog\printdog.toml` 已存在，并且没有加 `-ForceConfig`，安装器会保留旧配置。新版脚本在发现旧配置端口和命令行 `-Port` 不一致时会直接报错，避免“看起来传了 8631，实际还在用旧端口”的误判。

如果只想重装打印机：

```powershell
.\install.ps1 -ReinstallPrinter
```

如果要完全重新生成配置：

```powershell
.\install.ps1 -ForceConfig -ReinstallPrinter
```
