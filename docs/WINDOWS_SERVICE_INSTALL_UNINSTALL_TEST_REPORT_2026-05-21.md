# Windows 服务安装/卸载真机测试报告（2026-05-21）

## 环境

- 机器：`DESKTOP-ND9Q6KB\fdl`
- 系统：Windows 10 专业版 `10.0.19045`
- 权限：管理员
- 仓库：`D:\gitSelfPro\printdog`
- 测试日期：2026-05-21

## 本次真机测试前补的代码

1. `src/service.rs`
   - `service install` 创建服务后，改用更完整的 service access mask：
     `QUERY_CONFIG | CHANGE_CONFIG | START | DELETE`
   - 目的：修复真机上 `update_failure_actions(...)` 报 `Access denied (os error 5)`，导致“服务能创建但崩溃自动重启策略配不上”。

2. `scripts/v4_dev_install.ps1`
   - `Update-DriverVer` 不再直接使用本地日期写 `DriverVer`。
   - 现在只把“日期”钳到不晚于 UTC，但版本号仍保留本地时间递增。
   - 目的：修复 UTC+ 时区在本地凌晨执行时，`inf2cat` 报 `DriverVer set to a date in the future`。

3. `scripts/v4_dev_uninstall.ps1`
   - 默认卸载现在额外清理：
     - 旧 `PrintDog` IPP 打印机
     - 相关端口
     - `PrintDog IPP*` 防火墙规则

4. `packaging/windows/uninstall.ps1`
   - 默认卸载现在额外清理：
     - `PrintDog V4` 打印机
     - `PRINTDOGV4PORT`
     - `PrintDog.inf` / `PrintDog Virtual Printer`
     - `CN=PrintDog Test Signing Cert`

## 测试结果摘要

- `scripts/v4_dev_install.ps1`：通过
- `scripts/v4_dev_uninstall.ps1`：通过
- `packaging/windows/install.ps1`：通过
- `packaging/windows/uninstall.ps1`：通过
- `printdog service restart` 重读配置：通过
- `driver doctor` 第 10 项查 Windows 服务：通过

## 详细实测

### 1. `scripts/v4_dev_uninstall.ps1` 默认全清

测试前机器上存在：

- 旧 `PrintDog` 计划任务
- `PrintDog V4` 打印机
- `C:\printdog`
- `%ProgramData%\printdog`
- `PrintDog.inf` 驱动包

执行：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\v4_dev_uninstall.ps1
```

结果：

- 成功删除旧 `PrintDog` 计划任务
- 成功删除 `PrintDog V4` 和残留 `PrintDog`
- 成功删除 `PRINTDOGV4PORT`
- 成功删除 `oem111.inf` / `oem114.inf`
- 成功删除测试证书
- 成功删除 `C:\printdog` 与 `%ProgramData%\printdog`

卸载后复核：

- `Win32_Service(Name='PrintDog')` 不存在
- `Get-ScheduledTask PrintDog` 不存在
- `Get-Printer PrintDog/PrintDog V4` 不存在
- `Get-PrinterPort PRINTDOGV4PORT` 不存在
- `pnputil /enum-drivers` 中无 `PrintDog.inf`
- 三个证书库里无 `CN=PrintDog Test Signing Cert`

### 2. `scripts/v4_dev_install.ps1` 干净安装

执行：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\v4_dev_install.ps1 -SkipBuild -ForceConfig
```

第一次真机执行暴露出两个真实问题：

1. `inf2cat` 报 `DriverVer set to a date in the future`
2. `printdog.exe service install` 在 `update_failure_actions` 时报 `拒绝访问`

修补后再次执行，完整通过。

关键结果：

- `PrintDog.inf` 安装成功
- `PrintDog V4` 安装成功
- `PrintDog` Windows 服务安装成功
- 服务状态：`Running`
- 服务账户：`LocalSystem`
- 启动方式：`Auto`
- 依赖：`Spooler`
- `binPath`：`C:\printdog\printdog.exe service run --config C:\printdog\printdog.toml`
- 崩溃恢复策略：
  - 5s 后重启
  - 15s 后重启
  - 60s 后重启
- 服务日志已落盘：
  - `C:\printdog\logs\printdog.log.2026-05-20`

命令验证：

```powershell
C:\printdog\printdog.exe --config C:\printdog\printdog.toml driver doctor
```

结果：

- `10 OK / 0 FAIL`

其中第 10 项为：

- `Windows service "PrintDog" registered, state = Running, start type = Auto`

### 3. `printdog service restart` 确认“重读配置生效”

验证方法：

1. 把 `C:\printdog\printdog.toml` 中 `[server].port` 从 `631` 改成 `8631`
2. 执行：

```powershell
C:\printdog\printdog.exe service restart
```

结果：

- `http://127.0.0.1:631/health` 变为不可达
- `http://127.0.0.1:8631/health` 返回 `status=ok`

随后把端口改回 `631`，再次执行 `service restart`，验证恢复正常。

结论：

- 服务不是热加载
- `service restart` 会干净停再起，并重新读取 `printdog.toml`

### 4. `scripts/v4_dev_install.ps1` 自动迁移旧计划任务

先人工造一个旧任务：

```powershell
schtasks.exe /Create /TN PrintDog /SC ONSTART /RU SYSTEM /TR "cmd.exe /c exit 0" /F
```

再重跑：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\v4_dev_install.ps1 -SkipBuild -ForceConfig
```

安装输出明确出现：

```text
Removing legacy scheduled task 'PrintDog' (superseded by the Windows service)
```

结论：

- `v4_dev_install.ps1` 会自动迁移并删除旧 `PrintDog` 计划任务

### 5. `packaging/windows/uninstall.ps1` 默认全清

在一个运行中的 v4 安装上，再人工造一个旧任务后执行：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File packaging\windows\uninstall.ps1
```

结果：

- 成功删除 `PrintDog` 服务
- 成功删除旧 `PrintDog` 计划任务
- 成功删除 `PrintDog V4`
- 成功删除 `PRINTDOGV4PORT`
- 成功删除 `PrintDog.inf` / `PrintDog Virtual Printer`
- 成功删除测试证书
- 成功删除 `PRINTDOG_CONFIG`
- 成功删除 `C:\printdog`

这一步直接证明：

- `packaging/windows/uninstall.ps1` 现在确实具备“彻底卸载”能力，不再只处理生产 IPP 路径

### 6. `packaging/windows/install.ps1` 安装服务并迁移旧任务

为了不往仓库根目录放 `printdog.exe`，使用临时 staging 目录：

- `D:\gitSelfPro\printdog\.codex-tmp\windows-package-smoke`

临时包内放入：

- `printdog.exe`
- `install.ps1`
- `uninstall.ps1`
- `print-test.ps1`
- `default-printer-bench.ps1`

先人工造旧任务：

```powershell
schtasks.exe /Create /TN PrintDog /SC ONSTART /RU SYSTEM /TR "cmd.exe /c exit 0" /F
```

再执行：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:\gitSelfPro\printdog\.codex-tmp\windows-package-smoke\install.ps1 -ForceConfig
```

结果：

- 前台启动自检通过
- 输出明确出现：
  - `Found legacy 'PrintDog' scheduled task; migrating to a Windows service.`
- 服务安装成功并运行
- `PrintDog` 打印机创建成功
- 驱动：`Microsoft IPP Class Driver`
- 端口：WSD 端口
- 崩溃恢复策略通过 `sc.exe qfailure PrintDog` 验证存在
- 服务日志已落盘：
  - `C:\printdog\logs\printdog.log.2026-05-20`

临时包日志：

- 安装日志：`D:\gitSelfPro\printdog\.codex-tmp\windows-package-smoke\logs\install-20260521-004013.log`

结论：

- `packaging/windows/install.ps1` 已改为注册 Windows 服务
- 会自动迁移并删除旧 `PrintDog` 计划任务

### 7. `packaging/windows/uninstall.ps1 -KeepData`

在生产安装完成后执行：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:\gitSelfPro\printdog\.codex-tmp\windows-package-smoke\uninstall.ps1 -KeepData
```

结果：

- 服务已删
- 打印机已删
- 防火墙规则已删
- `C:\printdog` 保留
- `C:\printdog\printdog.toml` / `printdog.exe` / `logs` / `data` / `files` 仍在

临时包日志：

- 卸载日志：`D:\gitSelfPro\printdog\.codex-tmp\windows-package-smoke\logs\uninstall-20260521-004105.log`

结论：

- `-KeepData` 语义正确：只保留数据目录，不保留服务/打印机

### 8. `packaging/windows/uninstall.ps1` 再次默认全清

随后再执行一次默认卸载：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File D:\gitSelfPro\printdog\.codex-tmp\windows-package-smoke\uninstall.ps1
```

结果：

- `C:\printdog` 被成功删除
- 机器回到干净状态

临时包日志：

- 卸载日志：`D:\gitSelfPro\printdog\.codex-tmp\windows-package-smoke\logs\uninstall-20260521-004135.log`

## 最终机器状态

测试全部结束后复核：

- 无 `PrintDog` Windows 服务
- 无 `PrintDog` 计划任务
- 无 `PrintDog` / `PrintDog V4` 打印机
- 无 `PRINTDOGV4PORT`
- `pnputil /enum-drivers` 中无 `PrintDog.inf`
- 无 `CN=PrintDog Test Signing Cert`
- 无 `PRINTDOG_CONFIG` 机器环境变量
- 无 `C:\printdog`
- 无 `%ProgramData%\printdog`

## 未覆盖项

以下两项本次没有实跑：

1. 真机重启后自动拉起服务
   - 代码与服务配置已验证为 `Auto + Spooler + failure actions`
   - 但本次未实际重启机器

2. 从真实桌面应用发起一次打印任务
   - 本次聚焦“服务安装/卸载、迁移、重启、彻底清理”
   - 未额外跑 Notepad / `print-test.ps1`

