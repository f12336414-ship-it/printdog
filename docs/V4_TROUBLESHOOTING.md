# PrintDog V4 — 自用排错备忘

个人 dogfood 时卡住先查这页。流程：跑 `driver doctor` → 看哪一项 FAIL → 在
下面找对应症状 → 跟着"先试"动作走。出现新模式就回灌到这里。

适用范围：v4 路径（PrintDog V4 打印机 + filter DLL + daemon over named pipe）。
旧 IPP 路径已删除；`docs/WINDOWS_PRODUCTION_TEST.md` 现在只覆盖 v4 链路。

---

## 1. 一行总览：`driver doctor` 10 项

```powershell
C:\printdog\printdog.exe driver doctor
```

| # | 检查 | OK 含义 | FAIL 时先试 |
|---|------|---------|-------------|
| 1 | daemon /health reachable | daemon 在 127.0.0.1:631 响应 | `printdog.exe service start`；看 `C:\printdog\logs\printdog.log.<date>` |
| 2 | daemon /health config_sane | daemon 报的 print_mode + DB 路径合理 | 看 `C:\printdog\printdog.toml` 是不是 v4-friendly（见 §3） |
| 3 | `[pipe].enabled = true` 在配置里 | daemon 启用了 v4 pipe acceptor | `-ForceConfig` 重装：`v4_dev_install.ps1 -SkipBuild -ForceConfig` |
| 4 | pipe 真的在 listen | `\\.\pipe\printdog\spool\v1` 存在且能连 | 1+2+3 通了它一般也通；不通就重启 daemon |
| 5 | driver INF 已 `pnputil` 安装 | `pnputil /enum-drivers` 里有 printdog.inf | `v4_dev_install.ps1`；testsigning 没开会被静默拒 |
| 6 | "PrintDog V4" 打印机已注册 | `Get-Printer -Name "PrintDog V4"` 可见 | 重跑安装；如端口冲突先 `Remove-Printer` |
| 7 | `printdog_filter.dll` 存在 | spool\drivers\x64\3 或 DriverStore 找到 | INF CopyFiles 没成功；重跑安装 |
| 8 | `pdfium.dll` 存在 | 同 #7 路径 | `scripts/fetch_pdfium.ps1`；缺它打印会失败但 doctor 之外几乎无症状 |
| 9 | testsigning ON | `bcdedit` 显示 testsigning=Yes | 见 §4 |
| 10 | Windows 服务 `PrintDog` 已注册 + Running | `Get-Service PrintDog` / `printdog.exe service status` | 见 §6 |

非管理员态跑 doctor，只有 #9 会 SKIP（bcdedit 拒访问），属正常，**不是 FAIL**。
#10 走 CIM 查询服务元数据，非管理员也能拿到结果（OK/FAIL，不 SKIP）。

---

## 2. 真链路触达路径速记

```
应用 .Print()
  → Spooler (PrintFilterPipelineSvc.exe) 加载 printdog_filter.dll
    → filter 读 XPS spool 流 → render 到 PDF（pdfium-render）
      → 连 \\.\pipe\printdog\spool\v1（NamedPipe，wire v1 帧）
        → daemon (printdog.exe, SYSTEM, BootTrigger task)
          → 落盘 C:\printdog\data\files\jobs\<id>\
            → redb jobs 记录 → worker 处理 → completed
```

任何一节断了都体现成应用打印"转圈"或"已发送但 PrintDog 里没 job"。
排查顺序总是顺着这条链从源头往下看。

---

## 3. v4-friendly daemon 配置 invariant

`C:\printdog\printdog.toml` 必须满足：

```toml
[server]
host = "127.0.0.1"      # 只 loopback，不上 LAN
port = 631

[pipe]
enabled = true          # 这就是 v4 入口
target_printer = "default"

[security]
require_auth = false    # 个人 loopback；要 token 就改 true 但 v4_dev_install 不写 token
```

只要 daemon 配置漂走，driver doctor #2 / #3 会 FAIL。最稳的修法是
`v4_dev_install.ps1 -ForceConfig` 重写一次。

---

## 4. testsigning 被 Windows 安全更新冲掉

**症状**：原本能打的某天突然打印没反应；doctor #9 FAIL；
事件查看器里 PrintFilterPipelineSvc 报 "驱动数字签名验证失败"。

**修复**（管理员 PowerShell）：

```powershell
bcdedit /set testsigning on
shutdown /r /t 0
```

重启后再跑 `driver doctor` 应看到 #9 OK。如果 Windows 又冲掉（罕见但发生过），
重装一次 v4_dev_install.ps1 触发自签 cert 重写 + signtool 重签。

延伸：bitlocker 启用机器上每次改 BCD 都可能弹恢复密钥提示，事先备好。

---

## 5. filter 日志在哪 + 怎么开 verbose

**日切文件日志**：

默认位置（文件名带进程 PID，同时存在的多个 filter 进程各写各的，不抢同一文件）：

```
%ProgramData%\PrintDog\filter\filter-<pid>.YYYY-MM-DD.log
```

配了 `[capture] log_dir`（见下）则改写到那个目录。由
`driver/filter/src/core/tracing_init.rs` 写入；filter DLL 被 spooler 每次加载
都会触发 lazy init，重复加载幂等。注意 `[capture] retention_days = 0` 会**关闭
文件日志层**，只剩 OutputDebugString。

**OutputDebugString 实时流**：跑 `DebugView`（Sysinternals）以 admin 启动，
勾上 "Capture Global Win32"，搜 "PRINTDOG" 即可。

**抓原始 XPS / PDF 副本 / 异常日志**（`[capture]` 配置段）：

在 `C:\printdog\printdog.toml` 加一段 `[capture]`（完整注释见仓库根的
`printdog.example.toml`）：

```toml
[capture]
pdf_dir = "D:/PrintDogOut"     # 渲染出的干净 PDF 副本（平铺）
log_dir = "D:/PrintDogLogs"    # 滚动日志 + 每任务诊断
retention_days = 0             # 默认关诊断；排查时临时改成 7
```

`Restart-Service Spooler` 让 filter 重读配置。之后每个打印任务：
- 输入文档落 `log_dir\diagnostics\<job_uuid>\input.pdf` 或 `input.xps`；
- ticket JSON 落同目录 `ticket.json`；
- 渲染失败再落一份详细 `error.log`（含错误链 + HRESULT + ticket 摘要）；
- 干净 PDF 副本落 `pdf_dir\printdog-<时间戳>-<id>.pdf`。

`retention_days > 0` 才会采样每任务输入包并按天清理 `log_dir`；默认 `0` 不写
`input.pdf`/`input.xps`/`ticket.json`。异常日志不受其影响、恒保留。

**PDF backend 切换**（pdfium 出问题时回退到 stub 透传 XPS 排除渲染问题）：

```powershell
[Environment]::SetEnvironmentVariable("PRINTDOG_FILTER_PDF_BACKEND", "stub", "Machine")
Restart-Service Spooler
```

值：`auto`（默认）/ `pdfium`（强制）/ `stub`（透传 XPS）/ `passthrough`（同 stub）。

---

## 6. Windows 服务 `PrintDog` 不工作

**症状**：开机后 `/health` 不响应；doctor #1+#10 FAIL；登录后手动起 daemon 又
好使。

**先看服务状态**：

```powershell
printdog.exe service status
Get-CimInstance Win32_Service -Filter "Name='PrintDog'" |
    Format-List Name,State,StartMode,ExitCode,PathName
```

关注几项：
- `State` — 期望 Running，不能是 Stopped
- `StartMode` — 期望 Auto（开机自启）
- `PathName` — 期望含 `C:\printdog\printdog.exe service run --config ...`
- `ExitCode` — 0 才是 OK，非 0 看 `C:\printdog\logs\printdog.log.<date>`

**常见原因**：

- 旧安装残留了 Print Spooler 依赖：重启 Spooler 会级联停止 PrintDog。
  用新版 `printdog.exe service install --config ...` 重新注册服务。
- 路径漂走（`InstallDir` 没指 C:\printdog，或换了 binary 位置）：重跑
  `v4_dev_install.ps1` 让它用新路径重装服务。
- `--config` 指向的 `printdog.toml` 缺失或非法：服务起不来，日志里有 load 错误。
- 改完 `printdog.toml` 没生效：配置不热加载，需 `printdog.exe service restart`。

**手动复位**：

```powershell
printdog.exe service restart
printdog.exe service status
Get-Content (Get-ChildItem C:\printdog\logs\printdog.log* |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1) -Tail 100
```

---

## 7. pipe 连接被拒

**症状**：应用打印"已发送"但 PrintDog 里看不到 job；filter 日志（§5）报
`pipe connect failed: ERROR_ACCESS_DENIED(5)` 或 `ERROR_FILE_NOT_FOUND(2)`。

| 错误 | 意思 | 修法 |
|---|---|---|
| ERROR_FILE_NOT_FOUND(2) | pipe 没在 listen | daemon 没起；doctor #1/#4 应同时 FAIL |
| ERROR_ACCESS_DENIED(5) | pipe 在但 ACL 拒了 | 见下 |

ACL 默认放行：`LocalSystem` / `LocalService` / `BUILTIN\Administrators` / 当前登录
用户。filter 由 PrintFilterPipelineSvc 拉起，跑 `LocalSystem` 或
`LocalService`（视应用沙箱），上面都覆盖了。

**例外**：daemon 由非 SYSTEM 起（开发环境直跑 `cargo run`），当前用户 ACL 才生效，
此时如果 filter 是 SYSTEM 拉起 → daemon 是普通用户 → SYSTEM 写到普通用户拥有的
pipe 反而被拒。dev 模式可加 `[pipe].relax_acl_for_dev = true` opt-out。

**普通用户 CLI 探活 pipe 返回 ERROR_ACCESS_DENIED(5) 是预期**：daemon 跑 SYSTEM、
strict ACL 默认不放普通用户读，doctor #4 在这条路径上把 5 当作 OK 处理。

---

## 8. 打印没反应 / 应用卡住"已发送"

按链路顺序排：

1. **应用 → spooler**：`Get-PrintJob -PrinterName "PrintDog V4"` 看队列里是否有
   job 卡住。卡 spool 的话 `Stop-Service Spooler; Remove-Item
   C:\Windows\System32\spool\PRINTERS\* -Force; Start-Service Spooler`。
2. **spooler → filter**：事件查看器 → Windows 日志 → 系统，搜
   "PrintFilterPipelineSvc"。报"无法加载筛选器 DLL"= testsigning / 签名 / DLL
   缺失（doctor #7/#9）。
3. **filter → pipe**：看 §5 filter 日志。
4. **pipe → daemon**：daemon 日志 `C:\printdog\logs\printdog.log.<date>`，搜
   `perf pipe.connection` / `perf pipe.read_frame`。无 entries 就是 filter 没连
   上（#7）。
5. **daemon → DB**：`C:\printdog\printdog.exe --config C:\printdog\printdog.toml jobs --limit 10`
   看 status。卡 `Received`/`Stored` 说明 worker 没起；卡 `failed` 看
   `printdog.exe ... job <id>` 的 error 字段。

---

## 9. PDF 内容不对（CJK 乱码 / 图片缺失 / 版面错位）

先用 §5 的 `[capture]` 段抓输入包（PDFRenderFilter 链路落 `input.pdf`，旧 XPS 后端链路落 `input.xps`），
再用 `PRINTDOG_FILTER_PDF_BACKEND=stub` 让 filter 把 XPS 直接当 payload 投递，对比：

- stub 也错 → spooler 给的 XPS 本身就错（应用层问题）
- stub 对 / pdfium 错 → 是 P2-3 的 XPS→PDF 映射 bug，把 dump 出来的 `.xps`
  加进 filter crate 的测试 fixture 复现

历史已知坑（已修，留作记忆）：

- 真实 spooler XPS 包用 piecewise OPC parts（`[N].piece` + `[N].last.piece`），
  早期解析器只识别整 part，已通过 `opc.rs::read_pieces` 拼回（P2-3-F）
- 真实 PrintTicket 把 PageMediaSize 放在
  `<Feature><Option><ScoredProperty MediaSizeWidth>`，而非
  `<ParameterInit>`，旧 parser 漏读 → Letter 总变 A4（P3-9-fix-1 已修）
- ODTTF 字体跨 piece 反混淆，前 32 字节 XOR 必须在拼回整 part 后再做
  （P2-3-F 已覆盖）

---

## 9.5 spool 队列卡 Error/Retained 挡住新 job（P3-6 首跑踩过）

**指纹三件套**（同时出现就是这个）：

1. `Get-PrintJob -PrinterName "PrintDog V4"` 看到 Position 1 一条 `JobStatus = Error, Printing, Retained`
2. filter 日志（`%ProgramData%\PrintDog\filter\filter.YYYY-MM-DD`）只有
   ```
   DllGetClassObject
   ClassFactory::CreateInstance
   ```
   两行就断了，没有 `InitializeFilter received pipeline interfaces`
3. daemon 日志反复出现 `pipe connection failed ... frame: io error: early eof, duration_ms=0`

**原因**：v4 filter 给 daemon 写完 wire 帧（业务侧 job 已落库），但**没有**给 spooler
回 `IPrintWriteStream` 输出。spooler 视角这个 spool 文件没产出 → 进 Error/Retained →
每隔十几分钟 retry。retry 会加载 filter DLL 走到 `CreateInstance`，但因为没有
attach 输入流，spooler 不会调 `InitializeFilter`，filter 自己看不到出错就静默退出。
新提交的测试 job 在队列里排 Position 2 永远轮不到。

**排错动作**：

```powershell
# 软清：常规 Remove-PrintJob 能清掉的就清掉
C:\printdog\printdog.exe driver purge-queue --printer-name "PrintDog V4"

# 软清清不掉 Error/Retained → 硬复位（影响所有打印机）
C:\printdog\printdog.exe driver purge-queue --printer-name "PrintDog V4" --hard-reset-if-needed
```

**预防**：`scripts\v4_full_e2e.ps1` 默认在 §0.5 自动做这件事；要保留卡住 job 手动
诊断时加 `-KeepStaleQueue`。

**根因修复记录**：

- 2026-05-20：`driver/filter/src/com_filter.rs::run_filter_pipeline` 在 `filter.run`
  成功后显式 `RequestWriter` 取 Output 端口的 `IPrintWriteStream` 并 `Close`
  （空输出文档——daemon 侧已消费 PDF）。spooler 收到 `Close` 才会把 spool 文件标
  completed。
- 2026-06-08：失败/取消路径也会 best-effort `Close` Output 端口。这样反复重启
  PrintDog 服务或删除正在处理的 Windows 队列作业时，不会因为 output port 未完成而
  更容易残留在 `Deleting` / `Retained`；如果 filter 已经记录异常并成功关闭 output
  port，会完成 Windows spooler 作业，避免一个坏作业挡住后续所有新任务。

装上含这些修复的 filter 后，本节主要作为现场清理手册；§0.5 purge 作为 safety net
暂时保留。

---

## 10. 一键复位（最后手段）

按破坏性从弱到强：

```powershell
# 软复位：重启服务
printdog.exe service restart

# 中复位：保留 data 重装驱动 + daemon
.\scripts\v4_dev_uninstall.ps1 -KeepData
.\scripts\v4_dev_install.ps1 -SkipBuild -ForceConfig

# 全清：连 C:\printdog 一起删（会丢历史 job 文件 + 配置）
.\scripts\v4_dev_uninstall.ps1
.\scripts\v4_dev_install.ps1 -ForceConfig
```

复位后第一件事就是 `driver doctor` 看 10/10。

---

## 11. 常用命令速查

```powershell
# 服务态
C:\printdog\printdog.exe driver doctor
Invoke-RestMethod http://127.0.0.1:631/health
C:\printdog\printdog.exe service status
Get-Printer -Name "PrintDog V4" | Format-List *
pnputil /enum-drivers | findstr /i printdog

# 日志（服务日志按天滚动，取最新一个）
Get-Content (Get-ChildItem C:\printdog\logs\printdog.log* |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1) -Tail 200
Get-Content "$env:ProgramData\PrintDog\filter\filter.$(Get-Date -Format yyyy-MM-dd)" -Tail 200

# job 数据
C:\printdog\printdog.exe --config C:\printdog\printdog.toml jobs --limit 20
Get-ChildItem C:\printdog\data\files\jobs -Recurse -File | Sort-Object LastWriteTime -Desc | Select-Object -First 5

# 真机 e2e 自检（admin）
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_full_e2e.ps1 -SkipSanity -SkipInstall

# 状态全清重装（admin）
.\scripts\v4_dev_uninstall.ps1
.\scripts\v4_dev_install.ps1 -SkipBuild -ForceConfig
```
