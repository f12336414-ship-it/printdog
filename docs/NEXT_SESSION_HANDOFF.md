# PrintDog 项目交接文档

更新时间：2026-05-19（P3-6 真机首跑闭环：scripts/v4_full_e2e.ps1 -SkipSanity -SkipInstall §0-§6 全绿，§6 新 job `job_c120156057af4ea8969cc90843bb1c89` status=completed；P3 主线代码侧只剩 P3-7 dogfood 时间窗）

这份文档给下一次新会话使用。新会话开始时，先让 Codex 读取本文件，再读取 `docs/PERFORMANCE_LOGS.md`，即可接上当前进度。

## 项目目标

PrintDog 是一个 Windows 打印接收服务，目标是让业务 COM 组件或普通 Windows 应用可以把 PrintDog 当作系统虚拟打印机使用。

当前路线：

1. 先实现轻量方案：Windows `Microsoft IPP Class Driver` -> PrintDog IPP endpoint。
2. PrintDog 接收打印流后本地落盘、入库、入队。
3. worker 异步处理 job，可 dry-run、system print 或 command print。
4. 通过性能日志判断慢点是在 Windows 打印栈、应用渲染、PrintDog 入库、队列还是真实打印命令。
5. 如果后续要求超越 PDFCreator Server，需要评估更底层的 Native Capture / v4 driver / port monitor 方案。

## 当前目录

项目根目录：

```text
D:\gitSelfPro\printdog
```

核心文件：

```text
src/main.rs                      启动入口，加载配置，初始化 Db、JobService、IPP runtime、worker
src/config.rs                    TOML/env 配置模型
src/api.rs                       REST API，multipart 上传，job 查询/取消/重试
src/ipp.rs                       IPP 虚拟打印入口，支持 Print-Job、Create-Job、Send-Document 等
src/services/job_service.rs      应用层编排：校验 printer、幂等、落盘、入库
src/db.rs                        SQLite schema、迁移、job/printer/event/outbox 操作
src/storage.rs                   本地文件存储，tmp upload、job 目录、metadata
src/worker.rs                    队列 worker，支持即时唤醒 QueueSignal
src/print.rs                     dry-run/system/command 打印分发
src/webhook.rs                   webhook outbox 和重试
src/maintenance.rs               过期 job 文件和 tmp upload 清理
src/perf.rs                      耗时统计辅助函数
```

文档和打包：

```text
docs/PERFORMANCE_LOGS.md         性能日志字段说明
docs/WINDOWS_PRODUCTION_TEST.md  Windows 生产部署/测试说明
packaging/windows/install.ps1    一键安装脚本
packaging/windows/uninstall.ps1  卸载脚本
packaging/windows/print-test.ps1 Windows 打印测试脚本
scripts/e2e.ps1                  自动化端到端测试
scripts/package-windows.ps1      打 Windows zip 包
```

## 当前已实现能力

### 服务端

- REST API：
  - `GET /health`
  - `GET /printers`
  - `POST /jobs`
  - `GET /jobs`
  - `GET /jobs/{id}`
  - `GET /jobs/{id}/events`
  - `POST /jobs/{id}/cancel`
  - `POST /jobs/{id}/retry`
- IPP endpoint：
  - `/ipp/printdog`
  - 支持 `Get-Printer-Attributes`
  - 支持 `Validate-Job`
  - 支持 `Print-Job`
  - 支持 `Create-Job + Send-Document`
  - 支持 `Get-Job-Attributes`
  - 支持 `Get-Jobs`
  - 支持 `Cancel-Job`
- 本地存储：
  - 文件存到 `[storage].path/jobs/<job_id>/`
  - metadata 写入 `metadata.json`
  - tmp 上传放到 `[storage].path/tmp`
- 数据库：
  - SQLite
  - jobs、job_events、printers、job_attempts、webhook_outbox、webhook_deliveries
- worker：
  - 已从单纯轮询改成 `QueueSignal` 即时唤醒
  - 创建/重试 job 后会主动唤醒 worker
  - `poll_interval_ms` 现在主要是兜底
- 打印模式：
  - `dry-run`
  - `system`
  - `command`
- `dry-run`：
  - 默认无人工延迟
  - 可通过 `[print].dry_run_delay_ms` 或 `PRINTDOG_DRY_RUN_DELAY_MS` 模拟慢打印

### Windows 安装包

当前包：

```text
D:\gitSelfPro\printdog\target\dist\printdog-windows.zip
SHA256: 549E5E139BC4A4AB4578BE4E030EA451E64B709FF9394AE41E7612F0B04C6825
```

安装包包含：

```text
printdog.exe
install.ps1
uninstall.ps1
print-test.ps1
printdog.example.toml
README.md
docs/WINDOWS_PRODUCTION_TEST.md
docs/PERFORMANCE_LOGS.md
```

安装脚本能力：

- 管理员权限检测和 UAC 提权
- Print Spooler 检查
- Windows Internet Printing Client 检查/启用
- 端口占用检测
- 生成配置
- 前台启动自检
- 计划任务注册为 `SYSTEM`
- 使用 XML 方式创建计划任务，避免电池策略导致任务 Queued
- 防火墙规则
- 添加 Windows IPP 打印机
- 新旧 Windows 兼容：
  - 优先 `Add-Printer -IppURL`
  - 兼容 `Internet Port + Microsoft IPP Class Driver`
  - 兼容 `printui.dll + Microsoft IPP Class Driver`

## 当前本机状态

本机已经安装过测试实例：

```text
InstallDir: C:\printdog
Config:     C:\printdog\printdog.toml
Logs:       C:\printdog\logs\printdog.log
Health:     http://127.0.0.1:631/health
Printer:    PrintDog
Driver:     Microsoft IPP Class Driver
Port:       WSD-2e1a1dfe-7589-48da-9ed3-94bdc4aa3583
```

测试结束后，默认打印机已经恢复为：

```text
导出为WPS PDF
```

如需确认：

```powershell
Get-CimInstance Win32_Printer | Where-Object { $_.Default }
Get-Printer -Name PrintDog
Invoke-RestMethod http://127.0.0.1:631/health
```

## 已通过测试

### Rust 测试

```powershell
cargo fmt -- --check
cargo test
cargo build --release
```

最近结果：

```text
cargo test: 7 passed
cargo build --release: passed
```

### 自动 E2E

命令：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\e2e.ps1
```

最近结果：

```text
ALL E2E CHECKS PASSED
```

覆盖内容：

- health
- API auth
- printer list
- empty/non-PDF reject
- API PDF submit
- idempotency
- 25 MiB PDF
- IPP Get-Printer-Attributes
- IPP Validate-Job
- IPP Print-Job
- IPP Create-Job + Send-Document
- IPP Get-Job-Attributes
- IPP Get-Jobs
- IPP unsupported format
- worker disabled cancel/retry
- failing command retry to failed
- stale job recovery
- maintenance cleanup
- webhook success/failure
- parallel submissions

### Windows 默认打印机真实路径测试

测试方式：

1. 临时设置 Windows 默认打印机为 `PrintDog`。
2. 从本地不同格式文件调用系统打印。
3. 等待 PrintDog 收到 job。
4. 恢复原默认打印机。

结果文件：

```text
D:\gitSelfPro\printdog\target\windows-default-print\default-printer-results.csv
D:\gitSelfPro\printdog\target\windows-default-print\default-printer-extra-results.csv
```

结果摘要：

```text
格式   调用方式                  结果       到 PrintDog 等待   PrintDog 内部耗时
TXT    Shell Print/记事本         成功       1.6s              3ms
PDF    Shell Print/WPS PDF        成功       9.6s              2ms
DOCX   Shell Print/WPS            成功       11.0s             2ms
XLSX   Shell Print/WPS            成功       7.4s              1ms
PNG    mspaint /p 默认打印机      成功       1.7s              2ms
JPG    mspaint /p 默认打印机      成功       1.1s              1ms
BMP    mspaint /p 默认打印机      成功       1.1s              1ms
RTF    write.exe /p 默认打印机    成功       2.1s              2ms
HTML   Shell Print                失败       无关联打印程序     -
```

结论：

- PrintDog 收到 job 后基本是 `1-3ms` 完成。
- 真正慢的是 Windows/关联应用启动、渲染、spool、IPP Class Driver 发送前的阶段。
- WPS 处理 PDF/DOCX/XLSX 明显慢。
- 图片通过 Shell 没有标准 `print` verb，但 `mspaint.exe /p` 可以走默认打印机。
- Windows 发送给 PrintDog 的文档大多已经是 `application/pdf`。

## 性能日志

性能日志详见：

```text
docs/PERFORMANCE_LOGS.md
```

现场筛选：

```powershell
Get-Content C:\printdog\logs\printdog.log -Tail 500 |
  Select-String "perf "
```

重点字段：

```text
perf ipp.read_body        Windows/IPP 请求体读取和文档落盘耗时
perf job.create           JobService 分段耗时
perf worker.claim         queue_wait_ms
perf print.dispatch       实际打印分发耗时
perf worker.process       worker 总处理耗时
```

当前性能结论：

- API/IPP 直连 PrintDog：服务端核心链路约 `2ms` 级。
- Windows 默认打印机路径：等待主要在应用渲染/Windows 打印栈，不在 PrintDog。
- `dry-run` 已去掉默认 150ms 人为延迟。
- worker 即时唤醒已生效，`queue_wait_ms` 基本是 `0-2ms`。

## 重要设计变更记录

### 2026-04-30 本轮继续改造

- 已修复 `src/ipp.rs` 中 IPP runtime job tracking 的长期内存增长风险：
  - `IppTrackedJob` 拆为带 `created_at` / `updated_at` 的 `TrackedIppJob`。
  - pending job 增加 15 分钟 TTL。
  - submitted job 增加 24 小时 TTL。
  - 已观测到 terminal 状态（completed/failed/canceled）的 job 增加 1 小时 TTL。
  - `IppRuntime.jobs` 增加 4096 条容量上限，超过后裁剪最旧记录。
  - `Get-Jobs` 最多返回最近 100 条 submitted 映射。
- 新增单元测试覆盖：
  - stale pending cleanup
  - stale submitted cleanup
  - terminal submitted cleanup
  - `Get-Jobs` 返回上限
  - capacity trimming
- 本轮验证结果：
  - `cargo fmt -- --check`: passed
  - `cargo test`: 12 passed
  - `cargo build --release`: passed
- 已新增 Windows 默认打印机真实链路 benchmark：
  - 新脚本：`packaging/windows/default-printer-bench.ps1`
  - 打包脚本已把它复制进 `target/dist/printdog-windows`
  - `packaging/windows/README.md` 和 `docs/WINDOWS_PRODUCTION_TEST.md` 已补使用说明
  - 重新打包成功：`target/dist/printdog-windows.zip`
  - 新 SHA256：`0AFACDFAB9A673D62809B7DD2B91EB1BBA5CDA245F00F63A84A0F6D036BEE4EC`
- 本机已运行一次 benchmark：
  - CSV：`target/windows-default-print/default-printer-bench-latest.csv`
  - 默认打印机已恢复为：`导出为WPS PDF`
  - 结果摘要：
    ```text
    txt-shell-print  total_ms=2035  printdog_internal_ms=2
    rtf-write        total_ms=1543  printdog_internal_ms=1
    png-mspaint      total_ms=1396  printdog_internal_ms=1
    jpg-mspaint      total_ms=1305  printdog_internal_ms=2
    bmp-mspaint      total_ms=1287  printdog_internal_ms=1
    ```
  - 结论仍然明确：这条路径慢在 Windows 应用/渲染/spool/IPP Class Driver 前段；PrintDog 内部只有 1-2ms。
- 已新增“本地文件路径入队”快速通道，用于绕开 Windows 默认打印机慢链路：
  - 配置：`[local_file] enabled = true` + `allowed_roots = ["C:/printdog/inbox"]`
  - REST API：`POST /jobs/from-path`
  - CLI：`printdog submit-path <path> --printer <printer> [--name ...]`
  - 服务端会 canonicalize 源文件和白名单根目录，拒绝读取 `allowed_roots` 之外的文件。
  - 新增性能日志：`perf local_file.copy`
  - `printdog.example.toml`、`packaging/windows/install.ps1`、`packaging/windows/README.md`、`docs/WINDOWS_PRODUCTION_TEST.md` 已更新。
  - `scripts/e2e.ps1` 已加入本地路径成功提交和白名单外拒绝覆盖。
- 本轮继续验证结果：
  - `cargo fmt -- --check`: passed
  - `cargo test`: 14 passed
  - `cargo build --release`: passed
  - submit-path smoke: passed
  - `scripts/e2e.ps1 -SkipBuild`: ALL E2E CHECKS PASSED
  - Windows package rebuilt: `target/dist/printdog-windows.zip`
  - 新 SHA256：`81F92A0530EC0C77525AB02DB977D2C849688583ADFD3BEA751F980C0E95EB65`

### 已解决早期 review findings

1. 命令注入风险：
   - `print.command` 已经是 argv 模板，不再把字符串拼进 shell。
2. 幂等重放孤儿文件：
   - 幂等重复时会清理当前 tmp/job 文件。
3. 数据层隐式创建 printer：
   - 改成只允许已配置且启用的 printer。
4. `Db` 多职责：
   - 目前还没有完全拆 repository，但新增了 `JobService` 承担应用编排。

### 当前结构判断

当前代码已经有基础分层：

```text
api/ipp        协议入口
JobService     应用编排
Db             SQLite 持久化
storage        文件持久化
worker         队列消费
print          打印分发策略
webhook        事件投递
maintenance    清理任务
```

仍可继续优化：

- `Db` 仍是偏大的多职责对象。
- 可继续拆 `JobRepository`、`PrinterRepository`、`QueueStore`、`EventStore`、`WebhookStore`。
- 但当前优先级应低于 Windows 打印路径性能和 Native Capture 方案验证。

## 已知问题和风险

### IPP runtime 内存增长

`src/ipp.rs` 中 `IppRuntime.jobs` 是进程内 `HashMap<u32, IppTrackedJob>`。

当前状态：

- 已增加 TTL、容量上限和 `Get-Jobs` 返回上限。
- cleanup 是 opportunistic 的：创建、查询、状态标记等访问 runtime 时触发；当前没有独立后台定时任务。

后续可选增强：

- 如果现场长期 idle 后仍希望主动回收，可加一个轻量后台定时 cleanup 任务。
- TTL/容量上限目前是代码常量，必要时可提升到配置项。

### Windows 默认打印路径慢

已经验证：

- PrintDog 内部不是瓶颈。
- WPS/Foxit/Office/记事本/画图等应用启动和渲染是主要耗时。

要变快的方向：

1. 对能拿到本地路径的文件，直接走本地文件入队，绕过默认打印机。
2. PDF/图片可以提供专用快速入口，不让 WPS/Foxit 参与。
3. 如果 COM 只能调用系统虚拟打印机，则当前 IPP 方案已经能兼容，但速度受应用和 Windows 打印栈影响。
4. 要对标/超越 PDFCreator Server，需要评估更底层的 v4 printer driver / port monitor / Native Capture。

### IPP endpoint 认证

REST API 可用 token 保护。IPP 打印入口不适合 Bearer token 这种 HTTP API 鉴权方式。

生产建议：

- IPP 端口只暴露在可信内网或本机。
- 用防火墙限制来源。
- 不要直接开放到不可信网络。

## 常用命令

安装当前包：

```powershell
cd D:\gitSelfPro\printdog\target\dist\printdog-windows
powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1 `
  -InstallDir C:\printdog `
  -PrinterName PrintDog `
  -Port 631 `
  -ForceConfig `
  -ReinstallPrinter `
  -PrintMode dry-run
```

卸载：

```powershell
cd D:\gitSelfPro\printdog\target\dist\printdog-windows
powershell -NoProfile -ExecutionPolicy Bypass -File .\uninstall.ps1
```

重新打包：

```powershell
cargo build --release
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\package-windows.ps1 -SkipBuild
Get-FileHash .\target\dist\printdog-windows.zip -Algorithm SHA256
```

检查服务：

```powershell
Invoke-RestMethod http://127.0.0.1:631/health
Get-ScheduledTask -TaskName PrintDog
Get-Printer -Name PrintDog
Get-Content C:\printdog\logs\printdog.log -Tail 100
```

查看 job：

```powershell
C:\printdog\printdog.exe --config C:\printdog\printdog.toml jobs --limit 20
```

## 建议下一步任务

优先级从高到低：

1. 把 Windows 默认打印机真实路径测试整理成正式脚本：已完成。
   ```text
   packaging/windows/default-printer-bench.ps1
   ```
   已自动保存/恢复默认打印机，输出 CSV，避免手工脚本散落在对话里。

2. 修复 IPP runtime 内存增长风险：已完成。
   - `IppRuntime.jobs` 已增加 TTL 和容量上限。
   - 已加测试覆盖 pending/submitted/terminal cleanup、`Get-Jobs` 上限和容量裁剪。

3. 增加“本地文件路径入队”极速路径：已完成。
   - 业务系统如果能提供本地路径，就不要走 multipart/API 文件上传，也不要走 Windows 默认打印。
   - 已提供 `POST /jobs/from-path` 和 `submit-path` CLI。
   - 已做路径白名单，防止任意读取文件。

4. 对真实 `system` / `command` 打印做性能测试：
   - SumatraPDF 或其他 CLI 打印器。
   - 对比 WPS/Foxit Shell Print。

5. **Windows v4 虚拟打印机（个人使用主线）**：

   > **2026-05-07 范围调整**：本项目个人使用，不公开分发。
   > P4（EV 证书 + WHQL）+ P5（GA）整段 **deferred — 永远不触发**，详见 V4_DRIVER_PLAN.md §1。
   > 主线终点 = P3 自用 dogfood 稳定。装机永久走 testsigning + 自签 cert。

   - 架构与契约：`docs/V4_DRIVER_ARCHITECTURE.md`（v0.3 — Filter 用 Rust）
   - 实施计划与进度日志：`docs/V4_DRIVER_PLAN.md`
   - **P1-E4 手测报告归档**：`target/p1e4-report-2026-05-06/P1_E4_TEST_REPORT.md`（2026-05-07 全绿）
   - 接手方式：先读 `V4_DRIVER_PLAN.md` 的 §0/§1/§12，找到当前阶段，从该阶段的"进度日志"最新一条往下推。
   - **当前阶段（2026-05-15）**：见 `V4_DRIVER_PLAN.md` §12（这里只列主线里程碑，避免两处状态分歧）
     - P0 Daemon 地基 ✅；P1 Filter 骨架 ✅（含 P1-E4 真机绿）
     - P2-2 PdfiumWriter wire-up ✅；P2-3 XPS→PDF 内容映射 ✅（三轮真机绿，含 piecewise OPC）
     - P3-9 PrintTicket 真值提取 ✅（paper + orientation 真机两轮绿；copies by v4 design deferred）
     - **P3-3 daemon 开机自启 ✅ 完成（2026-05-16，含真机重启验证）**：
       v4_dev_install.ps1 含 SYSTEM BootTrigger task；v4_dev_uninstall.ps1 stop+delete；
       doctor 第 10 项自检；中文 Windows + 既有旧安装兼容；
       实跑结果：fresh uninstall/install（`-ForceConfig`）成功；driver doctor 管理员态 = **10 OK / 0 FAIL**；
       Notepad `/p` 真打印生成 job `job_cb1f927ec0f7460da50dd0e87e7c1b6d`（completed，45,392 B）；
       **BootTrigger 重启验证通过**：OS boot=2026-05-16 00:36:33，daemon 启动=00:36:55（boot+22s），
       无登录会话直查 `/health` = `status=ok`，doctor scheduled task Status=Running；
       默认打印机已恢复回“导出为WPS PDF”
      - **P3-6 v4 路径 e2e 整合 ✅ 完成（2026-05-19 真机首跑全绿）**：`scripts\v4_full_e2e.ps1`
        （admin-only）：§0 prereq / §0.5 purge stale queue（Remove-PrintJob + 兜底 spooler bounce，
        应对 v4 filter 没回 IPrintWriteStream 导致的 Error,Retained spool 残留卡 Position 1，详见
        docs/V4_TROUBLESHOOTING.md §9.5）/ §1 sanity / §2 install / §3 driver doctor=10 OK / §4 baseline
        / §5 .NET PrintDocument 真打印（不动默认打印机）/ §6 轮询 `/jobs` 等 completed / §7 可选 uninstall。
        报告落 `target\p3_6-report-YYYY-MM-DD\P3_6_VERIFY_REPORT.md`。2026-05-19 真机首跑（admin
        PowerShell -SkipSanity -SkipInstall）§0-§6 全绿，§6 新 job `job_c120156057af4ea8969cc90843bb1c89`
        status=completed attempts=1 created→completed=2ms（target/p3_6-report-2026-05-19/）
      - **P3-8 自用 troubleshooting 备忘 ✅ 完成（2026-05-16）**：`docs/V4_TROUBLESHOOTING.md`
        11 节 cheatsheet：driver doctor 10 项判读 + 链路图 + 配置 invariant + testsigning 修复 +
        filter 日志 + XPS dump env + PDF backend 切换 + scheduled task 排查 + pipe ACL 错误码 +
        卡住按链路排 + PDF 内容不对（含 piecewise / ticket parser 历史 bug 记忆） + 4 档一键复位 +
        常用命令速查
   - 测试基线：`cargo test --workspace` = **181 passed** (daemon 47 + filter 116 + wire 18)
   - 关键产出（截至 P2-2）：
     - `crates/printdog-wire/`              wire 协议共享 crate
     - `driver/filter/`                     Rust cdylib（windows 0.58 + windows-implement + pdfium-render 0.8）
     - `driver/filter/src/pdf/{mod,stub,pdfium}.rs` PdfBackend 选择器 + 两路 writer
     - `driver/inf/{PrintDog.inf,PrintDog-PDC.xml,PrintDog-manifest.ini,PrintDog-pipelineconfig.xml}` v4 驱动包（INF 已携带 pdfium.dll）
     - `scripts/v4_dev_install.ps1` / `v4_dev_uninstall.ps1` / `v4_mock_filter.ps1` / **`fetch_pdfium.ps1`**
     - `src/sources/pipe/{acl,acceptor}.rs`  Named Pipe + 显式 DACL
     - `src/cli/doctor.rs`                   `printdog driver doctor`
   - 不要重新设计架构；要改契约必须先改 `V4_DRIVER_ARCHITECTURE.md` 的"修订记录"。

6. Native Capture 备选方案调研（仅当 v4 路线遇到不可逾越的障碍时启用）：
   - port monitor
   - print processor
   - 与 PDFCreator Server 的可比基准

7. 继续架构拆分（v4 主线之外的清理项，优先级低）：
   - `Db` 拆 repository/store。
   - `IppRuntime` 独立为 job tracking store。
   - `JobService` 补更多单元测试。

## 新会话建议提示词

如果要继续 V4 主线工作，复制：

```text
请先阅读 D:\gitSelfPro\printdog\docs\NEXT_SESSION_HANDOFF.md。
然后阅读 D:\gitSelfPro\printdog\docs\V4_DRIVER_PLAN.md 的 §0、§1、§12，定位当前阶段。
再阅读对应阶段的"进度日志"最新一条，从那里继续推进。
契约定义在 D:\gitSelfPro\printdog\docs\V4_DRIVER_ARCHITECTURE.md，不要绕开它另起设计。
```

如果要做其他维护任务，复制：

```text
请先阅读 D:\gitSelfPro\printdog\docs\NEXT_SESSION_HANDOFF.md 和 D:\gitSelfPro\printdog\docs\PERFORMANCE_LOGS.md。
然后继续处理"建议下一步任务"里的第 N 项。不要重新猜测项目背景，按交接文档里的当前状态继续。
```
