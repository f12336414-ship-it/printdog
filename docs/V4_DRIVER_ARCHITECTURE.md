# PrintDog V4 虚拟打印机 — 架构设计

> 版本：v0.1（2026-05-01 初版）
> 配套文档：`docs/V4_DRIVER_PLAN.md`（实施计划与进度日志）
> 适用范围：在已有 `PrintDog` daemon 之上新增"Windows v4 虚拟打印机"产品线

---

## 1. 设计目标

| # | 目标 | 反向约束 |
|---|---|---|
| G1 | 性能反超 PDFCreator（PS+GS 链路）| 不复用 PostScript / Ghostscript |
| G2 | 进程级稳定，单 job 失败不带塌服务 | 不接受 daemon 与驱动同进程 |
| G3 | 内存可控，硬上限有止血点 | 不在 filter 或 daemon 里整 PDF 进 `Vec<u8>` |
| G4 | 复用现有 daemon（API/Worker/Webhook）| 不另起一个全新服务 |
| G5 | 模块边界清晰，未来可独立拆分微服务 | v1.0 仍是单 binary |
| G6 | Filter 与 Daemon 可独立演进 | 用版本化的 wire 协议解耦 |

非目标（v1.0 内不做）：

- GUI / 保存对话框 / 编辑器 / 预览器
- 跨平台（macOS / Linux 的 v4 等价品）
- 多输出格式（先只 PDF 1.7；PDF/A 等后续版本）
- Action / 脚本引擎 / 内置邮件 / 云盘上传

---

## 2. 端到端总览

```text
┌─────────────────────────────────────────────────────────────┐
│ 应用进程（Word / Chrome / CAD / 业务 COM 组件 …）           │
│   GDI / Direct2D / XPS API                                  │
└────────────┬────────────────────────────────────────────────┘
             │
┌────────────▼─────────────────────────┐
│ Win 打印子系统                       │  ← 不归我们控制
│   GDI→XPS Bridge  →  Spooler         │
└────────────┬─────────────────────────┘
             │ XPS spool file
┌────────────▼─────────────────────────┐
│ v4 驱动包（PrintDog.inf + manifest） │  ← 我们出
│   PrintCapabilities / PrintTicket    │
│   注册 RenderFilter Pipeline         │
└────────────┬─────────────────────────┘
             │ 加载 Filter DLL
┌────────────▼─────────────────────────┐
│ PrintFilterPipelineSvc.exe           │  ← OS 进程
│  └─ printdog_filter.dll              │  ← 我们出（C++ COM）
│       ┌──────────────────────────┐   │
│       │ XpsReader (流式逐页)     │   │
│       │ TicketParser             │   │
│       │ PdfWriter (策略)         │   │
│       │ IpcWriter (策略)         │   │
│       │ ResourceGuard (RAII)     │   │
│       └──────────────────────────┘   │
└────────────┬─────────────────────────┘
             │ Named Pipe \\.\pipe\printdog\spool\{job_uuid}
             │ 帧：[magic|version|len|ticket_json|pdf_bytes]
┌────────────▼─────────────────────────┐
│ printdog.exe（Windows Service）      │  ← 复用现有 daemon
│   ┌──────────────────────────────┐   │
│   │ sources::pipe::Acceptor (新) │   │
│   │ sources::pipe (Windows v4)   │   │
│   │ sources::rest (现有)         │   │
│   │ sources::local_file (现有)   │   │
│   └──────────────┬───────────────┘   │
│                  │ 同一个 PendingJobUpload 抽象        │
│   ┌──────────────▼───────────────┐   │
│   │ services::JobService (现有)  │   │
│   └──────────────┬───────────────┘   │
│   ┌──────────────▼───────────────┐   │
│   │ db / storage / worker /      │   │
│   │ webhook / maintenance (现有) │   │
│   └──────────────────────────────┘   │
└──────────────────────────────────────┘
```

关键观察：**所有"输入源"（REST / 本地路径 / Windows 命名管道 / 未来 CUPS）汇聚到 `JobService::create_job` 同一个口子**。这是整个解耦设计的支点 —— 新增源 = 新增一个 `sources::*` 模块 + 调一次 `create_job`，下游零修改。

---

## 3. 三层边界

把整个系统切成三块，三块之间的接口是**可独立演进的契约**：

| 层 | 实现 | 接口契约 | 可独立做的事 |
|---|---|---|---|
| **L1 Driver / Filter** | C++ COM DLL + INF/Manifest | 输出符合 wire v1 的 PDF 帧 | 换 PDF 后端（pdfium → 自研）、换 XPS 解析、调优内存 |
| **L2 Transport** | Named Pipe（v1）+ 帧协议 | 帧 schema、版本号 | 换底层（pipe → TCP → unix domain socket）、加压缩、分片 |
| **L3 Daemon** | 现有 Rust 服务 + 新 `sources::pipe` | `PendingJobUpload` + `JobService::create_job` | 重构 db、加 source、做集群、换存储 |

每层只通过下一层的**契约**通信。L1 完全不知道 daemon 是 Rust 写的；L3 完全不知道帧的来源是 v4 驱动还是别的什么。

---

## 4. L1 — Filter 层（C++）

### 4.1 实现语言：Rust

整个 Filter 用 **Rust** 实现（cdylib crate），通过 `windows` + `windows-implement` crate 接 COM，理由：

1. 跟 daemon 同语言，**`frame.rs` / `ticket.rs` 直接共享**，不写两份必须字节对齐的代码
2. 内存安全编译期保证，比 C++ 更接近"Filter 不能崩 spooler"的硬目标
3. RAII / Drop 默认强制，跟 P0 已建立的 `LimitGuards` 模式同源
4. cargo workspace 一套构建，CI 不用维护两个工具链

成本：
- WHQL 认证语言中立，但 Rust panic 表现需在 P4 验证（应在 `extern "C"` 边界 catch_unwind）
- 少数 COM 模式（IDL → midl 自动 stub）需要手写 vtable 或依赖 `windows-rs` metadata
- 社区 reference 比 C++ 少，遇到罕见 bug 要读 windows-rs 源码

**必须不是 Rust 的部分**（与语言选择无关，是 Windows 驱动模型固有要求）：

| 文件类型 | 为什么不能是 Rust | 工具链 |
|---|---|---|
| `PrintDog.inf` | 驱动包元数据格式，`pnputil` 必须的 | 文本（INF 语法）|
| 驱动 manifest XML（v4）| Windows v4 驱动 schema 强制 XML | XML |
| PrintTicket / PrintCapabilities schema | Windows 打印子系统强制 XML | XML |
| 安装/卸载脚本 | 直接调 `pnputil` / `Add-Printer` / `signtool`，PowerShell 是事实标准 | PowerShell |
| 日后 MSI 安装包 | WiX 是 MSI 工业标准 | WiX (XML) |

### 4.2 模块划分（Rust crate）

```text
driver/
├── inf/
│   ├── PrintDog.inf            // pnputil 用的驱动包描述
│   └── PrintDogManifest.xml    // v4 driver manifest（DriverCategory + RenderFilter）
└── filter/                     // cargo workspace 成员
    ├── Cargo.toml              // crate-type = ["cdylib"]
    └── src/
        ├── lib.rs              // DllMain / DllGetClassObject / DllCanUnloadNow
        ├── filter.rs           // #[implement] IPrintPipelineFilter
        ├── job_context.rs      // 一个 job 的所有上下文 + Drop 释放
        ├── xps/
        │   ├── mod.rs
        │   └── reader.rs       // IXpsDocumentPackageTarget 流式按页迭代
        ├── pdf/
        │   ├── mod.rs          // PdfWriter trait（策略接口）
        │   └── stub.rs         // P1 临时：把 XPS 字节当 payload 透传
        │   // P2 加 pdfium.rs（pdfium-rs 或 mupdf-rs binding）
        ├── ipc/
        │   ├── mod.rs
        │   ├── frame.rs        // 复用 daemon 的 wire v1 编码（cargo path 引用）
        │   └── pipe_client.rs  // Named Pipe 客户端（windows-rs）
        ├── ticket/
        │   └── parser.rs       // PrintTicket XML → 内部 struct
        └── core/
            ├── error.rs        // anyhow → HRESULT
            ├── panic_guard.rs  // catch_unwind 边界
            └── resource_guard.rs // 页数 / RSS / 解码字节硬上限
```

子 crate **`printdog-wire`**（待新建）：把 `src/sources/pipe/frame.rs` + `ticket.rs` 抽成共享 lib，daemon 和 filter 都依赖它。这一步在 P1-A 做。

### 4.3 责任划分

| 模块 | 责任 | 不做的事 |
|---|---|---|
| `lib.rs` | DLL 入口，注册 ClassFactory，COM lifecycle | 业务逻辑 |
| `filter.rs` | 实现 `IPrintPipelineFilter::InitializeFilter` / `StartOperation` 等，串联 reader→writer→ipc | 解析 XPS / 写 PDF |
| `xps::reader` | 读 XPS 包，按页吐 `IXpsOMPage` | 渲染、转格式 |
| `pdf::PdfWriter`（trait）| 把 `IXpsOMPage` 写成 PDF 对象流 | 网络、字体管理 |
| `pdf::stub`（P1）| **临时**直接透传 XPS 字节，验证链路 | 真 PDF 生成（P2 替换）|
| `ipc::frame` | 编 wire v1（**直接引用 `printdog-wire`**）| 重复实现 |
| `ipc::pipe_client` | 连 daemon Named Pipe，写帧 | 知道帧内容是 PDF 还是别的 |
| `ticket::parser` | PrintTicket XML → 内部 struct | 决定怎么应用 |
| `core::resource_guard` | 监控 RSS / page count / decode bytes，超限 abort | 业务逻辑 |
| `core::panic_guard` | 包 `extern "C"` 边界，把 panic 转成 HRESULT | 业务逻辑 |

### 4.4 设计模式（节制使用）

- **Trait Strategy**：`PdfWriter` / `IpcChannel` trait。理由：P1 用 stub，P2 换 pdfium，可能再换 mupdf；transport 将来可能从 named pipe 换 TCP。**只在确实有 2 个以上实现的接口处抽 trait**。
- **Pipeline**：page → pdf object 是流式管道，Rust iterator 自然表达。
- **RAII / Drop**：所有 COM 指针走 `windows::core::Owned` / `IXxx`（自动 release）；所有句柄走 `OwnedHandle`。
- **Guard / Permit**：`ResourceGuard::account_page()` / `account_image_bytes()` 超限返 `Err`，调用方 `?` 上抛到顶层 → 写 abort 帧。
- **不引入**：Visitor、Factory、Decorator、Mediator —— 没有真实 2 实现需求时不抽。

### 4.5 关键不变量

1. **没有任何一处把 PDF 整个塞进 `Vec<u8>`**：每个对象写完立即 flush 到 `IpcChannel`
2. **每页结束必须 drop `IXpsOMPage`**：靠 Rust ownership 自然保证
3. **所有 `extern "C"` 边界用 `panic_guard` 包**：panic 不能跨 FFI 边界
4. **不调用任何会弹 UI 的 API**：filter 跑在 LocalService，没有 desktop
5. **`#![forbid(unsafe_op_in_unsafe_fn)]`**：所有 unsafe 块必须显式 + 注释为什么 sound

---

## 5. L2 — Transport 契约

### 5.1 帧格式 v1

```text
+--------+--------+----------+---------------+----------+
| magic  | ver    | flags    | ticket_len(u32)| pdf_len(u64) |
|  4B    |  2B    |  2B      |     4B         |     8B       |
+--------+--------+----------+---------------+----------+
| ticket_json (UTF-8, 长度 = ticket_len)                 |
+--------------------------------------------------------+
| pdf_bytes (长度 = pdf_len)                             |
+--------------------------------------------------------+
| trailer_magic (4B = 0xE0F1F2F3)                        |
+--------------------------------------------------------+
```

- `magic = 0xPD0001`（"PD" + 0001），写错认错丢弃
- `ver = 1`，未来加字段必须升 ver；daemon 必须能拒绝 unsupported version
- `flags`：bit0 = is_abort（filter 主动放弃此 job，pdf_len 必须为 0），bit1 = is_partial（保留），bit2 = compressed（保留）
- `ticket_json`：UTF-8 JSON，扩展字段全放 `extra: object` 里
- `pdf_bytes`：完整、可独立打开的 PDF 文件
- `trailer_magic`：双向校验完整性，防止 pipe 被中途切断当成完整数据收

### 5.2 ticket_json schema v1

```json
{
  "version": 1,
  "job_uuid": "uuid v4",
  "job_name": "原始 job 名",
  "source_app": "应用进程名（filter 拿到则填，不强制）",
  "page_count": 12,
  "paper_size_mm": [210, 297],
  "orientation": "portrait",
  "color_mode": "color",
  "duplex": "none",
  "copies": 1,
  "user_name": "win 用户名",
  "machine_name": "主机名",
  "extra": { }
}
```

daemon 把这块原样存到 `Job.metadata`，不做强校验，未知字段保留。

### 5.3 IPC 通道（v1：Named Pipe）

- 路径：`\\.\pipe\printdog\spool\v1`（**单一名称 + 多实例**；每个实例承载一个 job）
- `job_uuid` 由 filter 在帧的 `ticket_json.job_uuid` 字段写入，daemon 不再依赖路径里的 uuid
- 模式：`PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT`（**阻塞写**，自然 backpressure）
- ACL：仅允许 `LocalSystem` + 本机 `Administrators` + 本机 `Users` 写入；daemon 进程独占读
- daemon 侧：每接受一个连接 spawn 一个 tokio 任务，受全局 `Semaphore` 限制
- 超时：30s 无数据双向断开

未来切换到其他 transport（如远程 daemon 场景的 TCP+TLS）时，**只换 `IIpcChannel` 的实现**，帧格式不变。

---

## 6. L3 — Daemon 层（Rust）

### 6.1 现有结构（保留）

```text
src/
├── api.rs               REST 路由
├── sources/pipe         Windows v4 source（现有）
├── services/
│   └── job_service.rs   应用编排（现有）
├── db.rs                redb 持久化
├── storage.rs           本地文件
├── worker.rs            队列消费
├── print.rs             派发策略
├── webhook.rs           出站事件
├── maintenance.rs       清理
├── perf.rs              耗时统计
├── models.rs            数据模型
├── config.rs            配置
└── main.rs              入口
```

### 6.2 新增结构

```text
src/
├── sources/                   ← 新增模块
│   ├── mod.rs
│   ├── pipe/
│   │   ├── mod.rs             acceptor、生命周期
│   │   ├── frame.rs           帧编解码（与 filter wire v1 对齐）
│   │   ├── ticket.rs          ticket_json 解析
│   │   └── tests.rs
│   └── traits.rs              JobSource / SourceLifetime（可选）
├── runtime/
│   ├── mod.rs
│   ├── limits.rs              [limits] 配置 + 信号量
│   └── watchdog.rs            RSS / 磁盘 / 连接数监控
└── ...（现有不动）
```

### 6.3 核心抽象：把"输入源"统一

现有 REST / local-file / pipe 各自调 `JobService::create_job(PendingJobUpload)`，已经收敛到一个口子。后续 Linux/CUPS source 直接复用这个口子即可。**先不抽 trait**，等出现第二个长期维护的非 HTTP source 后再观察是否需要。

判定准则（什么时候抽 `trait JobSource`）：

- 只有当**两个以上源**有共同的"接 pipe/stream → 写文件 → 调 create_job"骨架时，才抽出 `fn ingest(stream) -> PendingJobUpload`
- 否则保持各源独立，避免提前抽象

### 6.4 资源治理（runtime 层）

新增 `runtime::limits`：

```rust
pub struct Limits {
    pub max_inflight_uploads: usize,
    pub max_concurrent_pipe_accepts: usize,
    pub body_limit_bytes: usize,
    pub db_blocking_queue_capacity: usize,
    pub max_concurrent_jobs: usize,
    pub process_output_capture_bytes: usize,
}

pub struct LimitGuards {
    pub inflight_uploads: Arc<Semaphore>,
    pub pipe_accepts: Arc<Semaphore>,
    pub jobs_concurrent: Arc<Semaphore>,
}
```

放进 `AppState`，所有 source / worker 取信号量再干活。这是**唯一的全局并发控制点**，不要在各模块各自数。

### 6.5 设计模式（节制使用）

- **Strategy**（已有）：`PrintDispatcher` 已经是 dry-run / system / command 三策略，保留
- **Repository**（半成品）：`Db` 仍是 god object，**不在 v4 工作中拆分**，但要避免在新代码里继续往 `Db` 加方法；新代码引入 `JobRepository` 等小接口时再说
- **Adapter**：`sources::pipe` 把 IPC stream 适配成 `PendingJobUpload`，与 REST / local-file 平级
- **Observer**（已有）：webhook 模式保留
- **Guard / RAII**：`runtime::limits::LimitGuards` 通过 `OwnedSemaphorePermit` 实现，drop 时自动归还
- **不引入**：Visitor、Factory、Decorator、Mediator —— 没有真实 2 实现需求时不抽

---

## 7. 未来拆分预留点（不立即做）

下面这些边界是**未来拆微服务时的天然切口**，v1.0 内不必拆，但写代码时要让 import 关系符合这些边界。

```text
[潜在的微服务划分线]
┌──────────────────────────┐
│ Ingestion                │  api.rs + sources/
│   暴露入口、转化为 Job    │
└──────────┬───────────────┘
           │ JobService trait（v1.0 不抽，先函数）
┌──────────▼───────────────┐
│ Storage + Persistence    │  storage.rs + db.rs + services/
└──────────┬───────────────┘
           │ JobQueue trait（v1.0 不抽）
┌──────────▼───────────────┐
│ Worker + Dispatcher      │  worker.rs + print.rs
└──────────┬───────────────┘
           │ EventBus trait（v1.0 用 redb outbox）
┌──────────▼───────────────┐
│ Notifier                 │  webhook.rs
└──────────────────────────┘
```

约束（让今天的代码不堵住明天的拆分）：

- **不允许**：`worker.rs` 直接调 `sources::pipe::*`
- **不允许**：`webhook.rs` 直接调 `api.rs`
- **允许**：所有模块通过 `services::JobService` 与 `db::Db` 通信
- **允许**：`runtime::*` 给所有人用（横切关注点）

---

## 8. 与现有 PrintDog 代码的关系

| 现有模块 | v4 工作里的影响 | 备注 |
|---|---|---|
| `api.rs` / `sources/` / `services/` / `db.rs` / `storage.rs` / `worker.rs` / `print.rs` / `webhook.rs` / `maintenance.rs` | **不动** | 任何破坏性修改都要专门提 PR 评估 |
| `models.rs` | 可能加 `Job.source: enum {Rest, Ipp, LocalFile, Pipe}` | 加可选字段，向后兼容 |
| `config.rs` | 新增 `[limits]` `[pipe]` 两段，旧字段不动 | 默认值要让现有用户升级零感知 |
| `main.rs` | 新增 `sources::pipe::spawn(...)`，`runtime::limits` 注入 `AppState` | 启动顺序：limits → db → services → sources |
| `cli.rs` | 新增 `printdog driver install/uninstall/status` | 不破坏现有命令 |
| 旧 `IppRuntime` | 已删除；pipe 不需要协议内 job tracking | 概念不一样，强行复用反而耦合 |

---

## 9. 反模式 — 主动避免

1. **不要把 filter 写成多线程内部并发处理多页**：spooler 已经按 job 串行调度，filter 内部并发只会增加内存峰值
2. **不要在 daemon 里给 pipe 单独建一份 Job 抽象**：用 `PendingJobUpload`，否则两条路径会渐行渐远
3. **不要给"将来可能"的功能埋接口**：例如"将来可能支持 PostScript"，那时再加；现在的 `IPdfWriter` 已经够了
4. **不要在 v1.0 拆 db.rs**：会把 v4 工作拖延数周，且与本次目标无关
5. **不要让 filter 直接读配置文件**：filter 的所有运行时参数（限额）从 PrintTicket 或 daemon 启动时写到注册表读取；filter 不能依赖 `printdog.toml`
6. **不要在 filter 里写日志到任意路径**：用 ETW 或写到 daemon 已经管理好的目录；磁盘满风险归 daemon 管
7. **不要做"自动重试 filter"**：filter 失败 = 这个 job abort，让用户/上层决定重试；打印链路里的自动重试会复杂化故障定位

---

## 10. 验证手段

| 维度 | 工具 / 做法 |
|---|---|
| 性能基线 | `scripts/v4_benchmark.ps1`（待建）：固定文档集打 PDFCreator / v4，输出 CSV |
| 内存压力 | `Application Verifier` + `vmmap`，filter 24h 灌测试集 RSS 不涨超过基线 + 50 MB |
| 故障注入 | `scripts/v4_fault_inject.ps1`（待建）：损坏 XPS、断 pipe、daemon 假死，filter 不能崩 spooler |
| 兼容性 | Win10 1809 / Win10 22H2 / Win11 23H2 / Server 2019 / Server 2022 矩阵手测 |
| 签名 | EV cert 双签 + WHQL 提交，安装无警告 |
| 集成回归 | 现有 `scripts/e2e.ps1` 增加 v4 路径用例 |

---

## 11. 词汇表

| 词 | 定义 |
|---|---|
| Filter | 跑在 `PrintFilterPipelineSvc` 里的 COM DLL，本文档专指 `printdog_filter.dll` |
| Daemon | 现有 `printdog.exe`，作为 Windows Service 常驻 |
| Wire | Filter 与 Daemon 之间的二进制帧协议 |
| Source | daemon 侧的"输入源"模块（REST / pipe / local-file / future CUPS） |
| Ticket | PrintTicket，Windows 打印属性的 XML 描述 |
| WHQL | Windows Hardware Quality Lab，驱动签名认证 |

---

## 修订记录

| 日期 | 版本 | 改动 | 作者 |
|---|---|---|---|
| 2026-05-01 | v0.1 | 初版 | (会话生成) |
| 2026-05-01 | v0.2 | §5.3 IPC 路径从"per-job uuid"改为"单一名称 + 多实例"。原方案要求 daemon 预先知道每个 job 的 uuid 才能监听，与"filter 主动连接"的实际流程矛盾；改成单 pipe 多实例后 filter 直接 connect，job_uuid 走帧体传递。 | (会话生成) |
| 2026-05-02 | v0.3 | §4 Filter 实现语言从 C++ 改为 **Rust**（windows-rs + windows-implement）。原 C++ 选择是惯性而非技术约束。Rust 路线让 daemon / filter **直接共享 frame.rs 和 ticket.rs**（提取为 `printdog-wire` 子 crate），消除"两边写一份字节级对齐代码"的反模式；并把 §9 反模式 R7"内存 OOM"从'C++ 弱 RAII'类问题降级。INF / manifest XML / 安装脚本仍非 Rust（Windows 驱动模型固有）。 | (会话生成) |
