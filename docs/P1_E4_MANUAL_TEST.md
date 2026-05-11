# P1-E4 手测交接文档

> 给到 Codex 在 Windows + admin + WDK 机器上跑的清单。
> 配套：`docs/V4_DRIVER_PLAN.md`、`docs/V4_DRIVER_ARCHITECTURE.md`。
>
> **目标**：验证 P1 阶段所有代码在真实 Windows 打印栈中能正确运转。
> **不验证**：PDF 输出质量（P1 阶段输出是原 XPS 字节，P2 才换真 PDF）。
>
> **交回我什么**：按 §9 的报告模板填好结果发回。每一项失败都要带上 §8 列的"必交日志"。

---

## 0. 用法说明

- 按章节顺序跑，每一节都有 **目的 / 命令 / 预期 / 失败处理**。
- 命令前缀约定：
  - `PS>` → 普通 PowerShell
  - `PS#>` → 必须 **管理员** PowerShell
  - `>` → 任意 shell（cmd / pwsh 都行）
- 把每一步**实际**输出存档（用 `Tee-Object` 或 `> log.txt`）。报告时附文件名即可，不必贴全文。
- 任何一步失败 **立即停止往下**，按 §8 的速查诊断或直接报告。
- 如果某一步说"跳过"，写 `SKIP: <原因>`。

---

## 1. 系统先决条件

不满足就别开始跑——先装齐再说。

| 项 | 怎么验证 | 不达标怎么办 |
|---|---|---|
| Windows 10 1809+ / 11 / Server 2019+ | `[Environment]::OSVersion` | 升级或换机 |
| Visual Studio 2022 with "Desktop development with C++" | `where cl.exe` 能找到 | VS Installer 装 C++ workload |
| Windows 11 SDK ≥ 10.0.22621 | `dir "C:\Program Files (x86)\Windows Kits\10\Include"` 看版本目录 | VS Installer 加 SDK |
| Windows Driver Kit (WDK) 同 SDK 版本 | `dir "C:\Program Files (x86)\Windows Kits\10\bin"` 找 `inf2cat.exe` | https://learn.microsoft.com/windows-hardware/drivers/download-the-wdk |
| Rust 1.81+ + `x86_64-pc-windows-msvc` toolchain | `rustup show` 看 active toolchain | `rustup default stable-msvc` |
| **Admin 权限** | `whoami /groups` 含 `BUILTIN\Administrators` | UAC 提权或换账户 |
| **测试机不是生产机** | — | 必须！测试会启 testsigning + 装未 WHQL 驱动 |
| Sysinternals **DebugView** | 下载即可：https://learn.microsoft.com/sysinternals/downloads/debugview | 一定要装，否则看不到 filter 日志 |

启动 DebugView，菜单：**Capture → Capture Global Win32** ✅ + **Capture → Capture Events** ✅。先放着别关。

---

## 2. 测试前 sanity check

### 2.1 全量单元测试通过

**目的**：保证测试机上的源码和我开发时一致，没被 git 状态污染。

```ps>
cd D:\gitSelfPro\printdog   # 或仓库实际路径
cargo fmt --all -- --check
cargo test --workspace
```

**预期**：

```
test result: ok. 35 passed; 0 failed; ...     # printdog (daemon)
test result: ok. 22 passed; 0 failed; ...     # printdog-filter
test result: ok. 18 passed; 0 failed; ...     # printdog-wire
```

合计 **75 passed**。`cargo fmt --check` 退出码 0。

**失败处理**：把整段 stderr 存为 `01_cargo_test.log` 报告。**不要继续往下**——基线没绿，后面所有结果都不可信。

### 2.2 Filter cdylib 单独构建

**目的**：验证 `windows-rs` + `windows-implement` 在测试机上正确解析 `IPrintPipelineFilter` 等接口（这是 P1-Y1 已经在我开发机上验证过的，但 SDK 版本差异可能导致重现）。

```ps>
cargo build --release -p printdog-filter
```

**预期**：

```
   Compiling printdog-filter v0.1.0 (...)
    Finished `release` profile [optimized] target(s) in N.NNs
```

且 `target\release\printdog_filter.dll` 存在。

**失败处理**：

- 如果出现 `unresolved import windows::Win32::Graphics::Printing::IPrintPipelineFilter`：windows-rs 元数据缺，需要换 `windows-bindgen`。这是阻塞项，立刻停下报告。
- 其他错误：保存为 `02_filter_build.log` 报告。

---

## 3. 测试 A：v4 驱动安装链路

### 3.1 启用 test signing（一次性）

**目的**：未签名 / 自签名驱动需要它。

```ps#>
bcdedit /enum '{current}' | Select-String testsigning
```

如果输出含 `Yes` → 跳到 §3.2。

如果含 `No` 或没这条：

```ps#>
bcdedit /set testsigning on
```

**预期输出**：`The operation completed successfully.`

**然后必须重启**。重启后再运行 `bcdedit /enum '{current}' | Select-String testsigning` 确认是 `Yes`。

如果开机后桌面右下角出现 `Test Mode` 水印——正常，说明生效了。

### 3.2 跑安装脚本

**目的**：一键完成 `inf2cat` + `signtool` + `pnputil /add-driver` + `Add-Printer`。

```ps#>
cd D:\gitSelfPro\printdog
pwsh -NoProfile -File scripts\v4_dev_install.ps1 *> 03_v4_install.log
```

**预期**（关键 milestone，`03_v4_install.log` 中应能看到）：

```
==> cargo build -p printdog-filter --release
    Finished `release` profile ...
==> Staged driver package at <repo>\target\v4-staging
==> inf2cat /driver:<...>/v4-staging /os:10_X64,Server10_X64
Signability test complete.
==> Creating self-signed cert: CN=PrintDog Test Signing Cert  (or "found existing")
==> Installing cert into LocalMachine\Root
==> Installing cert into LocalMachine\TrustedPublisher
==> signtool sign DLL
Successfully signed: ...\printdog_filter.dll
==> signtool sign CAT
Successfully signed: ...\PrintDog.cat
==> pnputil /add-driver ...\PrintDog.inf /install
Driver package added successfully.
Driver package installed successfully.
==> Adding port PRINTDOGV4PORT
==> Add-Printer -Name PrintDog V4 -DriverName "PrintDog Virtual Printer" -PortName PRINTDOGV4PORT

INSTALL COMPLETE.
```

**失败处理**：

| 现象 | 大概率原因 | 怎么处理 |
|---|---|---|
| `inf2cat` 找不到 | WDK 没装 / 没在 PATH | §1 装 WDK |
| `inf2cat` 报 `Signability test failed` 加 `22.9.7 DriverVer` | INF 里 DriverVer 日期格式 | 报 `inf2cat_failure.log`，复制完整输出 |
| `signtool` exit ≠ 0 | 证书没装到 TrustedPublisher / Root | 检查 `Get-ChildItem Cert:\LocalMachine\Root \| Where-Object Subject -eq 'CN=PrintDog Test Signing Cert'` |
| `pnputil /add-driver` 报 `0xE0000247` | INF 解析错误 | 报 `pnputil_failure.log` 全文 + INF 文件 |
| `pnputil /add-driver` 报 `0xE0000242` | 未签名 / cert 不被信任 | 重启确认 testsigning 生效；重新跑 §3.2 |
| `Add-Printer` 报 `驱动程序未安装` | `pnputil` 装上但驱动名字不匹配 | `pnputil /enum-drivers \| Select-String PrintDog` 看实际 published name；INF 里 driver name 不一致是 bug |

**通过标准**：`INSTALL COMPLETE.` 出现 + 命令退出码 0。

### 3.3 验证驱动 / 打印机注册

**目的**：从 Windows 视角看是否真的装上了。

```ps#>
Get-Printer -Name "PrintDog V4" | Format-List Name, DriverName, PortName, PrinterStatus
pnputil /enum-drivers | Select-String -Context 0,8 "PrintDog.inf"
```

**预期**：

```
Name           : PrintDog V4
DriverName     : PrintDog Virtual Printer
PortName       : PRINTDOGV4PORT
PrinterStatus  : Normal

Original Name : PrintDog.inf
Provider Name : PrintDog
Class Name    : Printer
...
```

存为 `04_printer_registered.log`。

**失败处理**：如果 `Get-Printer` 报"找不到"，说明 `Add-Printer` 静默失败。回 §3.2 看脚本输出。

### 3.4 doctor 命令体检

**目的**：验证 `printdog driver doctor` 能识别已装好的驱动 + 打印机。

```ps#>
printdog driver doctor *> 05_doctor.log
echo "EXITCODE=$LASTEXITCODE"
```

**预期**：所有 7 项是 `[OK]`，退出码 0。`[pipe].enabled` 这一项可能 FAIL（daemon 还没启动 + 配置可能没开），先记着。

存为 `05_doctor.log`。

---

## 4. 测试 B：手动打印端到端

这是 P1 链路的最终验证：应用 → spooler → filter → pipe → daemon → SQLite → completed job。

### 4.1 准备 daemon 配置

**目的**：开 `[pipe].enabled = true`，daemon 才会监听 v4 pipe。

```ps>
cd D:\gitSelfPro\printdog
copy printdog.example.toml printdog.toml
```

编辑 `printdog.toml`，**确认这几段**（必要时改）：

```toml
[server]
host = "127.0.0.1"
port = 8642

[print]
mode = "dry-run"        # 测试时用 dry-run，不真打印

[pipe]
enabled = true          # ← 关键
# name_prefix 保持默认即可
# relax_acl_for_dev = false  ← 严格 ACL（生产配置）
```

### 4.2 启动 daemon

**目的**：让 daemon 拉起 pipe acceptor 监听 `\\.\pipe\printdog\spool\v1`。

开新 PowerShell（管理员可选；普通用户 OK 因为开发模式 ACL 也允许 current user）：

```ps>
cd D:\gitSelfPro\printdog
$env:RUST_LOG = "printdog=info,tower_http=info"
.\target\release\printdog.exe --config printdog.toml serve *> 06_daemon.log
```

或者用 `cargo run`：

```ps>
$env:RUST_LOG = "printdog=info"
cargo run --release -- --config printdog.toml serve *> 06_daemon.log
```

**预期**（`06_daemon.log` 头几行）：

```
INFO printdog listening addr=127.0.0.1:8642
INFO limits configured max_inflight_uploads=32 max_concurrent_pipe_accepts=16 max_concurrent_jobs=32
INFO pipe acceptor starting pipe_name=\\.\pipe\printdog\spool\v1 max_instances=16
INFO pipe ACL: strict (LocalSystem + LocalService + Admins + current user)
```

**特别注意第 4 行** `pipe ACL: strict ...` —— 这是 R5 任务的产出，要确认看到。

**失败处理**：如果 ACL 行报 error，说明 `build_v4_pipe_security` 失败。把 06_daemon.log 全文报告。

让 daemon 在前台跑着别动。

### 4.3 doctor 复测（这次应该全绿）

新开 PowerShell：

```ps>
printdog driver doctor *> 07_doctor_after_serve.log
echo "EXITCODE=$LASTEXITCODE"
```

**预期**：7 项全 `[OK]`，退出码 0。

### 4.4 从 Notepad 打印（核心步骤）

**目的**：触发 `PrintFilterPipelineSvc` 加载 `printdog_filter.dll`，调用 COM trampoline，写帧到 daemon。

打开 DebugView（确认 Capture Global Win32 还开着），清空当前内容（Edit → Clear Display）。

操作：

1. 开 Notepad，输入 "P1-E4 Hello PrintDog"，保存为 `C:\Temp\p1e4.txt`
2. File → Print → 选 **PrintDog V4** → Print
3. 等几秒

**预期**：

#### 4.4.1 DebugView 看到 filter 日志

DebugView 里应出现一连串 `printdog_filter` 开头的日志，至少包含：

```
[printdog_filter] init tracing
[printdog_filter] InitializeFilter received property bag
[printdog_filter] StartOperation begin
[printdog_filter] perf pipe.connection ... (or similar)
```

如果一行 filter 日志都没看到 → 关键失败，见 §8.1。

DebugView 整窗截屏存为 `08_debugview.png`，菜单 File → Save 存为 `08_debugview.log`。

#### 4.4.2 daemon 日志看到 perf

切回 `06_daemon.log`，应该追加：

```
INFO perf pipe.connection connection_id=<uuid> job_id=job_<id> idempotent=false size_bytes=<N>
INFO perf job.create job_id=job_<id> ...
INFO perf worker.claim job_id=job_<id> ...
INFO print job completed
INFO perf worker.process job_id=job_<id> ...
```

注意 `size_bytes` 应该 > 0（哪怕 P1 还是 XPS 字节）。

#### 4.4.3 `printdog jobs` 看到 job

```ps>
printdog --config printdog.toml jobs --limit 5 *> 09_jobs_after_print.log
```

应至少有一行 status `completed`，create_at 是刚才的时间。

#### 4.4.4 文件落盘

```ps>
$jobId = (printdog --config printdog.toml jobs --limit 1 | ConvertFrom-Json).jobs[0].id
ls "data\files\jobs\$jobId"
```

**预期**：目录里有：
- 一个 `.pdf`（实际是 XPS 字节，P1 阶段如此）
- `metadata.json`

把 `metadata.json` 全文存到 `10_metadata.json`。

### 4.5 重复打印 + 多种来源

测一下 robustness：

```ps>
notepad C:\Temp\p1e4.txt
# 文件菜单 → 打印 → PrintDog V4 → 重复 3 次
mspaint /p C:\Windows\Web\Wallpaper\Theme1\img1.jpg   # 用画图打印图片到 PrintDog V4（调命令时手动选打印机也行）
write.exe /p C:\Temp\some.rtf   # 写字板（如果方便）
```

每次都看 DebugView 有新日志、daemon 有新 `perf pipe.connection`、`printdog jobs` 计数增加。

收集 `printdog jobs --limit 20 > 11_jobs_multi.log`。

---

## 5. 测试 C：无驱动场景的 mock filter（不依赖驱动）

**目的**：把 daemon 的 pipe acceptor 单独跑通，与驱动解耦。如果 §4 失败但 §5 通过，问题就锁定在驱动 / spooler 这一段。

daemon 不动（继续从 §4.2 跑着）。新开 PowerShell：

### 5.1 PowerShell mock filter

```ps>
pwsh -NoProfile -File scripts\v4_mock_filter.ps1 -JobName "ps-mock-1"
```

**预期**：

```
v4_mock_filter: pipe=\\.\pipe\printdog\spool\v1 ... ticket=NNN pdf=NNN abort=False
v4_mock_filter: frame written
<uuid>
```

且 daemon 日志多一条 `perf pipe.connection`。

### 5.2 Rust mock filter

```ps>
cargo run --release --example mock_filter_client -p printdog-filter -- --job-name "rs-mock-1" *> 12_rust_mock.log
```

**预期**：同样 daemon 日志多一条 connection；`12_rust_mock.log` 末尾有 uuid。

### 5.3 Abort 帧

```ps>
pwsh -NoProfile -File scripts\v4_mock_filter.ps1 -Abort
```

**预期**：daemon 日志输出 `pipe job aborted by filter reason=mock-abort`，**没有**新 job 入库。

### 5.4 inflight 信号量验证

```ps>
1..30 | ForEach-Object -Parallel {
    pwsh -NoProfile -File "$using:PWD\scripts\v4_mock_filter.ps1" -JobName "burst-$_"
} -ThrottleLimit 30
```

**预期**：daemon 日志显示 connection 串行/并发处理；不报 OOM；最终 `printdog jobs` 计数 +30。

存 `13_burst_test.log`（`printdog jobs --limit 50` 输出）。

---

## 6. 测试 D：现有 IPP / REST 回归

**目的**：保证 v4 改动没破坏 P0 阶段建立的功能。

### 6.1 e2e 全套

daemon **先关掉**（Ctrl-C），然后：

```ps>
pwsh -NoProfile -File scripts\e2e.ps1 *> 14_e2e.log
```

**预期**：末尾 `ALL E2E CHECKS PASSED`，退出码 0。

**失败处理**：把 `14_e2e.log` 末尾 60 行报告。

### 6.2 IPP 路径手测（可选）

如果 e2e 通过，IPP 路径已经覆盖了。跳过。

如果想额外验：参考 `docs/WINDOWS_PRODUCTION_TEST.md` 的步骤，跟之前的 IPP 装机方式一致即可。

---

## 7. 测试 E：卸载干净

**目的**：验证 v4_dev_uninstall.ps1 把所有东西清掉，没有残留。

```ps#>
pwsh -NoProfile -File scripts\v4_dev_uninstall.ps1 *> 15_uninstall.log
```

**预期**（log 末尾）：

```
==> Remove-Printer PrintDog V4
==> Remove-PrinterPort PRINTDOGV4PORT
==> Searching pnputil for PrintDog.inf
==> pnputil /delete-driver oemNN.inf /uninstall /force
Driver package uninstalled.

UNINSTALL COMPLETE.
```

### 7.1 残留检查

```ps>
Get-Printer -Name "PrintDog V4" -ErrorAction SilentlyContinue
Get-PrinterPort -Name PRINTDOGV4PORT -ErrorAction SilentlyContinue
pnputil /enum-drivers | Select-String "PrintDog.inf"
```

**预期**：三条命令各自**没有任何输出**（打印机、端口、驱动包都已不存在）。

存 `16_after_uninstall.log`。

如果 driver 残留：

```ps#>
pnputil /enum-drivers | Select-String -Context 0,5 "PrintDog.inf"
# 找到 oemNN.inf
pnputil /delete-driver oemNN.inf /uninstall /force
```

---

## 8. 失败排错速查

### 8.1 §4.4 完全没看到 filter 日志（DebugView 空）

排查顺序：

1. **DebugView 没 Capture Global Win32**：菜单确认勾上。
2. **filter DLL 没被加载**：任务管理器开 → 详细信息 → 看 `PrintFilterPipelineSvc.exe` 在打印时是否 spawn 出来。如果没 spawn，spooler 都没接到 job → 检查打印机是否被设为目标 / 离线。
3. **DLL 路径错**：`pnputil /enum-driver-store` 看 PrintDog.inf 实际部署位置；filter 应该在同目录。
4. **CLSID 不匹配**：`Get-Item HKLM:\SOFTWARE\Microsoft\Windows\CurrentVersion\Print\Drivers\Version-4\PrintDog Virtual Printer` 找 manifest 引用，确认 CLSID 是 `{B9B9C5D3-7E2A-4F1D-8C6B-2A1D8E3F4C5B}`。
5. **PrintFilterPipelineSvc 拒绝加载未签名 DLL**：事件查看器 → Application → 找 `PrintFilterPipelineSvc` 来源的 error。

### 8.2 §4.4 filter 日志有，但 daemon 没收到帧

1. **pipe 名错**：filter 默认连 `\\.\pipe\printdog\spool\v1`；daemon 默认监听同名。`Get-NamedPipe` 看 daemon 是否真在监听（要 PS 7+ 或 `[System.IO.Directory]::GetFiles("\\.\pipe\")` 列表）。
2. **ACL 拒**：DebugView 看 filter 日志有 `pipe write: Access is denied`。修复方向：daemon 配置 `pipe.relax_acl_for_dev = true` 临时绕过验证；如确实是 ACL 问题，把 daemon 启动日志和 filter ACL 错误日志都报告。
3. **daemon 没启 pipe**：检查 daemon 启动日志是否有 `pipe acceptor starting`。

### 8.3 §3.2 安装脚本卡 inf2cat

最常见是 INF 里 `DriverVer` 日期不被认为是当前。`scripts\v4_dev_install.ps1` 应已自动处理；如果没有，编辑 `driver/inf/PrintDog.inf` 的 `[Version]` 段把 `DriverVer = MM/DD/YYYY,1.0.0.0` 改成今天日期，重跑。

### 8.4 §3.2 pnputil 报 `0xE0000241` (Test signing not enabled)

回 §3.1 重启确认 testsigning。

### 8.5 daemon panic / OOM

不应该发生。如果遇到：

1. 收 daemon 完整 stderr（`06_daemon.log`）
2. 收 `data/printdog.db`（zip 后报告）
3. `printdog --config printdog.toml jobs --limit 50` 输出
4. **不要重启 daemon**，先报告

---

## 9. 报告模板

测完把以下填好回我。"通过"用 ✅ "失败"用 ❌ "跳过"用 ➖，附上对应的日志文件名。

```text
P1-E4 测试报告

测试机：
  OS:         Windows ____  (build ____)
  CPU/RAM:    ____  /  ____
  VS 版本:    2022.____
  WDK 版本:   ____
  Rust:       ____ (rustc -V)
  操作员:     ____

§2 sanity:
  2.1 cargo test --workspace                 [ ]    日志: 01_cargo_test.log
  2.2 cargo build -p printdog-filter         [ ]    日志: 02_filter_build.log

§3 driver install:
  3.1 testsigning enabled                    [ ]
  3.2 v4_dev_install.ps1 finished            [ ]    日志: 03_v4_install.log
  3.3 Get-Printer / pnputil 看到驱动          [ ]    日志: 04_printer_registered.log
  3.4 doctor exit=0 (pipe FAIL 可接受)        [ ]    日志: 05_doctor.log

§4 end-to-end print:
  4.2 daemon 启动看到 pipe ACL: strict        [ ]    日志: 06_daemon.log
  4.3 doctor 7/7 OK                          [ ]    日志: 07_doctor_after_serve.log
  4.4 Notepad → DebugView filter 日志可见     [ ]    日志: 08_debugview.log + 08_debugview.png
       daemon 看到 perf pipe.connection      [ ]    日志: 06_daemon.log (追加)
       printdog jobs 看到新 job (completed)   [ ]    日志: 09_jobs_after_print.log
       data/files/jobs/<id>/ 有文件 + meta    [ ]    日志: 10_metadata.json
  4.5 多源 / 重复打印                         [ ]    日志: 11_jobs_multi.log

§5 mock filter (daemon 不依赖驱动):
  5.1 PowerShell mock OK                     [ ]
  5.2 Rust mock OK                           [ ]    日志: 12_rust_mock.log
  5.3 Abort 帧 daemon 不入库                  [ ]
  5.4 30 并发不崩                            [ ]    日志: 13_burst_test.log

§6 regression:
  6.1 scripts\e2e.ps1 全过                    [ ]    日志: 14_e2e.log

§7 uninstall:
  7   v4_dev_uninstall.ps1 完成               [ ]    日志: 15_uninstall.log
  7.1 三条 Get-Printer/Port/pnputil 都空      [ ]    日志: 16_after_uninstall.log

阻塞 / 异常 / 我没想到的现象：
  ____

性能观察（可选）：
  Notepad 打印按下到 daemon 收到帧的延迟约 ___ ms
  daemon RSS 在 §5.4 30 并发后是 ___ MB（之前是 ___ MB）

附件 zip：
  把 01..16 的所有日志 + DebugView 截图打包成 p1e4-report-YYYY-MM-DD.zip
```

---

## 10. 测完之后

如果 **全部 ✅**：P1 阶段彻底完成。把报告 zip 发回，我开 P2-1 集成 pdfium-render。

如果 **§4.4 失败但 §5 通过**：问题在 spooler ↔ filter 这一段（多半是 INF/manifest/CLSID/签名链）。把 §4 相关日志全发，我修。

如果 **§5 也失败**：daemon 侧 pipe / ACL / 配置有问题。同样发日志，我修。

任何不在本文档列举范围内的现象，自由发挥地观察 + 描述，越具体越有用。
