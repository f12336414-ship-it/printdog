# PrintDog V4 虚拟打印机 — 实施计划与进度日志

> 配套：`docs/V4_DRIVER_ARCHITECTURE.md`（架构与契约）
> 用法：每完成一项工作，**在对应阶段的"进度日志"小节按 `YYYY-MM-DD` 追加一条记录**。下次会话从最新一条往下接。
> 优先：架构文档里的"反模式"是硬约束，做之前先核对一遍。

---

## 0. 怎么接手（New Session 必读）

下次会话开始时按这个顺序进入：

1. 读 `docs/NEXT_SESSION_HANDOFF.md` 的最新交接段
2. 读本文件的 **§1 总览** 和 **§2 阶段全景**
3. 找当前 `进行中` 的阶段，跳到它的 "进度日志" 小节看最新一条
4. 看该阶段的 "完成定义" 和 "下一步入口"
5. 不清楚就回到 `docs/V4_DRIVER_ARCHITECTURE.md` 找契约定义

⚠️ 本计划是**增量计划**，不要重新设计；要改架构请先动 `V4_DRIVER_ARCHITECTURE.md` 并记录修订。

---

## 1. 总览

> **2026-05-07 范围调整**：本项目定位**个人使用**，不公开分发。
> P4（EV 证书 + WHQL + 公开 beta）整段 **deferred — 个人使用永不触发**，
> 真到要公开分发再起。dev 路线（自签 cert + testsigning + `v4_dev_install.ps1`）
> 永久就是默认装机方式。R1 风险随之关闭。

| 阶段 | 主题 | 主要产出 | 大致工时 | 阻塞依赖 |
|---|---|---|---|---|
| **P0** | Daemon 侧地基（pipe/limits）+ mock 联调 | Rust 模块 + e2e 用例 | 1-2 周 | 无 |
| **P1** | Filter 骨架（Rust cdylib，XPS dump 透传）| Rust DLL + INF/manifest 草案 | 2-3 周 | 无（EV 流程已废） |
| **P2** | PDF 转换核心（pdfium-render）| Filter 输出真 PDF | 3-4 周 | P1 |
| **P3** | 完整功能 + 自用 dogfood | 安装脚本打磨、CLI 集成、自动启动 | 1-2 周 | P2 |
| ~~**P4**~~ | ~~签名 + WHQL + 公开 beta~~ | **deferred — 个人使用不触发** | — | — |
| ~~**P5**~~ | ~~v1.0 GA~~ | **deferred — 看 P3 完成后是否还想公开分发** | — | — |

到 P3 完成（v4 路线在自己机器上长期可用）就视为本项目主线完成。
公开分发是未来的可选扩展，不在主线工时里。

### 1.1 语言矩阵

**默认语言：Rust**（架构 v0.3）。下表列出**必须不是 Rust** 的部分，每条都给理由。

| 产物 | 语言 | 为什么不是 Rust |
|---|---|---|
| Daemon (`src/`) | Rust | — |
| 共享 wire 库 (`crates/printdog-wire`) | Rust | — |
| Filter DLL (`driver/filter`) | Rust (cdylib) | — |
| 驱动包 INF (`driver/inf/PrintDog.inf`) | INF 文本 | `pnputil` 强制格式 |
| v4 驱动 manifest (`driver/inf/PrintDogManifest.xml`) | XML | Windows v4 driver schema 强制 |
| PrintCapabilities / PrintTicket | XML | Windows 打印子系统强制 |
| dev install / uninstall (`scripts/v4_dev_*.ps1`) | PowerShell | `signtool` / `pnputil` / `Add-Printer` 的事实标准胶水 |
| MSI 安装包 (P3, `installer/`) | WiX (XML + MSBuild) | MSI 工业标准；cargo-wix 可桥接 |
| CI 签名脚本 (P4) | PowerShell | `signtool.exe` / Azure Code Signing 调用习惯 |
| 性能基准 (P2-10/11) | PowerShell | 跟现有 `default-printer-bench.ps1` 风格一致 |
| 测试 e2e (`scripts/e2e.ps1`) | PowerShell | 现有体系，不破坏 |

**绝对不引入的语言**（即使有现成轮子）：
- C/C++（除非 windows-rs 真的不能绑某个 IPP 接口；目前未发现这种情况）
- C#（除非 P3 决定做属性页 GUI；目前不做）
- JavaScript（除非 P3 决定做 PrinterExtension JS；目前不做）
- Python（运行时没必要）

---

## 2. 阶段全景

### 阶段索引

- [§3 P0 Daemon 地基](#3-p0--daemon-侧地基)
- [§4 P1 Filter 骨架](#4-p1--filter-骨架)
- [§5 P2 PDF 转换核心](#5-p2--pdf-转换核心)
- [§6 P3 完整功能 + 安装](#6-p3--完整功能--安装)
- [§7 P4 签名与 WHQL](#7-p4--签名与-whql)
- [§8 P5 v1.0 GA](#8-p5--v10-ga)
- [§9 横切工作流](#9-横切工作流)
- [§10 风险登记表](#10-风险登记表)

---

## 3. P0 — Daemon 侧地基

**目标**：在不依赖 Filter 的前提下，把 daemon 这边能独立完成的部分全部到位，用一个 mock filter（PowerShell / 简单 Rust 程序）模拟 wire 协议喂数据，跑通端到端。

### 3.1 工作分解

| # | 项 | 文件 / 路径 | 类型 |
|---|---|---|---|
| P0-1 | 新增 `[limits]` 配置段 | `src/config.rs` | 改 |
| P0-2 | 新增 `runtime/mod.rs`、`runtime/limits.rs` | `src/runtime/` | 新增 |
| P0-3 | 把 `LimitGuards` 注入 `AppState` | `src/api.rs`、`src/main.rs` | 改 |
| P0-4 | 现有 IPP 上传走 `inflight_uploads` 信号量 | `src/ipp.rs` | 小改 |
| P0-5 | 新增 `sources/mod.rs` 模块（暂只导出 pipe）| `src/sources/` | 新增 |
| P0-6 | 实现 `sources/pipe/frame.rs`（编解码 + 单元测试）| `src/sources/pipe/frame.rs` | 新增 |
| P0-7 | 实现 `sources/pipe/ticket.rs`（JSON schema v1）| `src/sources/pipe/ticket.rs` | 新增 |
| P0-8 | 实现 `sources/pipe/mod.rs`（acceptor + 一个连接处理器）| `src/sources/pipe/mod.rs` | 新增 |
| P0-9 | 在 `main.rs` 启动 pipe acceptor（受 `[limits]` 配 `enabled`） | `src/main.rs` | 改 |
| P0-10 | 新增 mock filter：`scripts/v4_mock_filter.ps1` | `scripts/` | 新增 |
| P0-11 | 在 `scripts/e2e.ps1` 加 v4 pipe smoke 用例 | `scripts/e2e.ps1` | 改 |
| P0-12 | 给新增模块写 `cargo test` 单元用例 | 各模块内 | 新增 |
| P0-13 | 更新 `printdog.example.toml` 加 `[limits]` `[pipe]` 默认值 | `printdog.example.toml` | 改 |

### 3.2 完成定义（DoD）

- `cargo fmt -- --check` + `cargo test` + `cargo build --release` 全绿
- mock filter 写一个 50 KB PDF 帧到 `\\.\pipe\printdog\spool\<uuid>`，daemon 能：
  1. 接收并解帧
  2. 落盘到 `data/files/jobs/<job_id>/`
  3. 写入 SQLite，状态从 `Received` → `Stored` → `Queued`
  4. worker 拿到（dry-run 模式直接 completed）
  5. webhook 触发（如果配了）
- `scripts/e2e.ps1` 新增的 v4 pipe smoke 用例通过
- 在不启动 pipe（`[pipe].enabled = false`）时，所有现有功能行为零变化
- 内存压测：mock filter 连发 1000 个 1 MB 帧，daemon RSS 浮动 ≤ 50 MB

### 3.3 下一步入口

完成 P0 后，daemon 这边就**完全准备好接 filter 的真实数据**了。立刻可以开 P1 而不需要 P0 完全冻结，因为 wire 协议已经定型。

### 3.4 进度日志

> 格式：`YYYY-MM-DD | 项 | 简述 | 状态` 状态：✅ 完成 / ⏳ 进行中 / ⛔ 阻塞 / 🔁 复跑

```text
2026-05-01 | P0-1  | src/config.rs 加 LimitsConfig + PipeConfig，含 default 实现和环境变量覆盖；不破坏旧配置 | ✅
2026-05-01 | P0-13 | printdog.example.toml 加 [limits] 和 [pipe] 段，[pipe].enabled 默认 false | ✅
2026-05-01 | —     | cargo check 通过 | ✅
2026-05-01 | P0-2  | 新增 src/runtime/{mod,limits}.rs；LimitGuards 持有三个 Arc<Semaphore>，附 3 个单元测试 | ✅
2026-05-01 | P0-3  | AppState 加 limits 字段；main.rs 从 [limits] 构造 LimitGuards 并注入；启动日志打印当前上限 | ✅
2026-05-01 | —     | cargo test runtime:: 3 passed | ✅
2026-05-01 | P0-5  | 新增 src/sources/{mod,pipe/mod}.rs 模块骨架，挂到 main.rs；架构上确立"所有源最终汇到 JobService"原则 | ✅
2026-05-01 | P0-6  | sources/pipe/frame.rs：wire v1 编解码；流式 PDF 写入(64 KiB chunk，不进 Vec)；ABORT 帧、长度上限、bad magic/version/flags/trailer/utf8 全覆盖 | ✅
2026-05-01 | P0-7  | sources/pipe/ticket.rs：PrintTicket schema v1 + extra Map 保留未知字段；版本 + 必填校验 | ✅
2026-05-01 | —     | 新增依赖 bitflags 2 | 工程 |
2026-05-01 | —     | cargo test sources:: 18 passed (frame 12 + ticket 6) | ✅
2026-05-01 | P0-4  | src/ipp.rs read_ipp_body 在确认 operation 含文档时 acquire inflight_uploads 许可；新增 perf 字段 permit_wait_ms；非文档操作零开销 | ✅
2026-05-01 | —     | cargo test 全量 35 passed | ✅
2026-05-01 | —     | 架构 v0.2：§5.3 改为单 pipe 多实例，job_uuid 走帧体；同步更新修订记录 | ✅
2026-05-01 | P0-5  | sources/pipe/mod.rs 加 spawn 入口；non-Windows fallback 返回 None 并日志告知 | ✅
2026-05-01 | P0-8  | sources/pipe/acceptor.rs：单 pipe 多实例 acceptor；pipe_accepts + inflight_uploads 双信号量；30s 空闲超时；ABORT 帧支持；trailer 校验失败清理 tmp；4 个文件名/abort 单元测试 | ✅
2026-05-01 | P0-9  | main.rs 启动 pipe 入口（默认 disabled）；与 worker/webhook/maintenance 同级生命周期 | ✅
2026-05-01 | —     | tokio Cargo.toml 加 net feature；cargo test 全量 39 passed | ✅
2026-05-01 | P0-10 | scripts/v4_mock_filter.ps1：PowerShell 客户端，连接 pipe 并写完整 wire-v1 帧；支持 -Abort、-PdfPath、-JobName | ✅
2026-05-01 | P0-11 | scripts/e2e.ps1：Write-Config 加 -PipeEnabled / -PipeNamePrefix；主 dry-run service 启用 pipe（per-run unique prefix）；新增"v4 pipe intake"smoke 段，调 mock filter 后通过 REST 验证 job 状态进入 completed | ✅
2026-05-01 | P0-12 | sources/pipe/acceptor.rs 把 handle_connection 抽成 generic over AsyncRead；附 3 个集成测试：完整帧→Queued、abort 帧→Aborted（不消耗 inflight 许可）、截断帧→error 且 tmp 清理；总共 7 个 acceptor 测试 | ✅
2026-05-01 | —     | cargo fmt clean；cargo test 全量 42 passed；cargo build --release 干净 0 警告 | ✅
2026-05-01 | —     | **P0 阶段完成** | ✅
```

---

## 4. P1 — Filter 骨架（Rust）

**目标**：Rust cdylib filter 能被 spooler 加载、能读到 XPS、把 XPS spool 字节通过 wire v1 帧投递给 daemon（**先不转 PDF**，payload 暂时填 XPS 字节做调试）。打通"v4 驱动安装 → 应用打印 → filter 触发 → daemon 收到帧"链路。

> **语言决策**：Filter 用 Rust（架构 v0.3）。INF / manifest XML / install 脚本仍非 Rust，原因见架构 §4.1 表。

### 4.1 工作分解

| # | 项 | 路径 | 语言 / 类型 |
|---|---|---|---|
| P1-A1 | 把 `src/sources/pipe/frame.rs` + `ticket.rs` 抽成共享子 crate `printdog-wire`；daemon 改成 import | `crates/printdog-wire/` + `Cargo.toml` workspace 化 | Rust 重构 |
| P1-A2 | 新建 cargo workspace 成员 `driver/filter/`（cdylib），加 `windows` + `windows-implement` 依赖 | `driver/filter/Cargo.toml`、`src/lib.rs` 骨架 | Rust 新增 |
| P1-A3 | 写 `driver/inf/PrintDog.inf`（v4 驱动包描述，引用 manifest 和 filter dll） | `driver/inf/PrintDog.inf` | INF 文本 |
| P1-A4 | 写 `driver/inf/PrintDogManifest.xml`（v4 manifest：DriverCategory + RenderFilter + CLSID） | `driver/inf/PrintDogManifest.xml` | XML |
| P1-B1 | `lib.rs`：`DllMain` / `DllGetClassObject` / `DllCanUnloadNow` + ClassFactory | `driver/filter/src/lib.rs` | Rust 新增 |
| P1-B2 | `core::panic_guard`：`extern "C"` 边界用 `catch_unwind` 包裹，panic → HRESULT | `driver/filter/src/core/panic_guard.rs` | Rust 新增 |
| P1-B3 | `core::error`：`anyhow::Error` ↔ `HRESULT` 映射 | `driver/filter/src/core/error.rs` | Rust 新增 |
| P1-B4 | `core::resource_guard`：page count + RSS 上限（用 `GetProcessMemoryInfo`），超限返 Err | `driver/filter/src/core/resource_guard.rs` | Rust 新增 |
| P1-C1 | `filter::PrintDogFilter`：`#[implement(IPrintPipelineFilter)]` 实现 InitializeFilter / StartOperation / ShutdownOperation | `driver/filter/src/filter.rs` | Rust 新增 |
| P1-C2 | `xps::reader`：包 `IXpsDocumentPackageTarget`，按页流式 yield；用 `windows-rs` 接 XPS API | `driver/filter/src/xps/reader.rs` | Rust 新增 |
| P1-C3 | `ticket::parser`：PrintTicket XML → 最小内部 struct（job_name / paper / orientation / copies）；用 `quick-xml` 或 `roxmltree` | `driver/filter/src/ticket/parser.rs` | Rust 新增 |
| P1-D1 | `ipc::frame`：从 `printdog-wire` re-export FrameFlags / FrameLimits / write_header 等 | `driver/filter/src/ipc/frame.rs` | Rust 新增（薄壳）|
| P1-D2 | `ipc::pipe_client`：`tokio::net::windows::named_pipe::ClientOptions::open` 同步包装（filter 单线程同步即可），写完整帧 | `driver/filter/src/ipc/pipe_client.rs` | Rust 新增 |
| P1-D3 | `pdf::PdfWriter` trait + `pdf::stub::PassthroughXpsWriter`：**临时**把 XPS 字节直接当 payload；P2 替换 | `driver/filter/src/pdf/{mod,stub}.rs` | Rust 新增 |
| P1-D4 | `filter::PrintDogFilter` 串联 reader → stub writer → pipe client；ResourceGuard 顶层包裹 | `driver/filter/src/filter.rs` | Rust 收口 |
| P1-E1 | dev 安装脚本：启用 test signing、做 self-signed cert、`signtool` 签 dll、`pnputil /add-driver`、`Add-Printer` | `scripts/v4_dev_install.ps1` | PowerShell 新增 |
| P1-E2 | dev 卸载脚本：`Remove-Printer`、`pnputil /delete-driver` | `scripts/v4_dev_uninstall.ps1` | PowerShell 新增 |
| P1-E3 | `driver/README.md`：怎么 cargo build → 怎么签 → 怎么装 → 怎么调试（DebugView for OutputDebugString） | `driver/README.md` | Markdown |
| P1-E4 | 用 Notepad 打印一行字，验证 daemon 收到帧 | 手测 | — |

### 4.2 完成定义

- `cargo build --release -p printdog-filter --target x86_64-pc-windows-msvc` 通过，产出 `printdog_filter.dll`
- `cargo test` 全量绿（含 `printdog-wire`，原 daemon 测试不能因为重构掉一个）
- 在开发机（开 test signing）安装 `PrintDog V4` 打印机，列表可见、状态 Ready
- 从 Notepad / WordPad / Chrome 打印一份文档：
  - filter 被 spooler 加载（任务管理器看到 `PrintFilterPipelineSvc` 起新实例）
  - daemon 日志看到 `perf pipe.connection` 和 `perf pipe.read_frame`
  - `data/files/jobs/<id>/` 下出现一个文件（P1 内容是 XPS 字节，P2 起才是真 PDF）
- 故意在 filter 内 `panic!()` 不能带塌 `PrintFilterPipelineSvc`（panic_guard 验证）
- ResourceGuard 的页数 / RSS 上限任一超限都能让当前 job 发 abort 帧而非崩

### 4.3 已知卡点 / 风险

- `windows-implement` 对 `IPrintPipelineFilter` 的派生需要确认：该接口的 metadata 是否已在 windows-rs 默认 crate 里。如果没有，需要 `windows-bindgen` 单独绑。
- INF 写错容易触发 Windows "未签名警告"或"驱动包已损坏"，没日志可看 → 先用 `pnputil /add-driver /test` 看错误码
- LocalService 账户权限受限，pipe ACL 错了 daemon 收不到连接（`acceptor.rs` 的默认 ACL 已涵盖 LocalService 写）
- Rust panic 跨 FFI 边界 = UB，**`panic_guard` 不能漏一个入口**
- WHQL 对 Rust DLL 的 HLK 兼容性需在 P4 验证（首例不多）

### 4.4 下一步入口

P1 完成后，**只换 `pdf::stub` 这一处**，把 PassthroughXpsWriter 换成 pdfium-rs writer，进入 P2。其他基础设施不动是 P1 设计的核心目的。

### 4.5 进度日志

```text
2026-05-02 | P1-A1 | 新建 crates/printdog-wire/{Cargo.toml,src/lib.rs}；frame.rs + ticket.rs 物理迁移到 wire crate；根 Cargo.toml 加 [workspace] + 引用 path = "crates/printdog-wire"；移除 src 下重复的 bitflags 依赖 | ✅
2026-05-02 | P1-A1 | src/sources/pipe/mod.rs 去掉 frame/ticket 子模块声明；acceptor.rs 改 use printdog_wire::frame::* / ticket::*；同步集成测试 import | ✅
2026-05-02 | —     | cargo build --workspace 通过；cargo fmt 干净；cargo build --release --workspace 干净 | ✅
2026-05-02 | —     | cargo test --workspace：printdog 24 + printdog_wire 18 = **42 passed**（与 P0 末态总数一致，零回归）| ✅
2026-05-02 | P1-A2 | driver/filter/Cargo.toml：cdylib，引用 windows 0.58 + windows-implement + printdog-wire；Win32 features 含 Foundation/Com/Xps/Graphics_Printing；非 Windows 用 cfg 隔离 | ✅
2026-05-02 | P1-A2 | driver/filter/src/lib.rs：DllMain / DllGetClassObject / DllCanUnloadNow + CLSID 常量 + ACTIVE_INSTANCE_COUNT；P1-B 阶段 ClassFactory 仍返 CLASS_E_CLASSNOTAVAILABLE（P1-C 接 IPrintPipelineFilter） | ✅
2026-05-02 | —     | 根 Cargo.toml workspace.members += driver/filter；default-members 排除 filter，让 daemon CI 在非 Windows 上仍可跑 | ✅
2026-05-02 | P1-A3 | driver/inf/PrintDog.inf：v4 Print 类驱动包（NTamd64.10.0...19041 平台），引用 printdog_filter.dll 和 manifest，含 P4 时换 cat 文件的预留 | ✅ |
2026-05-02 | P1-A4 | driver/inf/PrintDogManifest.xml：v4 manifest（DriverCategory + RenderFilter + Clsid 与 lib.rs 同步） | ✅ |
2026-05-02 | —     | cargo build -p printdog-filter 通过，产出 target/debug/printdog_filter.dll；cargo test -p printdog-filter 1 passed | ✅
2026-05-02 | —     | daemon 侧 cargo build / test 不受影响（24+18=42 passed） | ✅
2026-05-02 | P1-B2/B3/B4 | core/{error,panic_guard,resource_guard}.rs：FilterError → HRESULT；catch_unwind 包 FFI；ResourceGuard（page/image/RSS 三类硬上限）+ 8 单元测试 | ✅
2026-05-02 | P1-D1/D2 | ipc/{mod,pipe_client}.rs：从 wire 透传 FrameFlags/FrameLimits；同步 NamedPipe 客户端（含 ERROR_PIPE_BUSY 重试）+ 2 测试（含与 daemon reader 的 round-trip）| ✅
2026-05-02 | P1-D3 | pdf/{mod,stub}.rs：PdfWriter trait + PassthroughXpsWriter（P2 替换为 pdfium）| ✅
2026-05-02 | P1-C3 | ticket/parser.rs：quick-xml 解析 PrintTicket 最小字段；支持 Start + Empty 自闭合标签 + 4 单元测试 | ✅
2026-05-02 | P1-C2 | xps/reader.rs：XpsPassthroughReader 64 KiB 流式 + ResourceGuard 接入 + 2 单元测试 | ✅
2026-05-02 | —     | job_context.rs：用 windows-rs CoCreateGuid 生成 job_uuid（不引入 uuid crate）+ 1 测试 | ✅
2026-05-02 | P1-D4 | filter.rs：PrintDogFilter::run 串联 reader→stub writer→pipe；PrintDogFilter::abort；ticket_json 构造 + 2 单元测试 | ✅
2026-05-02 | P1-C1 | filter.rs 末尾 TODO 块：#[implement(IPrintPipelineFilter)] 的 COM trampoline 待 P1-E4 安装时确认 windows-rs 元数据再补；本 P1 业务逻辑全部从 Rust 单测可验证 | ⏳ |
2026-05-02 | —     | cargo test --workspace：daemon 24 + filter 20 + wire 18 = **62 passed**；fmt 干净；filter cdylib 仍编出 printdog_filter.dll | ✅
2026-05-02 | P1-E1 | scripts/v4_dev_install.ps1：admin 检测 + cargo build 触发 + inf2cat + 自签 cert + signtool 签 DLL/cat + bcdedit testsigning + pnputil + Add-Printer；幂等可重跑 | ✅
2026-05-02 | P1-E2 | scripts/v4_dev_uninstall.ps1：Remove-Printer + Remove-PrinterPort（仅在无引用时）+ pnputil enum/delete + 可选 cert/testsigning 清理 | ✅
2026-05-02 | P1-E3 | driver/README.md 同步：tree 加 job_context.rs 等真实模块；"已通过 cargo test 验证"清单 vs "需 Windows admin 验证"清单 | ✅
2026-05-02 | —     | PowerShell 脚本通过 [Parser]::ParseFile 语法检查 | ✅
2026-05-02 | —     | **P1 阶段（除 P1-E4 手测 + COM trampoline）完成** | ✅
2026-05-02 | P1-X1 | driver/filter/examples/mock_filter_client.rs：Rust 版 mock filter（替代 PowerShell mock 用于 Rust e2e）；filter Cargo.toml 加 rlib，让 example/integration test 能 link cdylib 的 Rust API | ✅
2026-05-02 | P1-X2 | sources/pipe/acceptor.rs 加 real_named_pipe_round_trip_persists_job：拉真 Named Pipe acceptor + std::fs 客户端 + DB 验证；多覆盖 first_pipe_instance / 默认 ACL / OpenOptions 真实路径。8 acceptor 测试全过 | ✅
2026-05-02 | P1-X3 | scripts/package-windows.ps1 把 driver/{printdog_filter.dll,inf/*,README} + scripts/v4_dev_{install,uninstall,mock_filter}.ps1 + V4 文档加入 dist；v4_dev_install.ps1 自动识别 dist vs repo 布局，dist 模式强制 SkipBuild | ✅
2026-05-02 | —     | 重新打包通过：target/dist/printdog-windows/ 含 driver/printdog_filter.dll + scripts/v4_dev_*.ps1 + 文档；可直接解压安装 | ✅
2026-05-02 | CLI doctor | 新增 `printdog driver doctor` 子命令（src/cli/{mod,doctor}.rs），7 项诊断 + 退出码语义；非 Windows 跳过 pnputil/Get-Printer/named-pipe；新增 7 个单元测试（25→32）| ✅
2026-05-02 | R5    | sources/pipe/acl.rs 构建显式 DACL（LocalSystem/LocalService/Admins/current user），acceptor 走 tokio 1.52 的 create_with_security_attributes_raw；新增 [pipe].relax_acl_for_dev（默认 false）做 opt-out；3 个单元测试（ACL 构建 / AceCount=4 / 同用户 round-trip）；32→35 | ✅
2026-05-02 | P1-Y1 | COM probe：windows-rs 0.58 的 Win32_Graphics_Printing 含 IPrintPipelineFilter / IPrintPipelinePropertyBag / IPrintPipelineProgressReport / IPrintReadStream / IPrintWriteStream / IInterFilterCommunicator / IPrintPipelineManagerControl。**不需要 windows-bindgen**。原 IInterfaceCommon 被命名为 IInterFilterCommunicator | ✅
2026-05-02 | P1-Y1 | driver/filter/src/com_filter.rs：#[implement(IPrintPipelineFilter)] PrintDogFilterCom + #[implement(IClassFactory)] PrintDogClassFactory；InitializeFilter / ShutdownOperation / StartOperation 三态实现；panic_guard 全包；ACTIVE_INSTANCE_COUNT 正确计数 | ✅
2026-05-02 | P1-Y1 | lib.rs DllGetClassObject 委托给 com_filter::dll_get_class_object；CLSID 和计数器外提到 lib_state 模块供 com_filter 共享 | ✅
2026-05-02 | P1-Y1 | StartOperation 内部 IPrintReadStream 提取仍 stub（VARIANT 解包要等真 spooler 调用观测，标 P1-Y2）；当前 stub 用空字节调 PrintDogFilter::run 验证端到端 daemon 落库链路 | ⏳ (P1-Y2 替换)
2026-05-02 | —     | cargo build --workspace 通过；cargo test --workspace **73 passed** (daemon 35 + filter 20 + wire 18)；fmt 干净 | ✅
2026-05-02 | P1-Y3 | core/tracing_init.rs：lazy + idempotent 双输出 subscriber（OutputDebugStringW + 日切 %ProgramData%\PrintDog\filter\filter-YYYY-MM-DD），从 com_filter 三处入口（dll_get_class_object / CreateInstance / run_filter_pipeline）触发；新增 tracing-subscriber + tracing-appender 依赖；filter 测试 20→22 | ✅
2026-05-02 | P1-Y2 | com_filter::run_filter_pipeline 用真 IPrintReadStream 替换空字节 stub：bag.GetProperty(PROP_INPUT_STREAM) → VARIANT → (&v).try_into::<IUnknown>() → cast::<IPrintReadStream>；ReadStreamAdapter 实现 std::io::Read（unsafe ReadBytes 4 参，含 pbendoffile 出参）；Cargo.toml 加 Win32_System_Variant feature；filter cdylib 编出 + workspace 75 passed (daemon 35 + filter 22 + wire 18) | ✅
2026-05-02 | —     | **P1 代码全部就绪：剩 P1-E4 真机手测**（COM trampoline + ACL + 日志 + 解包齐全） | ✅
2026-05-02 | CLI driver | src/cli/mod.rs 加 `printdog driver install/uninstall` 子命令（包装 scripts/v4_dev_*.ps1）；自动定位脚本路径（dist / repo 双布局）；pwsh 不可用回退 powershell；trailing_var_arg 透传 PowerShell 参数；2 个新解析单元测试 | ✅
2026-05-02 | —     | docs/P1_E4_MANUAL_TEST.md 完成：P1-E4 给 Codex 在真机跑的完整清单（系统先决/单测/驱动安装/打印端到端/mock filter/回归/卸载/失败排错/报告模板） | ✅
2026-05-02 | —     | docs/NEXT_SESSION_HANDOFF.md §5 更新：反映 P0/P1 完成状态、关键产出清单、P1-E4 手测交接位置 | ✅
```

---

## 5. P2 — PDF 转换核心

**目标**：filter 输出真 PDF，覆盖：

- 文字（含 CJK 子集嵌入）
- 矢量图形 + 半透明
- JPEG / PNG passthrough（不重新解码编码）
- 单页 / 多页

### 5.1 工作分解

| # | 项 | 语言 / 类型 |
|---|---|---|
| P2-1 | 选 PDF backend：优先 `pdfium-render`（Rust 绑定 pdfium，BSD/Apache），备选自研 minimal PDF writer。**不用** mupdf-rs（AGPL）| Rust 决策 |
| P2-2 | 把 `pdf::PdfWriter` trait 加 `PdfiumWriter` 实现，替换 P1 的 `PassthroughXpsWriter` | Rust |
| P2-3 | XpsOMPage → pdfium page 元素映射（文字、矢量、图像）；用 Rust iterator 流式 | Rust |
| P2-4 | 字体子集嵌入（先 TrueType + OpenType，CJK 优先）；用 `ttf-parser` + pdfium 字体 API | Rust |
| P2-5 | JPEG passthrough：识别 DCT 流，原样写入 `DCTDecode` 滤镜，不 decode | Rust |
| P2-6 | PNG passthrough（FlateDecode）| Rust |
| P2-7 | 半透明组（Transparency Group / SMask）映射 | Rust |
| P2-8 | PrintTicket 应用：纸张尺寸、方向、份数 → PDF 元数据 | Rust |
| P2-9 | 流式写：每页结束立即 flush 到 IpcChannel；PDF xref 末尾补 | Rust |
| P2-10 | 灌一组测试文档（Word / Excel / PowerPoint / Chrome / AutoCAD 简图）| PowerShell 自动化 |
| P2-11 | 性能基准 vs PDFCreator + 现 IPP 路径 | PowerShell + CSV |

### 5.2 完成定义

- 测试文档集 100% 输出 PDF 可用 Adobe Reader / Foxit / pdfium 打开无报错
- 文字可搜索、可复制（CJK 不乱码）
- JPEG passthrough 验证：含 5 MB JPEG 的网页打印后 PDF ≤ 6 MB（不该膨胀到 30 MB）
- 半透明红章压在文字上视觉正确
- 性能基准结果：相同文档集 v4 路径耗时 ≤ PDFCreator 的 50%（目标，最低不能慢于 PDFCreator）
- 内存：单文档 5000 页 PDF，filter RSS 不超 512 MB

### 5.3 进度日志

> 格式：`YYYY-MM-DD | 项 | 简述 | 状态` 状态：✅ 完成 / ⏳ 进行中 / ⛔ 阻塞 / 🔁 复跑

```text
2026-05-02 | P2-1 | driver/filter/Cargo.toml 加 pdfium-render 0.8（默认动态绑定，crate 无 bind-static feature）；新增 pdf::pdfium::PdfiumWriter 骨架（每页一张空白 A4，end() 时 save_to_bytes 后按 64 KiB 分块流到 sink）；重构 PdfWriter trait 改为 &mut dyn Write 入参（PipeClient impl Write；stub/pdfium 都不再持有 pipe）；新增 pdfium_writer_produces_openable_pdf 单元测试（pdfium.dll 缺失时 SKIP）；filter 测试 22→23，cdylib release size +2 KiB | ✅
2026-05-07 | P1-E4 | Windows 真机手测全绿（target/p1e4-report-2026-05-06/P1_E4_TEST_REPORT.md）：环境/单测/v4 安装/Notepad→filter→daemon→job 落库/PowerShell+Rust mock filter/abort 帧/30 并发 burst/scripts\e2e.ps1 全量回归/v4 卸载与残留核验全部通过；perf pipe.connection 4ms；burst 30/30 completed；e2e 30 秒；测试基线 78 passed (daemon 37 + filter 23 + wire 18) | ✅
2026-05-07 | P2-2A | driver/filter/src/pdf/mod.rs 加 PdfBackend 枚举（Auto/Pdfium/Stub）+ PRINTDOG_FILTER_PDF_BACKEND 解析（auto/pdfium/stub/passthrough，未知值→Auto+warn）+ resolve_writer 工厂（Auto 失败 fallback Stub，Pdfium 严格）；3 个单元测试（known/unknown/default）| ✅
2026-05-07 | P2-2B | filter.rs 重构 PrintDogFilter::run：buffer XPS → resolve_writer(self.backend) → render_pdf 到 Vec<u8>（writer.begin/write_page/end）→ pipe write_header(pdf_len = vec.len()) → ticket → 64 KiB chunk → trailer。废弃 P1 的"边读边 stream_into 误把 chunk 当 page"路径（pdfium 会变成"每 64 KiB 一张空白页"）；保留 PrintDogFilter::with_backend(...) 测试入口；render_pdf_with_stub_writes_xps_payload_unchanged 单测验证 stub 通路；filter 测试 23→27，daemon 35→37（ipp ttl 修复回填），workspace 共 82 passed | ✅
2026-05-07 | P2-2C | scripts/fetch_pdfium.ps1：从 bblanchon/pdfium-binaries GitHub Release 拉 pdfium-win-x64.tgz / pdfium-windows-x64.tgz；默认固定 chromium/7543（与 pdfium-render 0.8.37 默认绑定面一致）；可 -ReleaseTag latest / -Sha256 校验 / -Force 覆盖；用 Win10 内置 tar 解压；输出 target/<config>/pdfium.dll 并打印 SHA256 供后续 -Sha256 钉版本 | ✅
2026-05-07 | P2-2D | driver/inf/PrintDog.inf [PrintDog.CopyFiles] + [SourceDisksFiles] 加 pdfium.dll（与 printdog_filter.dll 同 dest dir 66000）；scripts/package-windows.ps1：target\<config>\pdfium.dll 存在则进 dist/driver/pdfium.dll 并打印 SHA256，缺失给 actionable warning（指向 fetch_pdfium.ps1）；同时把 fetch_pdfium.ps1 加进 dist/scripts/ | ✅
2026-05-07 | P2-2E | scripts/v4_dev_install.ps1：staging 阶段强制要求 pdfium.dll 存在（否则给可执行的 fetch 提示并 throw，因为 INF 已声明 pdfium.dll，不带会让 pnputil 拒绝整个驱动包）；dist 与 repo 两种 layout 共用同一查找逻辑（driver\pdfium.dll → target\<config>\pdfium.dll） | ✅
2026-05-07 | — | cargo fmt --all -- --check 干净；cargo test --workspace **82 passed** (daemon 37 + filter 27 + wire 18)；scripts 通过 [Parser]::ParseFile 语法检查 | ✅
2026-05-07 | — | **P2-2 阶段完成（不含真机 pdfium 渲染验证；需要在装了 pdfium.dll 的 Windows 上跑 Notepad → PrintDog V4 → 打开生成的 PDF 看是否合法 1 页 A4）** | ⏳ (P2-2-real-machine-verify)
2026-05-07 | P2-2-V | scripts/p2_2_verify.ps1：一键真机验证（仿 P1-E4 体例）；§0 prereq / §1 fmt+test / §2 fetch_pdfium+build / §3 v4_dev_install / §4 daemon spawn / §5 stub mock / §6 pdfium mock / §7 -RunNotepad 真机引导 / §8 cleanup；落 target/p2_2-report-YYYY-MM-DD/ + Markdown 汇总表；admin/pdfium 缺失自动 SKIP 不阻塞；$script:Summary 用 ArrayList，$() 子表达式 兼容 PS5+ | ✅
2026-05-07 | P2-3-A | xps/page_count.rs：用 zip crate 扫 OPC 中央目录，匹配 Documents/<n>/Pages/<m>.fpage（拒 decoy 路径）；count_pages 失败返 None，调用方 fallback=1；附 5 个单测（1/3 页 + 损坏 ZIP + 空 ZIP + decoy 拒计）。pdf::PdfWriter 加 render_pages(&self, sink, xps_bytes, page_count) 默认方法（保持 stub 单调用语义），PdfiumWriter 覆盖按 page_count 迭代 write_page；filter.rs::render_pdf 改调 render_pages 并探测页数。新增 trait 默认行为单测；filter 28→33；workspace 88 passed | ✅
2026-05-07 | P2-D1 | src/cli/doctor.rs 加两个新检查：(8) check_pdfium_dll 复用 filter_dll_candidates 同时新增 %WINDIR%\System32\spool\drivers\x64\3 安装路径；(9) check_testsigning 跑 bcdedit /enum {current}，UTF-16LE BOM 解码 + 行扫描；非 admin 时 bcdedit 退出非 0 → 降级为 Skipped 不误报；总检查 7→9 项；附 4 个新单测（utf16/yes/no/missing）；daemon 37→41；workspace 88→**92 passed** | ✅
2026-05-07 | P2-3-B-1 | xps/glyphs.rs：FixedPage XML 解析（quick-xml），抽 Width/Height + 每个 <Glyphs> 的 OriginX/OriginY/UnicodeString/FontRenderingEmSize/Fill；空 UnicodeString 跳过；px→pt 转换；5 单测覆盖单/多 run + 空 + 损坏 + 单位换算 | ✅
2026-05-07 | P2-3-B-1 | xps/page_extract.rs：从 OPC ZIP 抽 0-based index 的 fpage XML；按 (doc_id, page_id) 数值排序避免 lexicographic "10" 排在 "2" 前的 bug；5 单测覆盖第一/最后页 + out-of-range + 路径解析（含 case-insensitive 和 decoy 拒绝）+ 双位数排序 | ✅
2026-05-07 | P2-3-B-2 | pdf/pdfium.rs 重写：render_pages 现在做完整管线 = 取每页 fpage XML → 解析 glyph_runs → create_text_object(x, y, text, helvetica, font_size) + 可选 set_fill_color；XPS px→PDF pt + Y 翻转（XPS top-left → PDF bottom-left）；fill 解析支持 #RRGGBB / #AARRGGBB；解析失败的页降级为空白 A4；新增 1 单测覆盖 fill parser + 1 真 pdfium 渲染测试（pdfium.dll 缺失时 SKIP）；filter 33→44；workspace 92→**103 passed** | ✅
2026-05-07 | P2-3-E | xps/transform.rs：新增 Affine 2D 仿射矩阵（compose / apply / approx_uniform_scale）+ parse_matrix("m11,m12,m21,m22,dx,dy") + Default = identity；5 单元测试 | ✅
2026-05-07 | P2-3-E | xps/glyphs.rs 重构：解析时维护 CTM 栈，<Canvas RenderTransform=…> 内联属性 + 嵌套 <Canvas.RenderTransform>/<MatrixTransform> 都支持；<Glyphs OriginX/Y> 在发出 GlyphRun 前已用栈顶 CTM 折叠到页面坐标；新增 GlyphRun.font_uri / indices（原始保留）/ ctm_scale；新增 ImageRef + FixedPage.images（解析 <Path><Path.Fill><ImageBrush ImageSource=…>，从 Path Data="M x,y H .. V .. Z" 或 ImageBrush Viewport 拿矩形，再通过 Path 自身 + 父 CTM 算 axis-aligned bounding box）；6 个新单测（嵌套 transform 组合、Canvas.RenderTransform 子元素、Indices 原样、image brush、image+CTM、Path Data 解析正/相对坐标）| ✅
2026-05-07 | P2-3-C | xps/fonts.rs：resolve_font(xps_bytes, font_uri) → Vec<u8>，支持 .ttf/.otf passthrough 与 .odttf 反混淆（按 XPS §10.1.2：从 part 文件名抽 32 个 hex GUID → 16 字节按字节序逆置成 16 字节 key → 前 32 字节 XOR）；GUID 提取去掉 {} 与 -；8 个单测（含 round-trip + 大小写不敏感 + 缺失 part + 非 ZIP 输入） | ✅
2026-05-07 | P2-3-D | xps/images.rs：resolve_image(xps_bytes, image_uri) → ResolvedImage{bytes, format}，magic byte 嗅探（FFD8FF→Jpeg、PNG sig→Png）+ 扩展名兜底；6 个单测 | ✅
2026-05-07 | P2-3-* | xps/opc.rs：抽出共用 read_archive_entry（先按字面 path 匹配再做 case-insensitive 兜底；fonts.rs 与 images.rs 共用，避开 ZipArchive::by_name + by_index 双 mut 借用冲突）| ✅
2026-05-07 | P2-3-C/D | pdf/pdfium.rs：四趟 render_pages = ① 解析所有 FixedPage XML ② 创建 doc，预加载所有 unique FontUri（doc.fonts_mut().load_true_type_from_bytes(bytes, /*is_cid=*/true)，失败仅 warn 回退 helvetica） ③ 逐页放置 glyph_runs（按 cache 选 token，应用 ctm_scale）④ 逐页放置 images（JPEG 走 PdfPageImageObject::new_from_jpeg_reader 真 passthrough；PNG/Other 走 image::load_from_memory + new(doc, &dyn_image) 单次 decode）| ✅
2026-05-07 | P2-3-C/D | driver/filter/Cargo.toml 加 image = "0.25"（PNG only，default-features off）—— pdfium-render 内部用了 image_025 但未 re-export，PNG 路径需要直接 dep | ✅
2026-05-07 | — | cargo fmt --all 干净；cargo build --release -p printdog-filter 通过；cargo test --workspace = **133 passed** (daemon 41 + filter 74 + wire 18) ←30 个新增覆盖 transform/glyphs CTM/fonts ODTTF/images magic | ✅
2026-05-07 | — | **P2-3-C/D/E 代码完成；剩 P2-3-* 真机验证（CJK 文本可搜索复制 / JPEG 图像不膨胀 / 复杂 RenderTransform 文档版面正确）** | ⏳
2026-05-07 | P2-3-real-1 | 真机首测部分通过：Latin 链路 ok；CJK / JPEG / WPS 复杂版面均失败，FontUri / image URI 都报 "did not resolve in package"；报告 target/p2_3-report-2026-05-07/P2_3_TEST_REPORT.md | ⏳
2026-05-07 | P2-3-diag | xps/opc.rs 加 loose_eq_key（去花括号 + percent-decode + lowercase），read_archive_entry 末尾追加 last-chance pass，处理真实 XPS 中 part 名带 {} 而 URI 不带（或反过来）的情况；新增 list_entries_containing 工具 + 3 单测 | ✅
2026-05-07 | P2-3-diag | pdfium.rs preload_fonts/place_images_on_page 在解析失败时调用 list_entries_containing 把 archive 里实际的 Resources/Fonts/ 与 Resources/Images/ 路径前 20 条打到 warn 日志，让真机日志直接给出排错线索 | ✅
2026-05-07 | P2-3-diag | filter.rs 加 maybe_dump_xps：环境变量 PRINTDOG_FILTER_DUMP_XPS_DIR 设置后，每个 job 把整包 XPS 落到 <dir>/xps-<job_uuid>.xps；失败仅 warn 不阻断；附 1 个单测 | ✅
2026-05-07 | — | docs/P2_3_MANUAL_TEST.md §4 加 dump 环境变量使用说明；§6.3/§7.3 加新诊断日志走查；测试基线由 133 → 142 (daemon 41 + filter 83 + wire 18) | ✅
2026-05-07 | — | cargo fmt clean；cargo test --workspace 142 passed | ✅
2026-05-07 | P2-3-real-2 | 真机第二轮（v2 报告 target/p2_3-report-2026-05-07-v2/P2_3_TEST_REPORT.md）：release 驱动重装成功，PRINTDOG_FILTER_DUMP_XPS_DIR 落实；Notepad CJK + WPS docx 抓到 OPC entries near unresolved URI ... entries=[...] 行并落 xps-<uuid>.xps；从 dump 看清了 fonts/images/fpage 在真实包里的形态 = `Documents/<doc>/...<part>/[N].piece` + `[N].last.piece`（OPC interleaved parts）。修复目标随之收敛到 piecewise OPC 重组 | ⏳
2026-05-07 | P2-3-F | xps/opc.rs 加 piecewise OPC part 重组：parse_piece_segment / logical_part_name / read_pieces，在 read_archive_entry 末尾追加 piecewise fallback；run 校验严格（连续 0..K，且仅最高 index 是 last.piece，否则返 None 不静默拼半截）。fonts/images 通过共用 read_archive_entry 自动获益 | ✅
2026-05-07 | P2-3-F | xps/page_count.rs 用 logical_part_name 去重：分片同一页只计 1（含 piecewise/whole 混合场景）| ✅
2026-05-07 | P2-3-F | xps/page_extract.rs 改用 BTreeMap<(doc, page), logical_path> 去重 + 走 read_archive_entry 抽字节 → String，单文件与分片两种存储统一通路 | ✅
2026-05-07 | P2-3-F | 新增 11 个 piecewise 单测：opc 6（包括乱序 / 三分片 / 相对 URI / 缺 last 时 None / literal vs piece 共存）+ page_count 2 + page_extract 2 + fonts 1（ODTTF 跨 piece 反混淆）+ images 1（JPEG 跨 piece 拼回 magic-byte 仍识别）| ✅
2026-05-07 | — | cargo test --workspace 通过（filter 83 → 96，含上述 13 条）；cargo build --release -p printdog-filter 干净 | ✅
2026-05-07 | P2-3-real-3 | 真机第三轮（v3 报告 target/p2_3-report-2026-05-07-v3/P2_3_RERUN_REPORT.md）：Chrome JPEG 554B 空白 → 495,804B / image_count=1 / 非空渲染；WPS docx 5300B 乱码无图 → 445,764B / 2 页 / image_count=2 / 中文文本可读；两单 diag 都不再出 FontUri / image URI / OPC entries 警告。**P2-3 真机验收全绿** | ✅
2026-05-07 | — | **P2-3 阶段全部完成**（代码 + 真机三轮均通过；阻塞 P3 的渲染缺陷已清零） | ✅
```

---

## 6. P3 — 自用 dogfood 打磨（个人使用主线收尾）

> **范围调整 2026-05-07**：本项目个人使用，不公开分发。
> 删去原 P3-1（WiX MSI）+ P3-4（"卸载干净到企业部署级别"）等公开分发用的工作；
> 保留把"自己机器长期可用"打磨到舒服的部分。

### 6.1 工作分解

| # | 项 | 类型 | 状态 |
|---|---|---|---|
| P3-2 | CLI `printdog driver install/uninstall/status`（包装脚本）| 改 | ✅ 已完成（2026-05-02） |
| P3-3 | 用 Windows Task Scheduler 把 daemon 注册成开机自启 | 改 | ✅ 完成（2026-05-16，含 BootTrigger 真机重启验证：boot+22s 自起，无登录会话 /health=ok） |
| P3-5 | 健康检查 `printdog driver doctor` | 新增 | ✅ 已完成（10 项） |
| P3-6 | 完整 e2e 用例（v4 路径全功能）跟现有 e2e.ps1 整合 | 改 | ✅ 完成（2026-05-19，scripts/v4_full_e2e.ps1 -SkipSanity -SkipInstall：§0-§6 全绿，§6 新 job `job_c120156057af4ea8969cc90843bb1c89` status=completed） |
| P3-7 | 个人 dogfood：装在自己主力机用 1–2 周，记录碰到的真实问题 | 测试 | ⏳ 待办 |
| P3-8 | 给自己用的 troubleshooting 备忘（卡住时怎么排错）| 新增 | ✅ 完成（2026-05-16，docs/V4_TROUBLESHOOTING.md，11 节） |
| P3-9 | PrintTicket 真值提取（filter 现在用 default()，影响纸张/份数/方向） | 改 | ✅ paper + orientation 真机绿；copies = v4 by-design deferred（详见 §5.3 2026-05-08 进度） |

### 6.2 完成定义（个人使用版）

- 自己主力机器上：
  - 开机后 daemon 自动起，状态可通过 `printdog driver doctor` 一行确认
  - 任意应用打到 PrintDog V4，PDF 正确落到 `data\files\jobs\<id>\` 且可在 Adobe Reader 打开
  - PrintTicket 选的纸张 / 份数 / 方向能传到 PDF（不再永远 A4）
- dogfood 1–2 周内：
  - 没出现 daemon / filter 崩溃
  - 没出现 testsigning 模式被 Windows 安全更新冲掉的情况
  - 自己用得不烦

### 6.3 进度日志

```text
2026-05-07 | P3-9 | xps/print_ticket.rs：从 XPS 包按 OPC rels 链抽 job-level PrintTicket XML（_rels/.rels → FixedDocSeq 同级 rels → printticket Target 解析）；支持绝对/相对 Target、UTF-8 BOM 剥离、Type 后缀大小写不敏感匹配；11 个单测覆盖路径解析与缺 PT 时返回 None | ✅
2026-05-07 | P3-9 | filter.rs::PrintDogFilter::run 接入 enrich_ticket_from_xps：buffer XPS 后调用 extract_print_ticket_xml + ticket::parse_minimal，仅填补 caller-supplied ticket 为 None 的字段（防止 COM 侧未来真传 ticket 时被 XPS 覆盖）；新增 3 个单测覆盖填空 / 不覆盖 / 无 PT noop | ✅
2026-05-07 | P3-9 | PdfWriter trait::render_pages 加 ticket: &ParsedPrintTicket 参数；PdfiumWriter 用 ticket_paper_size_pts(mm→pt) 在 fpage 没有 Width/Height 时回落到 ticket 选定纸张，再 fallback A4；新增 3 个单测（mm→pt 转换 / 缺/零边返 None / 真 pdfium 渲染 dimensionless 页面用 ticket Letter 尺寸 612x792 pt） | ✅
2026-05-07 | P3-9 | daemon 侧 ticket 持久化：PendingJobUpload + UploadMetadata 加 ticket_paper_size_mm / ticket_orientation / ticket_copies / ticket_color_mode / ticket_duplex 五个 Optional 字段（None 不写，向后兼容 IPP 无 ticket 路径）；sources/pipe/acceptor.rs 解析 PrintTicket 后填到 upload；落 metadata.json；新增 2 个 acceptor 单测（含 ticket → metadata 字段命中 / 无 ticket → 字段缺省不出现） | ✅
2026-05-07 | — | cargo fmt --all clean；cargo test --workspace = **174 passed** (daemon 43 + filter 113 + wire 18)；cargo build --release -p printdog-filter / printdog 通过 | ✅
2026-05-07 | — | docs/P2_3_MANUAL_TEST.md §13 P3-9 验收清单完成（3 个用例：Letter 纸张 / 横向 / 多份；以 metadata.json 为核心证据，filter 日志 ticket prepared 为辅；§11 报告模板补 §13 段） | ✅
2026-05-07 | — | **P3-9 代码完成**；剩真机验收（按 docs/P2_3_MANUAL_TEST.md §13 跑 3 个用例） | ⏳
2026-05-07 | P3-9-real-1 | 真机验收第一轮（v1 报告 target/p3_9-report-2026-05-07/P3_9_TEST_REPORT.md）：Landscape 通过；Letter / 3 copies 失败。证据看下来不是 daemon 持久化漏，而是上游链路问题：(1) Letter 失败 = 真实 spooler PrintTicket 把纸张尺寸放在 `<Feature PageMediaSize><Option><ScoredProperty MediaSizeWidth><Value>...` 而非 `<ParameterInit PageMediaSizeMediaSizeWidth>`，旧 parser 漏读；(2) copies 失败 = 13_copies_print_config.json 显示 PrintCapabilities 里 `psk:JobCopiesAllDocuments / psf:MaxValue = 1`，spooler 把 copies 限死成 1，因为 PDC 没声明这个 ParameterDef | ⏳
2026-05-08 | P3-9-fix-1 | ticket/parser.rs 接受真实 spooler 形态：新增 `current_scored_property` 状态机 + `apply_scored_property`，`<Feature PageMediaSize><Option><ScoredProperty MediaSizeWidth/MediaSizeHeight><Value>X` 直接喂到 paper_*_mm；新增 3 个单测覆盖（real-shape Letter / 混合 ScoredProperty + ParameterInit / 非 PageMediaSize 下的 ScoredProperty 不污染）；filter 113→116 | ✅
2026-05-08 | P3-9-fix-2 | driver/inf/PrintDog-PDC.xml 加 `<psf:ParameterDef name="psk:JobCopiesAllDocuments">` MinValue=1 / MaxValue=999 / DefaultValue=1，让 spooler 知道驱动接受多份；修 13_copies_print_config 里 MaxValue=1 的根因 | ✅
2026-05-08 | — | cargo fmt --all clean；cargo test --workspace **177 passed** (daemon 43 + filter 116 + wire 18)；cargo build --release -p printdog-filter 通过 | ✅
2026-05-08 | P3-9-real-2 | 真机验收第二轮（v2 报告 target/p3_9-report-2026-05-08-v2/P3_9_TEST_REPORT.md）：Letter ✅ / Landscape ✅ / 3 copies ❌。证据 `13_copies_print_config.json` 显示 spooler 加载了我们的 ParameterDef 但**静默覆盖**了 MaxValue (我 999 → 出 1) / DisplayName / Mandatory，并自己注入了 Multiple=1。这是 v4 by-design：JobCopiesAllDocuments 是 spooler-managed parameter，PDC ParameterDef 不是合法 override 通道，正路是 JSConstraints (JavaScript)，超出个人使用范围 | ⏳
2026-05-08 | P3-9-revert | driver/inf/PrintDog-PDC.xml 移除被 spooler 忽略的 ParameterDef，留注释解释为何不再尝试 + 指向 JSConstraints 是未来正路（如果以后真要驱动侧多份）；不影响 paper/orientation 通路；workspace 仍 177 passed | ✅
2026-05-08 | — | **P3-9 收尾**：paper + orientation 真机已通；copies 按 v4 by-design 标 deferred（实际使用走 spooler re-queue 自动多份，每个作业 copies=1，不影响日常打印体验） | ✅
2026-05-15 | P3-3 | scripts/v4_dev_install.ps1 末尾追加 daemon staging + scheduled task 段：定位 printdog.exe（dist sibling / target\release）→ stage 到 $InstallDir（默认 C:\printdog，与 legacy install.ps1 同位）→ 写 v4-friendly printdog.toml（pipe.enabled=true / ipp.enabled=false / require_auth=false / server.host=127.0.0.1；仅当不存在或 -ForceConfig）→ 写 run-printdog.ps1 runner → schtasks /Create /XML 注册 SYSTEM BootTrigger 任务（任务名 "PrintDog"，与 legacy 同名以便干净替换）→ /Run 后 30s 等 /health。新参数 -InstallDir / -DaemonTaskName / -SkipDaemonAutoStart / -ForceConfig；helper 函数从 packaging\windows\install.ps1 inline 拷过来不抽共享 | ✅
2026-05-15 | P3-3 | scripts/v4_dev_uninstall.ps1：在 Printer 卸载前插 §0 daemon task 停 + 删（schtasks /End + /Delete /F + Unregister-ScheduledTask 兜底 + kill 残留 printdog.exe）；新增 -PurgeInstallDir 删 printdog.exe / run-printdog.ps1 / printdog-task.xml（保留 data/files/printdog.toml） | ✅
2026-05-15 | P3-3 | src/cli/doctor.rs check #10 check_daemon_scheduled_task()：Windows-only schtasks /Query /TN PrintDog /FO LIST /V → parse_schtasks_query_list 抽 Status/Task To Run/Last Run/Last Result → evaluate_daemon_task（Ready/Running/Queued=Ok；Disabled/其他=Fail；Task To Run 不含 printdog.exe/run-printdog.ps1=Fail）；复用 decode_bcdedit_output 兼容 UTF-16 LE 输出；render 总数 9→10；新增 3 个单测（ready / disabled / unknown task-to-run）；workspace 177 → **180 passed** (daemon 43→46) | ✅
2026-05-15 | — | cargo fmt --all -- --check 干净；cargo test --workspace 180 passed；cargo build --release -p printdog / printdog-filter 通过；scripts/v4_dev_install.ps1 + v4_dev_uninstall.ps1 [Parser]::ParseFile 通过 | ✅
2026-05-15 | — | **P3-3 代码完成**；剩真机重启验证（按 §12 步骤 3-6：卸载 → 装 → doctor 10 项 OK → 重启 → 不登录直 health → Notepad 打印 → printdog jobs 查落库） | ⏳
2026-05-15 | P3-3-real-preflight | 按 §12(a) 在 Codex 会话预跑一遍：当前终端 **非管理员**，`scripts\v4_dev_uninstall.ps1 -PurgeInstallDir` 入口即报“must run elevated”；`cargo build --release -p printdog -p printdog-filter` 通过；`scripts\fetch_pdfium.ps1` 确认 `target\release\pdfium.dll` 已就位；`target\release\printdog.exe driver doctor` = **5 OK / 4 FAIL / 1 SKIP**（daemon 未启动、pipe 未创建、scheduled task 未注册）；`C:\printdog` 现存 **2026-04-30** 旧安装，`C:\printdog\printdog.exe` 还**不支持** `driver` 子命令，说明 P3-3 真机安装步骤尚未真正跑过 | ⏳
2026-05-16 | P3-3-fix | scripts/v4_dev_install.ps1：`Find-Tool` 不再强依赖 x64 host tool（Inf2Cat x86-only 也可用）；`pnputil` Published INF 解析改为 locale-agnostic（按 `oemNN.inf` / `printdog.inf` 值识别，不再依赖中英文标签）；新增 `Test-V4FriendlyDaemonConfig`，若现存 `C:\printdog\printdog.toml` 不满足 `[server].host=127.0.0.1` / `[ipp].enabled=false` / `[pipe].enabled=true` / `[security].require_auth=false`，安装脚本直接 fail 并要求 `-ForceConfig`，不再“警告后假成功” | ✅
2026-05-16 | P3-3-fix | scripts/v4_dev_uninstall.ps1：`pnputil /enum-drivers` 解析改为 locale-agnostic，且在 `Set-StrictMode` 下固定初始化 `Published/Original/Provider` 键，避免中文系统上 `PropertyNotFoundStrict` | ✅
2026-05-16 | P3-3-fix | src/config.rs + src/cli/doctor.rs：`ClientConfig.api_url` 默认值改空串，由 normalize 阶段按 `[server]` 推导，修复已安装最小配置缺 `[client]` 时 CLI 误连 `127.0.0.1:8642`；doctor 增加 DriverStore `FileRepository/printdog.inf_*` 下的 `printdog_filter.dll` / `pdfium.dll` 搜索；普通用户连 SYSTEM daemon 的 strict-ACL pipe 返回 `ERROR_ACCESS_DENIED(5)` 时改判 `OK`；scheduled task check：非管理员 `Access denied` 改 `SKIP`，管理员态通过 PowerShell UTF-8 包装 + 中文字段 alias（模式 / 要运行的任务 / 上次运行时间 / 上次结果 / 计划任务状态）后可拿到 10/10 | ✅
2026-05-16 | P3-3-real-1 | 真机管理员链路实跑：`v4_dev_uninstall.ps1 -PurgeInstallDir` ✅ → `v4_dev_install.ps1 -SkipBuild -ForceConfig` ✅；`C:\printdog\printdog.exe driver doctor` 普通用户态 = **8 OK / 0 FAIL / 2 SKIP**（testsigning + scheduled task 需 admin）；管理员态 = **10 OK / 0 FAIL**；随后用 Notepad `/p` 做真实打印 smoke，`C:\printdog\printdog.exe --config C:\printdog\printdog.toml jobs --limit 5` 看到新 job `job_cb1f927ec0f7460da50dd0e87e7c1b6d`（`2026-05-15T16:32:52Z`，completed，PDF 45,392 B）；默认打印机已恢复回“导出为WPS PDF” | ✅
2026-05-16 | P3-3-real-2 | **BootTrigger 真机重启验证通过**：OS boot=2026-05-16 00:36:33，`C:\printdog\printdog.exe` 启动时间=00:36:55（boot+22s）；重启后**不登录任何会话**直查 `http://127.0.0.1:631/health` 返回 `status=ok`；登录后再跑 `driver doctor` = **10 OK / 0 FAIL**，scheduled task Status=Running，last_run=00:36:48。**P3-3 全部完成** | ✅
2026-05-16 | P3-6 | scripts/v4_full_e2e.ps1：admin-only 真机 e2e（§0 prereq / §1 sanity / §2 v4_dev_install / §3 driver doctor / §4 baseline jobs / §5 .NET PrintDocument 直打 PrintDog V4 / §6 轮询 /jobs 等新 job 进 completed / §7 可选 v4_dev_uninstall -PurgeInstallDir / §8 报告归档 target/p3_6-report-YYYY-MM-DD/）；用 .NET PrintDocument（不动默认打印机）触发 spooler→PrintFilterPipelineSvc→真 filter DLL→pipe→daemon 全链路；marker 字符串落到 PDF 内便于事后反查；体例与 p1e4/p2_2_verify 一致；通过 [Parser]::ParseFile 语法检查。scripts/e2e.ps1 v4 段加注释指向 v4_full_e2e.ps1（admin 风险大，主流程默认不调） | ✅ |
2026-05-16 | — | **P3-6 代码完成**；剩真机首跑（管理员 PowerShell 跑 scripts\v4_full_e2e.ps1，期望 §3 doctor 10 OK + §6 新 job completed） | ⏳
2026-05-16 | P3-8 | docs/V4_TROUBLESHOOTING.md：11 节自用 cheatsheet — driver doctor 10 项判读表 / 链路图 / v4-friendly 配置 invariant / testsigning 修复 / filter 日志位置 + XPS dump + PDF backend 切换 env / scheduled task 排查 / pipe ACL 错误码表 / 打印卡住按链路逐节排 / PDF 内容不对（含历史 piecewise + ticket parser bug 记忆）/ 一键复位 4 档破坏性 / 常用命令速查 | ✅
2026-05-19 | P3-6-real-1 | **P3-6 真机首跑闭环**。scripts/v4_full_e2e.ps1 加 §0.5 purge stale queue（Remove-PrintJob → fallback spooler bounce + 清 %WINDIR%\System32\spool\PRINTERS\*）+ -KeepStaleQueue 开关，应对 v4 filter 没写 IPrintWriteStream 导致的 Error,Retained 残留 spool 卡 Position 1（第一次跑踩到的坑：filter 日志只到 ClassFactory::CreateInstance，新 job 永远轮不到）。docs/V4_TROUBLESHOOTING.md 加 §9.5 fingerprint + 修 §5/§11 filter.YYYY-MM-DD 文件名（点不是横杠）。真机验证（admin PowerShell -SkipSanity -SkipInstall）：§0.5 OK (before_count=0 队列自然空)、§3 doctor 10/0/0、§4 baseline 14 jobs、§5 .NET PrintPage fired、§6 verify OK id=job_c120156057af4ea8969cc90843bb1c89 status=completed attempts=1 (created→completed=2ms)，target/p3_6-report-2026-05-19/。后续根因修复：driver/filter/src/com_filter.rs::run_filter_pipeline 增加 RequestWriter + 写空 IPrintWriteStream + Close，从根本上让 spooler 不再 Retain spool（§0.5 在那之前作 safety net 留着） | ✅
2026-05-20 | P3-6-real-2 | **filter 写 IPrintWriteStream（Output 端口根因修复）**。driver/filter/src/com_filter.rs：新增 request_output_write_stream 辅助（镜像 request_input_read_stream，调 IInterFilterCommunicator::RequestWriter + cast 到 IPrintWriteStream）；run_filter_pipeline 在 filter.run 成功后请求 Output 端口并 Close（空输出文档——daemon 侧已消费，spooler 只要求 Output 端口被取走并 Close）。这从根因消除 P3-6-real-1 踩的 Error,Retained 残留 spool（pipelineconfig.xml 的 Output IPrintWriteStream 端口此前一直没被 honor）。顺手修 src/cli/doctor.rs:649 一处 8c57cc5 带进来的 rustfmt 违规。验证：cargo build -p printdog-filter OK、cargo test --workspace 181 passed、cargo fmt --check OK。真机验证待 §0.5 应每次 before_count=0（无需 spooler bounce） | ✅
```

---

## 7. ~~P4 — 签名与 WHQL~~ — **deferred**

**2026-05-07 决策**：本项目个人使用，永久不走公开分发；EV 证书 + WHQL + Hardware Dev Center
注册整段不做。dev 路线（自签 cert + testsigning + `v4_dev_install.ps1`）就是默认装机方式，
永久免费。

如果未来改主意要公开分发，重启 P4 时需要：

1. 申请 EV 代码签名证书（详见 §10 风险登记表 R1 旧条目；¥4k+/年 + 2-6 周流程）
2. 注册 Microsoft Hardware Dev Center 账号
3. CI 配 signtool / Cloud HSM
4. INF + cab 提交 → HLK 测试 → WHQL 签名落地
5. 用 WHQL 签后的驱动包打 MSI

代码层无需改动——`scripts/v4_dev_install.ps1` 的 signtool 调用换成 EV cert 即可。

---

## 8. ~~P5 — v1.0 GA~~ — **deferred**

跟 P4 同源 deferred。个人使用没有 GA 的概念；如果未来公开分发再重启。

---

## 9. 横切工作流

下面这些不归任何阶段，但贯穿全程：

### 9.1 文档维护

每次架构改动 → 先改 `V4_DRIVER_ARCHITECTURE.md` 第 11 节"修订记录" → 再改代码

### 9.2 性能基准

`scripts/v4_benchmark.ps1` 每次合并到 main 跑一次，结果存 `target/benchmarks/YYYY-MM-DD.csv`

### 9.3 故障注入

`scripts/v4_fault_inject.ps1` 在 P3 之后每周跑一次，记录新发现的失败模式

### 9.4 内存监控

filter 跑 24h soak test，`vmmap` 抓 baseline + 1h + 24h 三个时点对比

---

## 10. 风险登记表

> 2026-05-07：R1 / R2 在个人使用范围内**关闭**（不走 EV / WHQL）；
> R3 在个人使用范围内**降级**（不打 MSI 就不用为体积优化）。

| ID | 风险 | 影响 | 应对 | 触发后处理 |
|---|---|---|---|---|
| ~~R1~~ | ~~EV 证书申请超过 6 周~~ | **closed — 不走公开分发，永久 dev cert + testsigning** | — | — |
| ~~R2~~ | ~~WHQL 反复返工~~ | **closed — 不走公开分发** | — | — |
| R3 | pdfium 编译产物超过 50 MB | dist zip 太大（个人使用单纯让 zip 略胖，不阻塞） | 个人使用：忽略；如未来公开分发再用 pdfium minimal build / UPX 压缩 | 切换到 mupdf 商业授权（后备） |
| R4 | XPS→PDF 出现某类应用打印效果失真 | 自己用得不爽 | P2 测试集尽量覆盖；自己用到的应用碰到立即加用例 | 必要时加"该应用回退到 IPP 路径"开关 |
| R5 | filter 在 LocalService 下连不到 daemon pipe | 所有 job 失败 | P0 时严格定义 ACL；启动时自检 | `printdog driver doctor` 给出明确诊断 |
| R6 | Windows 安全更新破坏 testsigning / v4 驱动行为 | 自己机器突然不能打印 | 不锁 Insider；出问题就重跑 `v4_dev_install.ps1` | 热修复 |
| R7 | daemon RSS 在长时间运行后慢涨 | 自用场景没那么严，但仍要看 | 自己 dogfood 时定期看 RSS；发现增长再上 jemalloc + jeprof | 加 watchdog 软重启 |

---

## 11. 进度日志样例（写日志时参照）

```text
2026-05-08 | P0-1 | 加 [limits] 段，给所有字段填 default | ✅
2026-05-08 | P0-2 | runtime/limits.rs 完成，附 5 个单元测试 | ✅
2026-05-09 | P0-6 | frame.rs 编解码完成；trailer_magic 校验加测试；fuzz 待补 | ✅
2026-05-09 | P0-8 | acceptor 骨架完成；ACL 还没设；明天补 | ⏳
2026-05-10 | P0-8 | ACL 完成；本机 mock filter 跑通；e2e 用例待补 | ⏳
2026-05-10 | — | 阻塞：发现 storage.rs 的 tmp_path 在 LocalSystem 下不可写，需要改默认目录 | ⛔
```

---

## 12. 状态摘要（每次会话结束时更新）

> 这一节给"瞄一眼就知道现在到哪了"用。

```text
当前阶段： P0 / P1 / **P2 全部结案**；**P3-9 收尾**（paper + orientation 真机绿；copies by v4 design deferred）；**P3-3 完全结案**（含 2026-05-16 BootTrigger 真机重启验证：OS boot+22s 自起，无登录直查 /health=ok，doctor 10/10）；**P3-6 完全结案**（2026-05-19 真机首跑全绿：§3 doctor 10/0/0 + §6 新 job status=completed）；P3-8 troubleshooting 备忘完成。P3 自用 dogfood 主线只剩 P3-7（dogfood 时间窗）。
当前焦点： **P3-7 dogfood 时间窗**（跑 1-2 周自用，新坑按 P3-8 模板回灌 docs/V4_TROUBLESHOOTING.md）。
最近一次更新： 2026-05-20（filter Output 端口根因修复完成：filter run_filter_pipeline 在 filter.run 后请求 Output IPrintWriteStream 端口并 Close，从根因消除 Error,Retained 残留 spool；cargo test --workspace 181 passed；真机验证待 P3-7 dogfood 期间观察 §0.5 是否恒 before_count=0）
下一步动作：
  (a) **P3-7 dogfood**：装好的 PrintDog V4 用于日常打印 1-2 周。每碰到一个新坑：
      - 用 `scripts\v4_full_e2e.ps1 -SkipSanity -SkipInstall` 试跑看是否复现
      - 抓 `06_diag/` 三件套：filter_log_tail200.log / daemon_log_tail200.log / print_queue.log
      - 修完之后按 docs/V4_TROUBLESHOOTING.md 体例补一节
  (b) **filter 写 IPrintWriteStream 已完成**（2026-05-20）：filter 已 RequestWriter + Close。dogfood 期间
      留意 §0.5 是否每次 before_count=0；若连续多次为 0，可考虑把 §0.5 purge 从默认行为
      降级为仅 -PurgeStaleQueue 显式开启（当前留作 safety net）。
阻塞： 无
项目范围（2026-05-07 调整）： 个人使用；P4（EV / WHQL / 公开 beta）+ P5 GA 已 deferred；
  装机永久走 dev cert + testsigning + scripts\v4_dev_install.ps1；主线终点 = P3 自用 dogfood 稳定
P0 关键产出：
  - src/runtime/limits.rs        全局并发上限（3 个 Semaphore）
  - src/sources/pipe/frame.rs    wire v1 编解码 + 12 单元测试
  - src/sources/pipe/ticket.rs   PrintTicket schema v1 + 6 单元测试
  - src/sources/pipe/acceptor.rs Windows Named Pipe acceptor + 7 测试
  - src/ipp.rs                   现有 IPP 上传走 inflight 信号量
  - scripts/v4_mock_filter.ps1   PowerShell 模拟 filter
  - scripts/e2e.ps1              v4 pipe intake smoke 段（per-run unique pipe）
  - 配置：[limits] 4 个上限字段 + [pipe] 5 个字段，env 全可覆盖
  - 测试：cargo test 42 passed；cargo build --release 0 警告
P1 关键产出（含 P0 不重复列）：
  - crates/printdog-wire           daemon ↔ filter 共享 wire 库
  - driver/filter/                 cdylib（windows 0.58 + windows-implement）
  - driver/inf/PrintDog.inf        v4 驱动包描述
  - driver/inf/PrintDogManifest.xml v4 manifest（含 RenderFilter CLSID）
  - scripts/v4_dev_install.ps1     dev 一键安装（含 inf2cat + signtool + pnputil）
  - scripts/v4_dev_uninstall.ps1   对应卸载
  - driver/filter/examples/mock_filter_client.rs Rust 版 mock filter
  - driver/filter/src/com_filter.rs IPrintPipelineFilter + ClassFactory COM trampoline
  - driver/filter/src/com_filter.rs ReadStreamAdapter 真实 IPrintReadStream 解包
  - driver/filter/src/core/tracing_init.rs OutputDebugString + 日切文件双输出 lazy init
  - src/sources/pipe/acl.rs 显式 DACL（LocalSystem/LocalService/Admins/current user）
  - src/cli/doctor.rs `printdog driver doctor` 7 项诊断命令
  - 测试：cargo test --workspace **75 passed** (daemon 35 + filter 22 + wire 18)
  - 打包：scripts/package-windows.ps1 输出含 v4 驱动的 dist zip
P1 锁定的契约（与 P0 一起，动这些必须先改架构 v0.x）：
  - 来自 P0：wire v1 帧格式 / PIPE_VERSION_SUFFIX / ticket JSON schema / LimitGuards
  - 新增：CLSID_PRINTDOG_FILTER = {B9B9C5D3-7E2A-4F1D-8C6B-2A1D8E3F4C5B}
  - 新增：driver name = "PrintDog Virtual Printer"，端口名 = PRINTDOGV4PORT
  - 新增：cargo workspace 结构（root + crates/printdog-wire + driver/filter；filter 从 default-members 排除）
  - 新增：pipe DACL ACE 集合（LocalSystem GENERIC_ALL / LocalService GENERIC_WRITE / Admins GENERIC_ALL / current user GENERIC_ALL）
P1 仍待办（不影响代码完成度，需要硬件 / 流程外部）：
  - P1-E4 手测：✅ 2026-05-07 完成（target/p1e4-report-2026-05-06/P1_E4_TEST_REPORT.md）
  - PrintTicket 提取（StartOperation 中目前用 default()；要等 spooler 观察实际属性 key 再补）
  - ~~EV 证书申请~~（个人使用范围内不做；永久 testsigning + 自签）
P2-2 + P2-3-A + P2-3-B + P2-D1 关键产出（截至 2026-05-07）：
  - driver/filter/src/pdf/mod.rs       PdfBackend 枚举 + resolve_writer 工厂 + render_pages trait 默认方法
  - driver/filter/src/pdf/pdfium.rs    完整 XPS→PDF 渲染（fpage→glyphs→TextObject + 颜色 + 坐标翻转 + 自定义页面尺寸）
  - driver/filter/src/xps/page_count.rs   OPC 中央目录扫 .fpage 计页
  - driver/filter/src/xps/page_extract.rs 抽 0-based index 的 fpage XML（数值排序，处理双位数页）
  - driver/filter/src/xps/glyphs.rs       FixedPage XML 解析（quick-xml）→ Vec<GlyphRun>
  - driver/filter/src/filter.rs        重构 PrintDogFilter::run 为"buffer→count_pages→render_pages→frame"
  - scripts/fetch_pdfium.ps1            从 bblanchon/pdfium-binaries 拉 pdfium.dll，支持 SHA256 钉版本
  - scripts/p2_2_verify.ps1             一键真机验证 + target/p2_2-report-YYYY-MM-DD 报告归档
  - driver/inf/PrintDog.inf             CopyFiles + SourceDisksFiles 加 pdfium.dll
  - scripts/package-windows.ps1         dist 携带 pdfium.dll + 打印 SHA256
  - scripts/v4_dev_install.ps1          强校验 pdfium.dll；缺失时给 actionable fetch 提示
  - src/cli/doctor.rs                  9 项诊断（+pdfium.dll 自检 +testsigning 自检 + 安装路径覆盖）
  - 测试：cargo test --workspace **103 passed** (daemon 41 + filter 44 + wire 18)
P2-3-C/D/E 关键产出（截至 2026-05-07）：
  - driver/filter/src/xps/transform.rs   2D Affine 矩阵 + parse_matrix（"m11,m12,m21,m22,dx,dy"）
  - driver/filter/src/xps/glyphs.rs       CTM 栈 + GlyphRun.font_uri / indices / ctm_scale + ImageRef + Path Data 矩形抽取
  - driver/filter/src/xps/fonts.rs        FontUri → 字节（含 ODTTF XPS §10.1.2 反混淆）
  - driver/filter/src/xps/images.rs       ImageSource → 字节 + JPEG/PNG/Other 嗅探
  - driver/filter/src/xps/opc.rs          ZipArchive case-insensitive 共用 helper
  - driver/filter/src/pdf/pdfium.rs       四趟 render（解析→预加载字体→glyph 放置→图片放置）；JPEG 走 new_from_jpeg_reader 真 passthrough；PNG 单次 decode
  - driver/filter/Cargo.toml              加 image = "0.25"（PNG only，default-features off）
  - 测试：cargo test --workspace **133 passed** (daemon 41 + filter 74 + wire 18)
P2-3-F 关键产出（piecewise OPC interleaved parts，2026-05-07 第三轮收尾）：
  - driver/filter/src/xps/opc.rs          parse_piece_segment / logical_part_name / read_pieces；read_archive_entry 末尾 piecewise fallback；run 校验 0..K 连续 + 仅最高 index 是 last
  - driver/filter/src/xps/page_count.rs   按 logical_part_name 去重，分片不重复计页
  - driver/filter/src/xps/page_extract.rs BTreeMap<(doc, page), logical_path> + read_archive_entry 抽字节，单文件/分片统一通路
  - 真机验证：v3 报告 target/p2_3-report-2026-05-07-v3/P2_3_RERUN_REPORT.md（Chrome JPEG / WPS docx 全绿）
  - 测试：filter crate 96 passed（含 11 条 piecewise 用例覆盖 fonts / images / fpage / page_count）
P3-3 关键产出（daemon 开机自启，2026-05-15）：
  - scripts/v4_dev_install.ps1   末尾追加 "Daemon staging + scheduled task" 段（约 280 行）：
                                  helper 函数（Write-Utf8NoBomFile / Test-DaemonTaskExists /
                                  Stop-DaemonTask / Remove-DaemonTask / New-DaemonRunnerScript /
                                  New-DaemonConfig / New-DaemonTaskXml / Register-DaemonTask /
                                  Start-DaemonAndWait / Test-HealthEndpoint）从 packaging\windows\install.ps1
                                  inline 拷过来，不抽共享脚本（legacy install.ps1 已废弃，共享价值低）；
                                  新参数 -InstallDir(C:\printdog) / -DaemonTaskName(PrintDog) /
                                  -SkipDaemonAutoStart / -ForceConfig
  - scripts/v4_dev_uninstall.ps1 §0 daemon task stop+delete + kill 残留 printdog.exe；
                                  -PurgeInstallDir 删 staged binary/runner（保留 data/files/config）
  - src/cli/doctor.rs            check #10 check_daemon_scheduled_task → schtasks /Query /FO LIST /V
                                  + parse_schtasks_query_list + evaluate_daemon_task；3 个新单测；
                                  render 总数 9→10；复用 decode_bcdedit_output 兼容 UTF-16 LE
  - 测试：cargo test --workspace **180 passed** (daemon 43→46, filter 116, wire 18)
P3-3 锁定的契约：
  - Scheduled task name = "PrintDog"（与 legacy install.ps1 同名，用以干净替换）
  - InstallDir = C:\printdog（默认；可 -InstallDir 覆盖）
  - v4 daemon config 关键 invariant：[pipe].enabled = true；[ipp].enabled = false；
    [server].host = 127.0.0.1；[security].require_auth = false（个人 loopback）
  - doctor check #10 用 `schtasks.exe /Query /TN PrintDog /FO LIST /V` 探活
仍待办（外部依赖 / 后续阶段）：
  - **P3-3 真机重启验证**（见 §12 步骤 a；纯用户操作）
  - v4 路径 e2e 与 scripts/e2e.ps1 整合 → P3-6
  - （可选）piecewise 真实 XPS fixture 固化做 regression
  - ~~EV 证书申请~~（永久 deferred）
```
