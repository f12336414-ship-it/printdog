# P2-3 手测交接文档（XPS → PDF 内容映射真机验收）

> 给 Codex 在 Windows + admin + WDK + Adobe Reader（或 Foxit）机器上跑的清单。
> 配套：`docs/V4_DRIVER_PLAN.md` §5、`docs/V4_DRIVER_ARCHITECTURE.md`、`docs/P1_E4_MANUAL_TEST.md`。
>
> **本轮验收的代码范围**：
> - P2-2 PdfiumWriter wire-up（已验过空白页能开，但本轮要看真内容）
> - P2-3-A 页计数（多页文档每页都要在 PDF 里）
> - P2-3-B 文字渲染（Latin → Adobe Reader 可搜索复制）
> - **P2-3-C 字体嵌入 + CJK**（中文文本能复制不乱码）
> - **P2-3-D JPEG / PNG 处理**（JPEG 字节级 passthrough，不膨胀）
> - **P2-3-E Canvas RenderTransform**（带嵌套 Canvas 的版面位置正确）
>
> **不验证**：PrintTicket 真值传递（filter 仍用 default()）、半透明组、矢量图形质量。
>
> **交回我什么**：按 §10 的报告模板填好发回。每一项失败都要带 §9 列的必交日志。

---

## 0. 用法说明

- 按章节顺序跑；每节都有 **目的 / 命令 / 预期 / 失败处理**。
- 命令前缀：`PS>` 普通 PowerShell；`PS#>` 必须 **管理员** PowerShell；`>` 任意 shell。
- 每一步**实际**输出存档（`Tee-Object` 或 `> log.txt`）。报告时附文件名即可。
- 任何一步失败 **立即停止往下**；按 §9 速查或直接报告。
- 某一步无法跑（缺前提条件），写 `SKIP: <原因>`。
- 报告目录约定：`target\p2_3-report-YYYY-MM-DD\`。脚本里 `-ReportDir` 也用这个路径。

---

## 1. 系统先决条件

| 项 | 怎么验证 | 不达标 |
|---|---|---|
| 已通过 P1-E4（驱动可装、能打）| 看 `target/p1e4-report-2026-05-06/P1_E4_TEST_REPORT.md` 是否全绿 | 先回到 P1-E4 |
| Windows 10 1809+ / 11 / Server 2019+ | `[Environment]::OSVersion` | 升级或换机 |
| Visual Studio 2022 + C++ workload + WDK | 同 P1-E4 §1 | 同 P1-E4 §1 |
| Rust 1.81+ msvc toolchain | `rustup show` | `rustup default stable-msvc` |
| **Admin** + **不是生产机** | `whoami /groups` | 必须 |
| **pdfium.dll** 可获取 | `scripts\fetch_pdfium.ps1` 能跑或网络可达 GitHub | 没网就先离线把 pdfium.dll 拷贝到 `target\release\` |
| **Adobe Reader 或 Foxit Reader** 可用 | 桌面图标或 `Get-Command` | 必须装一个，本轮所有"复制文字"判断都靠它 |
| **中文字体** Microsoft YaHei / SimSun / 宋体 | Word/Notepad 输入中文不乱码就行 | Win10/11 默认带 |
| **Chrome 或 Edge** 可打印 | 能打开任意网页 → Ctrl+P | 用 Edge 也行，关键是能选到 PrintDog V4 |
| Sysinternals **DebugView**（菜单 Capture → Capture Global Win32 + Events 都开） | 同 P1-E4 §1 | 同 P1-E4 §1 |
| Notepad / WordPad / 写字板 | 系统自带 | — |

---

## 2. 测试前 sanity check

### 2.1 单元测试基线

**目的**：保证测试机源码与我提交的一致。

```ps>
cd D:\gitSelfPro\printdog   # 或仓库实际路径
cargo fmt --all -- --check
cargo test --workspace
```

**预期合计 177 passed**（2026-05-08：再加 3 个 parser 真 spooler 形态用例 — `<Feature PageMediaSize><Option><ScoredProperty MediaSizeWidth>` 直读路径；叠加 P2-3 基线 142 + P3-9 v1 32）：

```
test result: ok. 43 passed; 0 failed; ...     # printdog (daemon)
test result: ok. 116 passed; 0 failed; ...    # printdog-filter
test result: ok. 18 passed; 0 failed; ...     # printdog-wire
```

`cargo fmt --check` 退出码 0。

**失败**：存 `01_cargo_test.log` 报告，不继续。

### 2.2 Release 构建 + pdfium 就位

```ps>
cargo build --release -p printdog
cargo build --release -p printdog-filter
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\fetch_pdfium.ps1
```

**预期**：
- `target\release\printdog.exe` 存在
- `target\release\printdog_filter.dll` 存在
- `target\release\pdfium.dll` 存在；脚本会打印 SHA256，记下来。

**失败**：
- pdfium 拉不下来 → 离线手动放 `target\release\pdfium.dll`，记报告里写"离线放置"。
- filter 编译失败 → 存 `02_filter_build.log` 报告。

### 2.3 driver doctor 自检

```ps>
.\target\release\printdog.exe driver doctor
```

**预期**：所有 9 项都 `ok` 或 `skipped`（admin 下 `testsigning` 这一项可能仍是 ok 或 warn — 没启 testsigning 就 warn，下面 §3 会启）。

**失败**：把整段输出存 `03_doctor_pre.log` 报告，按 doctor 给的提示先修。

---

## 3. 安装驱动

如果 P1-E4 装的驱动已经在，且 §2.2 重新编了 release dll，**必须先卸载再重装**，否则 spooler 仍在加载旧的 DLL：

```ps#>
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_dev_uninstall.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_dev_install.ps1
```

**预期**：脚本结尾打印 `PrintDog Virtual Printer installed and printer added.`，`Get-Printer -Name "PrintDog V4"` 看到新打印机，状态 `Normal`。

**失败**：日志存 `04_install.log`，附 `pnputil /enum-drivers | findstr -i printdog` 的输出。

---

## 4. 启 daemon

新开一个 **管理员 PowerShell**：

```ps#>
cd D:\gitSelfPro\printdog
$env:RUST_LOG = "info,printdog=debug"
.\target\release\printdog.exe serve --config .\printdog.toml | Tee-Object -FilePath .\target\p2_3-report-$(Get-Date -Format yyyy-MM-dd)\05_daemon.log
```

让它一直跑着；后面所有打印命令都从**另一个**窗口发。

> **诊断：抓真实 XPS 包**
> filter 现在认 `PRINTDOG_FILTER_DUMP_XPS_DIR` 环境变量。设置后，每个真打印任务的整包 XPS 都会落到该目录的 `xps-<job_uuid>.xps` 文件，方便事后离线检查 OPC 内部结构（特别是 `Resources/Fonts/` 与 `Resources/Images/` 真实命名）。
> 该变量需对**spooler 加载 filter 的进程**可见，所以要写到系统环境变量（不是当前 PowerShell）：
> ```ps#>
> $dumpDir = "C:\printdog-xps-dump"
> mkdir $dumpDir -Force | Out-Null
> [Environment]::SetEnvironmentVariable("PRINTDOG_FILTER_DUMP_XPS_DIR", $dumpDir, "Machine")
> # 重启 spooler 让新 env 生效
> Restart-Service Spooler
> ```
> 跑完测试再清掉：
> ```ps#>
> [Environment]::SetEnvironmentVariable("PRINTDOG_FILTER_DUMP_XPS_DIR", $null, "Machine")
> Restart-Service Spooler
> ```

**预期 log 里能看到**：
- `pipe acceptor listening` 或类似 — 命名管道起来了
- 没有 panic、没有 "permission denied"

**失败**：截出错误段写报告，并跑 `printdog driver doctor` 看 pipe 这一项。

---

## 5. P2-3-B：英文文本可复制（最低验收线）

### 5.1 操作

新窗口（普通 PowerShell 即可）：

```ps>
$report = "target\p2_3-report-$(Get-Date -Format yyyy-MM-dd)"
mkdir $report -Force | Out-Null

# 准备待打印的文件
$txt = "$report\hello.txt"
"Hello PrintDog V4. The quick brown fox jumps over the lazy dog. 0123456789." | Set-Content -Encoding UTF8 $txt

# 用 Notepad 打到 PrintDog V4
$notepad = "$env:WINDIR\System32\notepad.exe"
Start-Process -FilePath $notepad -ArgumentList "/p", "`"$txt`"" -Wait
```

> Notepad 的 `/p` 用**当前默认打印机**。把 PrintDog V4 临时设默认：
> `Get-Printer -Name "PrintDog V4" | Set-Printer -Default $true`（PowerShell 没有 `-Default`，用 WMI）：
> ```ps>
> $p = Get-WmiObject -Class Win32_Printer -Filter "Name='PrintDog V4'"
> $p.SetDefaultPrinter()
> ```
> 测试结束在 §8 还原。

等 5–10 秒让 daemon 处理。

### 5.2 找到产物 PDF

```ps>
$jobsDir = (Get-Content .\printdog.toml | Select-String '^path' | ForEach-Object {
    $_.Line -replace '^path\s*=\s*"','' -replace '"\s*$',''
}) + "\jobs"
# 取最新 job 目录
$latest = Get-ChildItem $jobsDir | Sort-Object LastWriteTime -Descending | Select-Object -First 1
Copy-Item "$($latest.FullName)\v4-document.pdf" "$report\05_hello.pdf"
"Job UUID: $($latest.Name)" | Tee-Object -Append "$report\05_hello.txt"
```

### 5.3 验收

打开 `$report\05_hello.pdf`：
- [ ] **能在 Adobe Reader / Foxit 里打开，不报损坏**
- [ ] **页数 = 1**
- [ ] **能用鼠标选中"Hello PrintDog V4"，Ctrl+C，粘贴出来文字与 hello.txt 内容一致**（允许末尾换行差异）
- [ ] **PDF 文件大小 < 50 KB**（Latin 文本 + 内嵌字体子集）

**失败**：把 PDF 文件 + DebugView 日志一起存进 `$report\05_*.dmp`/`.log` 报告。

---

## 6. P2-3-C：CJK 中文可复制（**关键，第一次真用**）

### 6.1 操作

```ps>
$cjk = "$report\hello-cjk.txt"
"你好 PrintDog 虚拟打印机测试。第一行。" + "`r`n" + "中文应可被搜索和复制。0123 ABC。" + "`r`n" + "宋体 / 微软雅黑 / 等线 都试试。" | Set-Content -Encoding UTF8 $cjk
Start-Process -FilePath $notepad -ArgumentList "/p", "`"$cjk`"" -Wait
```

> 如果 Notepad 默认字体不支持中文，先在 Notepad 里用 **格式 → 字体** 选「微软雅黑 / Microsoft YaHei」再打。
> 或者直接用 WordPad（`write.exe /p file.rtf`）打一份带中文的 RTF 也行。

抓产物（同 §5.2，文件名换 `06_cjk.pdf`）。

### 6.2 验收（**必填项**）

- [ ] **PDF 能正常打开**
- [ ] **能选中「你好 PrintDog」复制出来的字面就是这五个字 + 空格 + Latin**（不能是方块、问号、乱码、PUA 编号）
- [ ] **「宋体 / 微软雅黑 / 等线」也能复制**
- [ ] **Adobe Reader 的"查找"（Ctrl+F）能搜到"中文应可被搜索"**（搜得到 = 字符已正确编码到 ToUnicode CMap）
- [ ] **PDF 文件大小**：1–3 行短中文应在 100 KB 以内（pdfium 自动子集）；超 1 MB 说明字体没子集化或整套字体被嵌入，记录下来。

### 6.3 走查 daemon log

`$report\05_daemon.log` 里这一段任务对应的输出应该有：

```
[printdog_filter] PDF backend = pdfium (auto)
[printdog_filter] XPS input buffered xps_bytes=...
[printdog_filter] XPS page count page_count=1
[printdog_filter] PDF body rendered pdf_bytes=...
```

**不应该有**：
- `FontUri did not resolve in package; falling back to Helvetica` — 出现说明字体没找到，PDF 一定乱
- `pdfium font load failed` — 字体被找到但 pdfium 拒收，可能 ODTTF 反混淆错位

如果出现 `FontUri did not resolve`，紧跟着会有一条
`OPC entries near unresolved URI prefix=Resources/Fonts/ archive_entry_count=… entries=[…]`，
这条把 archive 里实际存在的 Font part 路径列出来（最多 20 条）。把这两行一起贴进 `06_cjk_diag.log`，并且按 §4 的提示打开 `PRINTDOG_FILTER_DUMP_XPS_DIR` 重打一次，把 `xps-<uuid>.xps` 一并归档。

---

## 7. P2-3-D：JPEG 不膨胀

### 7.1 操作

找一张 **JPEG 图片**（任意 1–3 MB 的 .jpg，记下原文件大小），方法二选一：

**方法 A（最直接）**：mspaint 加载 + 默认打印机打印
```ps>
$jpg = "C:\path\to\some-photo.jpg"        # 改成你机器上一张真 jpg
$origSize = (Get-Item $jpg).Length
"orig jpg bytes = $origSize" | Tee-Object "$report\07_jpg_orig.txt"
Start-Process -FilePath "$env:WINDIR\System32\mspaint.exe" -ArgumentList "/p", "`"$jpg`"" -Wait
```

**方法 B（更接近真实场景）**：用 Edge / Chrome 打开一个含 JPEG 的网页（任意博客文章带大图都行），Ctrl+P → 打印机选 PrintDog V4 → Print。

抓产物（文件名 `07_jpg.pdf`）。

### 7.2 验收（**关键**）

- [ ] **PDF 能正常打开，图像视觉上和原 JPEG 一致**（不是糊的、不是黑块）
- [ ] **PDF 文件大小 ≤ 原 JPEG 大小 × 1.3**（允许文字 + 字体 + xref 占的小头）
  - 如果 PDF 比 JPEG 大 5×、10× → JPEG 没走 passthrough，被 decode + flate 重压了，记录"DEGRADED: image bloat"。

### 7.3 走查 daemon log

不应有 `image URI did not resolve in package` 或 `image placement failed`。如有，紧跟着会有一条 `OPC entries near unresolved URI prefix=Resources/Images/ … entries=[…]`，列出 archive 里真实的 Image part；连同 `PRINTDOG_FILTER_DUMP_XPS_DIR` dump 出来的 `xps-<uuid>.xps`，一并贴进 `07_jpg_diag.log`。

---

## 8. P2-3-E：复杂版面（Word + 嵌套 Canvas）

### 8.1 操作

找一份 **真实** Office / WPS 文档，要求至少满足：

- 多页（≥ 3 页）
- 含中文 + 英文 + 数字
- 有粗体 / 斜体 / 不同字号
- 含至少一张内嵌图片
- 有表格或文本框（这些会触发嵌套 `<Canvas RenderTransform>`）

如果手头没有，用任意一份内部周报 / 项目文档都行。打到 PrintDog V4：

```ps>
# 在 Word/WPS 里：文件 → 打印 → 选择 PrintDog V4 → 打印
# 等 daemon 处理完
```

抓产物（文件名 `08_doc.pdf`）。

### 8.2 验收

- [ ] **页数等于源文档**（`Get-ChildItem ...\v4-document.pdf` 在 Adobe Reader 里看页数）
- [ ] **文字位置目测正确**——标题没整体偏移、段落没错行、表格里的字没跑出格子
- [ ] **图片在该出现的页上、位置大致正确**（允许 ± 几 mm 的 PDF 取整误差）
- [ ] **没有出现"幽灵页"或"重复页"**
- [ ] **整文本可被 Adobe Reader 全文搜索**（随便挑文档里某句话，Ctrl+F 能定位）

### 8.3 失真允许档

下面这些**目前已知不完美**，看到记录但不算 fail：
- 半透明印章 / 水印混色（P2-7 还没做）
- 矢量绘图（柱状图、流程图）走样或缺失
- 旋转 90° 的图片占了它的 axis-aligned bounding box 而不是真旋转过来（P2-3-E 当前实现）
- 行内 ligature 的等距 — Indices 还没启用

这些请在报告里单独写一段「目测异常清单」，附 PDF 的截图。

---

## 9. 回归（P0 + P1）

```ps>
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\e2e.ps1
```

**预期**：`ALL E2E CHECKS PASSED`。任何一条 FAIL 都贴出来。

另外跑一遍 §2.3 doctor，对比 §2.3 输出，确认 9 项都没回退。

存 `09_e2e.log` + `09_doctor_post.log`。

---

## 10. 失败速查（先看这里再来问）

| 现象 | 最常见原因 | 怎么验证 |
|---|---|---|
| 打印按下去但 daemon 一动不动 | spooler 没加载新 DLL（旧版还在用）| Restart-Service Spooler；先卸再装驱动 |
| daemon log 里无任何 `pipe.connection` | filter 根本没起来 | DebugView 看 `[printdog_filter]`；没有 → spooler 没载 DLL；有 panic → core dump 报告 |
| PDF 打不开 / Adobe 报损坏 | render_pages 报错或被 stub 兜了 | log 里搜 `pdfium ... failed`；搜 `falling back to stub passthrough` |
| 中文显示成方块 / PUA | 字体没嵌入 / FontUri 没解析 | log 搜 `FontUri did not resolve` 或 `pdfium font load failed` |
| 中文能看但复制是 PUA / 乱码 | pdfium 没生成正确 ToUnicode CMap | 把 PDF 用 `qpdf --qdf` dump 出来看 ToUnicode；记报告 |
| JPEG PDF 比原 JPEG 大很多 | passthrough 路径没走，被 decode 了 | log 里搜 `image placement failed`；看 `xps::images::detect_format` 是否当成 Other |
| 多页打印只出一页 | XPS 多文档结构没被 page_count 识别 | log 搜 `XPS page count page_count=1`；配上 §8 的真源文档可重现就报 bug |
| 装驱动失败 "驱动包已损坏" | INF 内 pdfium.dll 缺失或签名错 | `pnputil /enum-drivers` + 重新跑 fetch_pdfium 后再 install |

必交日志（每个失败项都需要）：
- `target\p2_3-report-YYYY-MM-DD\05_daemon.log` 对应任务时段段落
- DebugView 导出（`File → Save As`）当时的 .log
- 失败那个产物 PDF（如果生成了）
- `cargo test --workspace` 输出

---

## 11. 报告模板

复制这一段到 `target\p2_3-report-YYYY-MM-DD\P2_3_TEST_REPORT.md` 填好回传。

```markdown
# P2-3 真机测试报告

- 日期：2026-MM-DD
- 测试人：
- 测试机：Windows X.Y build Z（`[Environment]::OSVersion`）
- Git HEAD：（`git rev-parse HEAD`，没初始化就写"未提交"+ 描述本地状态）
- pdfium.dll SHA256：（fetch_pdfium 输出）
- Adobe Reader 版本：

## §2 sanity
- [ ] 2.1 cargo test 133 passed       证据：01_cargo_test.log
- [ ] 2.2 release 构建 + pdfium 就位   证据：02_filter_build.log
- [ ] 2.3 driver doctor 9 项 ok/skip   证据：03_doctor_pre.log

## §3 driver install
- [ ] PrintDog V4 状态 Normal           证据：04_install.log

## §4 daemon 启动
- [ ] pipe acceptor listening 出现       证据：05_daemon.log
- [ ] 无 panic                            证据：05_daemon.log

## §5 P2-3-B Latin
- [ ] PDF 可开 + 1 页 + 文本可复制 + < 50 KB
- 实测大小：__ KB
- 备注：

## §6 P2-3-C CJK
- [ ] 中文可复制（粘贴比对一致）
- [ ] Adobe Ctrl+F 搜得到
- [ ] 没有 "FontUri did not resolve" / "pdfium font load failed" 日志
- 实测大小：__ KB
- 字体表现备注（哪几款字体试过 / 哪个失败）：

## §7 P2-3-D JPEG
- [ ] 视觉一致
- [ ] PDF / 原 JPEG 大小比 ≤ 1.3
- 原 JPEG：__ KB
- 产物 PDF：__ KB
- 比值：__×

## §8 P2-3-E 复杂版面
- [ ] 页数等于源文档
- [ ] 文字位置目测正确
- [ ] 图片位置大致正确
- [ ] 全文 Ctrl+F 可搜
- 用的什么文档：
- 目测异常清单（不算 fail，仅记录）：

## §9 回归
- [ ] e2e.ps1 ALL PASSED                  证据：09_e2e.log
- [ ] driver doctor 同 §2.3 一致           证据：09_doctor_post.log

## 总评
- 通过 / 部分通过 / 失败
- 阻塞项（每条一句话 + 关联日志）：
- 非阻塞但应该 follow-up 的（每条一句话）：
```

---

## 12. 跑完之后

- `Restore-DefaultPrinter`：把默认打印机恢复成你测试前的（在 `Get-WmiObject Win32_Printer | ? Default`，比对一下）。
- 把整个 `target\p2_3-report-YYYY-MM-DD\` 目录打包发回。
- **不要**卸载驱动，留着方便我后续问"你那台机现在还能复现吗"。如果一定要卸，跑 `scripts\v4_dev_uninstall.ps1`。

---

## 13. P3-9：PrintTicket 真值传递（**额外章节，可独立验收**）

> **代码范围**：
> - filter 从 XPS 包按 OPC rels 链抽 job-level PrintTicket，把用户在系统打印对话框里选的纸张 / 方向 / 份数 / 色彩 / 双面填进 wire 帧的 ticket_json
> - pdfium 在 fpage 没有 Width/Height 时回落到 ticket 的纸张尺寸（real-world 多数应用 fpage 都自带尺寸，所以这条 fallback 主要是兜底）
> - daemon 解析 ticket_json 后把 `ticket_paper_size_mm` / `ticket_orientation` / `ticket_copies` / `ticket_color_mode` / `ticket_duplex` 写进 `metadata.json`
>
> **验收核心证据 = `metadata.json`**。PDF 页面尺寸只是辅助（多数情况 fpage 自带，ticket fallback 不触发）。
>
> 前提：§1–§4 已经走完（驱动重装到 release 版、daemon 在跑、PrintDog V4 是默认打印机或可选）。本章不再重复装机步骤。
>
> **2026-05-08 v1 报告（target/p3_9-report-2026-05-07）已修**：parser 不识别真 spooler `<Feature PageMediaSize><Option><ScoredProperty MediaSizeWidth>` 形态 → 已扩展。
>
> **2026-05-08 v2 报告（target/p3_9-report-2026-05-08-v2）**：Letter ✅ / Landscape ✅ / **copies = v4 by-design deferred**。证据见 13_copies_print_config.json：spooler 接受了我们 PDC 的 ParameterDef 但**静默覆盖** MaxValue / DisplayName / Mandatory 回它的内置值（MaxValue=1）。`psk:JobCopiesAllDocuments` 是 v4 spooler-managed 参数，PDC ParameterDef 不是合法 override 通道，要让 PrintTicket 真带 copies>1 得写 JSConstraints（驱动侧 JS）。个人使用不需要：spooler re-queue 自然会发 N 份，每作业 copies=1，物理上正确。
>
> 因此当前 §13.3 的"copies = 3"那条**已不再期望通过**；只跑 §13.1 / §13.2 即可。

### 13.1 用例 1：选 US Letter 纸张

**目的**：验证非 A4 纸张选择能流到 daemon。

操作：

```ps>
$report = "target\p2_3-report-$(Get-Date -Format yyyy-MM-dd)"
mkdir $report -Force | Out-Null

# 准备最简文本
$txt = "$report\p3_9-letter.txt"
"P3-9 paper-size test: US Letter selected." | Set-Content -Encoding UTF8 $txt

# 用 Notepad 的"打印"对话框（不要用 /p）选 PrintDog V4 + Letter
notepad $txt
# Notepad 里：文件 → 打印 → 打印机选 PrintDog V4 → 首选项 → 纸张 = Letter → 确定 → 打印
```

抓产物：

```ps>
$jobsDir = (Get-Content .\printdog.toml | Select-String '^path' | ForEach-Object {
    $_.Line -replace '^path\s*=\s*"','' -replace '"\s*$',''
}) + "\jobs"
$latest = Get-ChildItem $jobsDir | Sort-Object LastWriteTime -Descending | Select-Object -First 1
Copy-Item "$($latest.FullName)\v4-document.pdf" "$report\13_letter.pdf"
Copy-Item "$($latest.FullName)\metadata.json" "$report\13_letter_metadata.json"
"Job UUID: $($latest.Name)" | Tee-Object -Append "$report\13_letter.txt"
```

**验收**（必填）：

- [ ] **`13_letter_metadata.json` 含 `ticket_paper_size_mm`**，数值约为 `[215.9, 279.4]`（Letter = 8.5 × 11 inch；允许 ± 1 mm 误差）。如果字段缺失或值为 `[210.0, 297.0]` 说明 ticket 没拿到 Letter，仍是 A4 default。
- [ ] **filter 日志（`%ProgramData%\PrintDog\filter\filter-YYYY-MM-DD.log`）能搜到 `ticket prepared` 一行**，字段包括 `paper_w_mm=Some(215.9)` / `paper_h_mm=Some(279.4)`。如果 `paper_w_mm=None`，提取链断了。
- [ ] **PDF 页面尺寸 ≈ 612 × 792 pt**（用 pdfinfo / Adobe Reader 看页面属性即可）。辅助项，因为 Notepad 的 fpage 一般也写了 Letter 尺寸；只验 ticket 的话看上面两条就够。

**失败处理**：

- `metadata.json` 完全没有 `ticket_*` 字段 → 你装的 daemon 还是旧版（不带 P3-9 持久化），重新 `cargo build --release -p printdog` 替换 `printdog.exe` 后再测。
- filter 日志没 `ticket prepared` 一行 → 你装的还是旧 DLL，`v4_dev_uninstall.ps1` + `v4_dev_install.ps1` 重来一次。
- 看到 `ticket prepared` 但 `paper_w_mm=None` → filter 日志同段会有 `no PrintTicket part found in XPS package` 或 `PrintTicket XML parse failed`，把这条 + dump 出来的 `xps-<uuid>.xps` 一并归档到 `13_letter_diag.log`。

### 13.2 用例 2：横向方向

**目的**：验证 orientation 能流到 daemon。

操作：同 §13.1，但在 Notepad 打印 → 首选项里把方向改为 **横向 (Landscape)**，纸张改回 A4 减小变量。

抓产物，文件名 `13_landscape.pdf` / `13_landscape_metadata.json`。

**验收**：

- [ ] **`13_landscape_metadata.json` 含 `ticket_orientation: "landscape"`**。
- [ ] filter 日志同段 `ticket prepared` 含 `orientation=Some("landscape")`。
- [ ] PDF 页面**视觉上**是横向（宽 > 高，纸张属性 ≈ 842 × 595 pt 而非 595 × 842）。

### 13.3 用例 3：多份打印（**deferred — v4 by-design，不再期望通过**）

> **2026-05-08 决策**：`psk:JobCopiesAllDocuments` 是 v4 spooler-managed 参数，
> PDC ParameterDef 无法 override（spooler 静默覆盖 MaxValue 回 1）。要让
> PrintTicket 真带 copies>1 必须用 JSConstraints；个人使用不需要，spooler
> re-queue 自然会物理多打。这一项保留下面的步骤仅作历史记录，**不再算
> 失败**；如果以后真的要 driver-side 多份再考虑 JSConstraints。

**目的**（历史）：验证 copies 能流到 daemon。

操作：同 §13.1，但份数填 **3**（仍 A4 / 纵向）。

抓产物 `13_copies.pdf` / `13_copies_metadata.json`。

**验收**：

- [ ] **`13_copies_metadata.json` 含 `ticket_copies: 3`**。
- [ ] filter 日志同段 `ticket prepared` 含 `copies=Some(3)`。
- [ ] **PDF 仍是 1 页**（份数由打印系统/daemon 处理，不该把 PDF 内容复制三遍）。如果 PDF 是 3 页，写 "BUG: filter 把 copies 误解为 page 复制"。

### 13.4 走查 filter 日志必看字段

filter 日志路径：`%ProgramData%\PrintDog\filter\filter-YYYY-MM-DD.log`
（这是 filter 自己写的；它运行在 PrintFilterPipelineSvc 里，**不**走 daemon 的日志通道）

每个用例任务对应的段，应该按这个顺序出现：

```
[printdog_filter] reading XPS input stream
[printdog_filter] XPS input buffered xps_bytes=...
[printdog_filter] XPS dumped for offline inspection path=...     # 仅当开了 PRINTDOG_FILTER_DUMP_XPS_DIR
[printdog_filter] ticket prepared ticket_bytes=... copies=Some(...) orientation=Some(...) paper_w_mm=Some(...) paper_h_mm=Some(...)
[printdog_filter] XPS page count page_count=...
[printdog_filter] PDF body rendered pdf_bytes=...
```

**不应该出现**（出现就是 P3-9 半通）：

- `no PrintTicket part found in XPS package; ticket stays default`（任何用例）
- `PrintTicket XML parse failed`

如果三个用例任一出现上面其中一条，把整段日志 + 对应 `xps-<uuid>.xps` 归档到 `13_p3_9_diag.log`。

### 13.5 13 节报告补丁

把这一段加到 §11 报告模板末尾：

```markdown
## §13 P3-9 PrintTicket 真值

### 13.1 Letter 纸张
- [ ] metadata.json ticket_paper_size_mm 接近 [215.9, 279.4]
- [ ] filter 日志 'ticket prepared' paper_w_mm/h_mm 正确
- 实测 ticket_paper_size_mm：__
- 备注：

### 13.2 横向
- [ ] metadata.json ticket_orientation = "landscape"
- [ ] filter 日志 'ticket prepared' orientation = Some("landscape")
- 实测：

### 13.3 多份
- [ ] metadata.json ticket_copies = 3
- [ ] filter 日志 'ticket prepared' copies = Some(3)
- [ ] PDF 页数仍 = 1

### 13.4 异常诊断
- [ ] 三个用例都没出现 "no PrintTicket part found" / "PrintTicket XML parse failed"
- 否则附 13_p3_9_diag.log + 对应 xps-<uuid>.xps
```
