# printdog v4 驱动 — 真机 dogfood 测试文档（P3-7）

本文件给 P3-7 阶段用：把 v4 虚拟打印机装在自己主力机上，按下面的步骤
验证一遍，再连续日常使用 1–2 周，确认稳定后即可宣布 printdog 项目结项。

> 名词约定（别混）：
> - **printdog** = 项目名。
> - **v4** = Windows 驱动模型代次，是 printdog 内部一条驱动主线，不是项目名。
> - **PrintDog V4** = v4 驱动安装出来的那台打印机设备的名字。
> - 打印模式是 `dry-run`：PrintDog V4 **不出纸**，它把打印内容**捕获成 PDF**
>   存盘。「成功」= 对应的 PDF 文件生成且内容正确，不是纸质输出。

---

## 0. 测试目标

| # | 验证项 | 通过标准 |
|---|--------|----------|
| T1 | 驱动 + daemon 能装上 | `v4_dev_install.ps1` 无报错结束 |
| T2 | 自检全绿 | `driver doctor` = 10 OK / 0 FAIL（管理员态） |
| T3 | 真打印链路通 | `v4_full_e2e.ps1` §0–§6 全绿，§6 新 job `status=completed` |
| T4 | 开机自启 | 重启后未登录即可访问 `/health`，Windows 服务 `PrintDog` 在 Running |
| T5 | 队列不残留（task #7 根因修复验证）| 每次打印后 `Get-PrintJob` 为空；e2e §0.5 恒 `before_count=0` |
| T6 | 日常可用 | 1–2 周日常打印无崩溃、PDF 内容正确（含纸张/方向） |

---

## 1. 前置条件

- 管理员权限的 PowerShell（脚本会自检，非管理员直接报错）。
- 已安装 Rust 工具链（`v4_dev_install.ps1` 会 `cargo build -p printdog-filter --release`）。
- Windows SDK / WDK 在 PATH 上（脚本需要 `signtool` 和 `inf2cat`）。
- `target\release\pdfium.dll` 存在；缺了先跑 `scripts\fetch_pdfium.ps1`。
- 仓库根目录：`D:\gitSelfPro\printdog`。

检查 test signing 是否已开（已开过就不用重启）：

```powershell
bcdedit /enum | Select-String testsigning
```

`testsigning Yes` = 已开。若是 `No` 或没有这行，首次安装会自动开启，**需要重启一次**。

---

## 2. 阶段 A — 部署 + 冒烟（一键）

推荐用一键部署脚本。它会自动 UAC 提权，不用先手开管理员 PowerShell——
在资源管理器里右键 `scripts\v4_deploy.ps1` →「使用 PowerShell 运行」，
或在任意 PowerShell 窗口里执行：

```powershell
cd D:\gitSelfPro\printdog
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_deploy.ps1
```

`v4_deploy.ps1` 一条命令跑完阶段 A + 阶段 B：

1. 自动 UAC 提权（弹一次确认框）。
2. 调 `v4_dev_install.ps1 -ForceConfig`：编译 filter → 装 v4 驱动 → 装 daemon
   + 注册开机自启 + 启动并等 `/health=ok`。
3. 若本次刚开启 Windows 测试签名：提示重启；**重启后再跑一次本脚本**即可
   （脚本幂等，可反复跑，自动跳过已完成的步骤）。
4. 否则接着调 `v4_full_e2e.ps1 -SkipSanity -SkipInstall` 做冒烟自测，解析报告
   打印一目了然的成功 / 失败总结。

改完 filter 代码想重新部署，直接再跑一次本脚本。只想装、不跑自测就加
`-SkipSmokeTest`。

**验收 T1**：脚本结尾打印绿色 `[OK] 部署 ... PrintDog V4 已就绪`，没有红色
`[失败]`。一键脚本跑通即同时满足阶段 A 与阶段 B 的验收。

确认设备装上了：

```powershell
Get-Printer -Name "PrintDog V4"
```

### 部署到另一台没装 WDK 的测试机

上面的一键脚本要在**有 Windows WDK 的开发机**上跑——它现场调用 `inf2cat`
和 `signtool`。要把驱动装到**另一台干净测试机**（没装 WDK、没有 Rust、没有
git 仓库）时，改用「先打包、再部署」两步：

**第 1 步 · 在开发机出包**（不需要管理员）：

```powershell
cd D:\gitSelfPro\printdog
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_package.ps1
```

`v4_package.ps1` 把 WDK 相关的两步（inf2cat 生成 `PrintDog.cat`、signtool
代码签名）在开发机上做完，产出一个自包含文件夹：

```
target\dist\printdog-v4-deploy\   （+ 同名 .zip）
```

里面是**已签好名**的驱动文件 + 一份公钥证书 `PrintDog-cert.cer` + 安装脚本
+ 文档。改完 filter 代码想重新出包，直接再跑一次本脚本。

**第 2 步 · 在目标机安装**：把 `printdog-v4-deploy\` 文件夹（或解压 zip）
整个拷到目标机任意位置，双击里面的 `INSTALL.cmd`。它走 `v4_deploy.ps1`
自动 UAC 提权 → 安装 → 冒烟自测，全程只用 Windows 自带工具
（`pnputil` / `bcdedit` / `Add-Printer` + SCM 服务注册），**目标机不需要 WDK**。

> 注意：目标机**仍然需要**开测试签名模式并重启一次——证书是自签的，不是
> WHQL/EV。本流程只消除 WDK 依赖，不消除测试签名。首次双击 `INSTALL.cmd`
> 若提示「刚开启测试签名」，重启后再双击一次即可（脚本幂等）。

详细说明见部署包里的 `README-DEPLOY.txt`。

### 手动分步（备选 / 调试用）

想单独控制每一步、或排查安装过程时，可以不用一键脚本，手动分步跑。
在**管理员 PowerShell** 里，从仓库根目录执行：

```powershell
cd D:\gitSelfPro\printdog
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_dev_install.ps1 -ForceConfig
```

`v4_dev_install.ps1` 做的事：编译 filter → 暂存驱动文件 → inf2cat 生成 cat →
自签证书并装进 TrustedPublisher/Root → 签名 DLL+cat → 开 test signing →
`pnputil` 装驱动 → `Add-Printer "PrintDog V4"` → 暂存 daemon 并注册开机自启
Windows 服务 `PrintDog`。

- 安装目录默认 `C:\printdog`；配置默认 `C:\printdog\printdog.toml`。
- `-ForceConfig` 会覆盖旧 `printdog.toml`。想保留手改过的配置就去掉它。
- 如果上面 `bcdedit` 显示 test signing 是 `No`：脚本会开启它并提示
  **REBOOT REQUIRED**——重启后再继续阶段 B。

**验收 T1（手动路径）**：脚本最后没有红色报错、正常结束；
`Get-Printer -Name "PrintDog V4"` 能看到设备。

---

## 3. 阶段 B — 冒烟测试（自动 e2e）

> 用一键 `v4_deploy.ps1` 部署的话，阶段 B 已自动跑完——直接看它结尾打印的
> 成功 / 失败总结即可，可跳到阶段 C。下面是单独跑冒烟测试（走了手动分步
> 部署、或想重测）时的说明。

驱动已装好，跑回归脚本验证整条真链路（app → spooler → filter → pipe → daemon）：

```powershell
cd D:\gitSelfPro\printdog
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_full_e2e.ps1 -SkipSanity -SkipInstall
```

脚本各段：

| 段 | 内容 | 期望 |
|----|------|------|
| §0 | 前置检查（admin / rustc / pdfium / testsigning） | OK |
| §0.5 | 清残留打印队列 | **OK 且 `before_count=0`**（见 T5） |
| §3 | `driver doctor` | `ok=10 fail=0`（管理员态） |
| §4 | 记录当前 job 基线 | OK |
| §5 | .NET PrintDocument 打一份带 marker 的探针文档到 PrintDog V4 | PrintPage fired |
| §6 | 轮询 `/jobs` 等新 job 进 completed | `status=completed` |

报告落在 `target\p3_6-report-YYYY-MM-DD\P3_6_VERIFY_REPORT.md`，逐段一张表。

**验收 T3**：报告里 §0–§6 全部 `OK`。
**验收 T5（关键）**：§0.5 那行是 `before_count=0`。这是 task#7（filter 写
`IPrintWriteStream`）根因修复是否生效的直接证据——队列没有上次跑残留的
`Error,Retained` spool。若连续多次跑都是 0，说明修复生效。

单独跑一次自检也行：

```powershell
C:\printdog\printdog.exe --config C:\printdog\printdog.toml driver doctor
```

**验收 T2**：管理员态期望 `10 OK / 0 FAIL`；非管理员态期望 `9 OK / 1 SKIP`
（只有 test signing 那项需要管理员才能查；服务状态走 CIM 查询，非管理员也能拿到）。

---

## 4. 阶段 C — 开机自启验证

1. 记下当前时间，重启机器：
   ```powershell
   shutdown /r /t 0
   ```
2. 重启后**先不要登录**（或刚进桌面立刻操作），打开 PowerShell：
   ```powershell
   Invoke-RestMethod http://127.0.0.1:631/health
   Get-Service -Name PrintDog | Select-Object Name,Status,StartType
   ```

**验收 T4**：`/health` 返回 `status=ok`；服务 `Status=Running`。
（daemon 由 Windows 服务自启拉起，不依赖 Spooler，无需登录会话。）

---

## 5. 阶段 D — 日常 dogfood（1–2 周）

把 PrintDog V4 当成日常的「打印到 PDF」工具用。**不需要**改默认打印机——
在各应用的打印对话框里直接选 `PrintDog V4` 即可。

每天覆盖不同来源，建议至少各打几次：

- 记事本 / 文本编辑器
- 浏览器（网页打印，Chrome/Edge）
- WPS / Office（docx / xlsx）
- PDF 阅读器
- 图片查看器
- 不同纸张（A4、Letter）和方向（纵向、横向）各试一次 —— 验证 P3-9 真值提取

每次打印后做一次**单次验收**：

```powershell
# 1. 看最近的 job
Invoke-RestMethod "http://127.0.0.1:631/jobs?limit=5" | Format-Table id,status,size_bytes,created_at

# 2. 打印队列必须是空的（task #7 验证：不留 Error/Retained）
Get-PrintJob -PrinterName "PrintDog V4"
```

- job `status` 应为 `completed`。
- `Get-PrintJob` 应该**没有输出**（队列空）。若出现 `Error` / `Retained`
  的残留 job，记下来——这正是 task#7 要消除的现象。
- 打开生成的 PDF 核对内容：
  ```text
  C:\printdog\files\jobs\<job_id>\<name>.pdf
  C:\printdog\files\jobs\<job_id>\metadata.json
  ```
  PDF 能正常打开、内容/纸张/方向与打印时选的一致。

**验收 T6**：1–2 周内没有 daemon/filter 崩溃、没有打印卡死、PDF 内容都正确、
test signing 没被 Windows 更新冲掉（重启后 `bcdedit` 仍是 `Yes`）。

### 测试记录表（边用边填）

| 日期 | 来源应用 | 纸张/方向 | job status | 队列残留? | PDF 正确? | 备注 |
|------|----------|-----------|------------|-----------|-----------|------|
| | 记事本 | A4 纵向 | | | | |
| | 浏览器 | A4 纵向 | | | | |
| | WPS docx | A4 纵向 | | | | |
| | WPS xlsx | A4 横向 | | | | |
| | PDF 阅读器 | Letter 纵向 | | | | |
| | 图片 | A4 横向 | | | | |
| ... | | | | | | |

### 用 [capture] 把 PDF / 日志导到指定目录

默认 filter 日志写在 `%ProgramData%\PrintDog\filter`,渲染出的 PDF 只走管道、
不落盘。想把它们导到自己指定的干净目录,在 `C:\printdog\printdog.toml` 里加一段
`[capture]`(完整注释见仓库根的 `printdog.example.toml`):

```toml
[capture]
pdf_dir = "D:/PrintDogOut"    # 渲染出的 PDF 副本(平铺、干净)。留空 = 不导出
log_dir = "D:/PrintDogLogs"   # 日志 + 诊断。留空 = %ProgramData%\PrintDog\filter
retention_days = 0            # 默认关闭每任务输入诊断;排查时临时改成 7
log_level = "info"            # error|warn|info|debug|trace
```

- **PDF 与日志目录分开配**:`pdf_dir` 只放干净 PDF(`printdog-<时间戳>-<id>.pdf`)，不要和
  `log_dir` 指到同一个目录；
  `log_dir` 放滚动日志(`filter-<pid>.<日期>.log`)和每个任务的诊断
  (`diagnostics\<job_uuid>\` 下的 `input.pdf`/`input.xps` + `ticket.json`,渲染失败时再加
  一份 `error.log`)。两者各自可单独留空。
- 改配置后要让 filter 重新读取:重跑阶段 A——`v4_deploy.ps1` / `v4_dev_install.ps1`
  会顺带对配的目录授权 LocalService 写权限,并设好 `PRINTDOG_CONFIG`。
- **`retention_days` 语义**:`N>0` 删除 `log_dir` 里超过 N 天的诊断/滚动日志;
  `0` = 关闭诊断(不写 xps / ticket json / 滚动日志,只产出干净 PDF;**异常
  日志仍照写**)。`pdf_dir` 永不自动清理,自行管理。
- 捕获是**额外副本**,不改变打印链路——job 照常经 daemon 完成打印。

打印一份文档后到配置目录里核对:

```powershell
Get-ChildItem D:\PrintDogOut\printdog-*.pdf | Sort-Object LastWriteTime | Select-Object -Last 3
Get-ChildItem D:\PrintDogLogs -Recurse
```

---

## 6. 出问题怎么排查

遇到打印卡住、PDF 不对、job 不出现等情况，按 `docs\V4_TROUBLESHOOTING.md`
逐节排查。最常用的几条：

```powershell
# daemon 日志（服务日志按天滚动，取最新一个）
Get-Content (Get-ChildItem C:\printdog\logs\printdog.log* |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1) -Tail 100

# filter 日志（filter-<pid>.<日期>.log；配了 [capture] log_dir 则在那个目录）
Get-Content (Get-ChildItem "$env:ProgramData\PrintDog\filter\filter-*.log" |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1).FullName -Tail 100

# 打印队列状态
Get-PrintJob -PrinterName "PrintDog V4"

# 自检
C:\printdog\printdog.exe --config C:\printdog\printdog.toml driver doctor
```

典型故障指纹见 `V4_TROUBLESHOOTING.md` §9.5（队列卡 `Error,Retained`）。
注意：task#7 修复已合入，**装的是新 filter 的话这个故障不应再出现**；
若仍出现，说明装的 filter 是旧的，重跑阶段 A 重新安装。

碰到新坑：复现后抓 `target\p3_6-report-*\06_diag\` 三件套日志，修完按
`V4_TROUBLESHOOTING.md` 体例补一节。

---

## 7. 收尾

dogfood 1–2 周、T1–T6 全部通过后：

1. 在 `docs\V4_DRIVER_PLAN.md` §6.1 把 P3-7 标 ✅，§6.3 加一条进度日志。
2. 更新 `docs\V4_DRIVER_PLAN.md` §12 状态块为「P3 主线完结」。
3. 更新 `docs\NEXT_SESSION_HANDOFF.md`。

至此 printdog 的 v4 驱动主线结项（P4 EV/WHQL、P5 GA 已永久 deferred）。

### 卸载（需要回滚时）

```powershell
cd D:\gitSelfPro\printdog
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_dev_uninstall.ps1
```

默认就是一键彻底卸载（含服务、驱动、打印机、测试证书、`C:\printdog` 数据目录），
脚本会自动 UAC 提权。加 `-KeepData` 保留 `C:\printdog`；加 `-KeepTestCert`
保留测试证书；加 `-DisableTestSigning` 关掉 test signing（需重启）。
