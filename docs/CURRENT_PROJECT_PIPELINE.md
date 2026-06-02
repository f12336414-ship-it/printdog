# PrintDog 当前项目链路说明

本文说明当前 PrintDog 的项目组成、Windows v4 打印链路、daemon 入队链路、日志链路和部署包行为。它描述的是当前主线实现：默认使用 Windows 内置 `PDFRenderFilter.dll` 先把 XPS/OpenXPS 转成 PDF，`printdog_filter.dll` 只负责捕获 PDF 并通过 named pipe 交给 `printdog.exe`。

## 1. 项目定位

PrintDog 是一个本机打印接入服务。它把不同来源的文档统一变成 daemon 里的 job，再由本地存储、redb 队列、worker、webhook/admin 页面处理。

当前重点入口是 Windows v4 虚拟打印机：

- 用户或业务程序打印到 `PrintDog V4`。
- Windows 打印系统生成 XPS/OpenXPS。
- Windows 自带 `PDFRenderFilter.dll` 负责 XPS -> PDF。
- PrintDog 的 `printdog_filter.dll` 捕获 PDF。
- `printdog_filter.dll` 通过 named pipe 把 PDF 和 ticket 元数据发送给 `printdog.exe`。
- daemon 保存 PDF、记录 redb 元数据、触发 worker 或 capture-only 输出。

## 2. 组件地图

| 组件 | 位置 | 职责 |
|---|---|---|
| v4 driver INF | `driver/inf/PrintDog.inf` | 声明 PrintDog v4 虚拟打印机驱动包 |
| driver manifest | `driver/inf/PrintDog-manifest.ini` | 声明 `OutputFormat=application/pdf`、`RequiredFiles=PDFRenderFilter.dll` |
| pipeline config | `driver/inf/PrintDog-pipelineconfig.xml` | 串联 `PDFRenderFilter.dll -> printdog_filter.dll` |
| PDFRenderFilter | Windows in-box DLL | Microsoft XPS to PDF filter，不随 PrintDog 分发 |
| printdog_filter | `driver/filter/src/*` | COM print filter，读取 PDF 输入，写 named pipe frame |
| wire protocol | `crates/printdog-wire` | pipe frame header/ticket/pdf/trailer 协议 |
| pipe acceptor | `src/sources/pipe/acceptor.rs` | daemon 侧 named pipe 服务端，接收 filter frame |
| job service | `src/services/job_service.rs` | 创建/完成 job，统一业务入口 |
| database | `src/db.rs` | redb 元数据、队列、事件、日志 |
| db log sink | `src/db_log.rs` | bounded queue + 单独线程写 redb 日志 |
| service/admin | `src/service.rs`, `src/admin/*` | Windows service、健康检查、管理页/API |
| packaging | `scripts/v4_package.ps1` | 生成已签名部署包和 zip |

## 3. 主打印链路

```mermaid
flowchart TD
    A["业务程序 / Windows 应用"] --> B["PrintDog V4 打印队列"]
    B --> C["Windows Spooler / PrintFilterPipelineSvc"]
    C --> D["PDFRenderFilter.dll<br/>Microsoft XPS -> PDF"]
    D --> E["printdog_filter.dll<br/>PrintDog PDF Capture Filter"]
    E --> F["Named Pipe<br/>\\\\.\\pipe\\printdog\\spool\\v1"]
    F --> G["printdog.exe daemon<br/>pipe acceptor"]
    G --> H{"capture.pdf_dir<br/>是否配置"}
    H -- yes --> I["业务目录平铺 PDF<br/>并记录 completed capture job"]
    H -- no --> J["C:\\printdog\\files\\jobs\\job_*\\document.pdf"]
    J --> K["redb job/event/queue"]
    K --> L["worker dry-run/system/command print"]
    K --> M["webhook / admin / API"]
```

详细步骤：

1. 应用选择 `PrintDog V4` 打印。
2. Windows spooler 把打印内容交给 v4 pipeline，输入格式是 XPS/OpenXPS。
3. `PDFRenderFilter.dll` 先运行，把 XPS/OpenXPS 转成 PDF。
4. `printdog_filter.dll` 作为第二个 filter 读取 `IPrintReadStream`。
5. 当前正常路径下，filter 输入头是 `%PDF-`，因此直接走 `pdf-passthrough`，不会调用 MuPDF/PDFium 旧 XPS 后端。
6. filter 生成 ticket JSON，包含 job UUID、文档名、纸张/方向等能拿到的元数据。
7. filter 通过 named pipe 写 frame：
   - header：版本、flags、ticket 长度、PDF 长度
   - ticket JSON
   - PDF bytes
   - trailer
8. daemon 的 pipe acceptor 接收 frame。
9. 如果配置了 `[capture].pdf_dir`，daemon 直接把 PDF 写到业务目录，并记录 completed capture job。
10. 如果没有配置 `[capture].pdf_dir`，daemon 写入内部 job 目录并入 redb 队列，再由 worker 后续处理。

## 4. v4 driver pipeline 配置

当前 `driver/inf/PrintDog-pipelineconfig.xml` 的核心顺序是：

```xml
<Filter dll="PDFRenderFilter.dll" clsid="{CD087E95-A362-4A50-B233-20DC89DED268}" name="Microsoft XPS to PDF">
  <Input guid="{b8cf8530-5562-47c4-ab67-b1f69ecf961e}" comment="IID_IXpsDocumentProvider" />
  <Output guid="{65bb7f1b-371e-4571-8ac7-912f510c1a38}" comment="IID_IPrintWriteStream" />
</Filter>

<Filter dll="printdog_filter.dll" clsid="{B9B9C5D3-7E2A-4F1D-8C6B-2A1D8E3F4C5B}" name="PrintDog PDF Capture Filter">
  <Input guid="{4d47a67c-66cc-4430-850e-daf466fe5bc4}" comment="IID_IPrintReadStream" />
  <Output guid="{65bb7f1b-371e-4571-8ac7-912f510c1a38}" comment="IID_IPrintWriteStream" />
</Filter>
```

`PrintDog-manifest.ini` 同时声明：

```ini
RequiredFiles=PDFRenderFilter.dll

[DriverRender]
OutputFormat=application/pdf
XpsFormat=OpenXPS
```

含义：

- PrintDog 不分发 `PDFRenderFilter.dll`，只要求目标 Windows 环境里有这个 in-box filter。
- pipeline 第一个 filter 输出 PDF stream。
- PrintDog filter 的输入接口是 `IPrintReadStream`，读取到的是 PDF bytes。
- 旧的 MuPDF/PDFium XPS 转 PDF 后端仍保留在代码中用于回归/实验，但默认部署包不再 staged MuPDF，也不会在正常链路调用。

## 5. printdog_filter.dll 内部链路

`printdog_filter.dll` 是同步 COM DLL，由 Windows `PrintFilterPipelineSvc.exe` 加载。它不在 tokio runtime 内。

核心流程：

1. COM 初始化入口在 `driver/filter/src/com_filter.rs`。
2. `StartOperation` 从 property bag/communicator 取得输入输出 stream。
3. 调用 `PrintDogFilter::run_with_document_name`。
4. 读取完整输入流到内存并计算大小/hash。
5. 如果输入是 `%PDF-`：
   - 走 `render_pdf_passthrough`
   - 统计 PDF 页数
   - `backend_name = pdf-passthrough`
   - 不解析 XPS，不调用 MuPDF/PDFium
6. 写诊断文件：
   - PDFRenderFilter 链路：`input.pdf`
   - 旧 XPS 后端链路：`input.xps`
   - ticket：`ticket.json`
7. 连接 daemon named pipe。
8. 写 PDF frame。
9. 另开一个 LOG frame，把 filter 各阶段耗时传给 daemon。

## 6. Named pipe wire 协议

daemon 监听：

```text
\\.\pipe\printdog\spool\v1
```

协议由 `crates/printdog-wire` 定义。普通打印 frame 包含：

```text
FrameHeader
ticket_json
pdf_bytes
FrameTrailer
```

特殊 flags：

- `ABORT`：filter 主动报告失败原因，不带 PDF body。
- `LOG`：filter 发送结构化 timing log，不带 PDF body，ticket 部分承载 log JSON。

daemon 侧 `src/sources/pipe/acceptor.rs` 分支处理：

- `ABORT`：返回 aborted outcome。
- `LOG`：解析 log JSON，丢给 `db_log::enqueue`。
- 普通 frame：读取 ticket 和 PDF，进入 capture-only 或 job 入队链路。

## 7. daemon 入队链路

daemon 由 `printdog.exe` 运行，可作为 Windows service 启动。默认安装路径：

```text
C:\printdog
```

关键目录：

```text
C:\printdog\printdog.toml
C:\printdog\data\printdog.redb
C:\printdog\files\jobs\job_<id>\document.pdf
C:\printdog\logs\filter\diagnostics\<job_uuid>\input.pdf
C:\printdog\logs\filter\diagnostics\<job_uuid>\ticket.json
```

普通 job 链路：

1. pipe acceptor 校验 PDF frame。
2. 解析 ticket。
3. 写 `files/jobs/job_<id>/document.pdf`。
4. 写 `metadata.json`。
5. 通过 `JobService` 创建 redb job。
6. worker 根据 `[print].mode` 执行：
   - `dry-run`：只模拟完成。
   - `system`：调用系统打印。
   - `command`：调用配置的外部命令。
7. job 状态变化写 redb event。
8. 如配置 webhook，进入 webhook outbox。

capture-only 链路：

1. 如果 `[capture].pdf_dir` 非空，pipe acceptor 不创建内部 PDF 存储 job。
2. PDF 直接写到业务目录。
3. redb 只记录 capture job 元数据和 completed 状态。
4. 用于业务系统只需要“拿到转换后的 PDF 文件”的场景。

## 8. 日志与诊断链路

日志分三类：

1. daemon tracing 日志
2. filter timing LOG frame
3. filter 诊断落盘文件

redb 日志落库路径：

```mermaid
flowchart LR
    A["daemon tracing event"] --> C["db_log::enqueue"]
    B["filter LOG frame"] --> C
    C --> D["bounded sync_channel<br/>capacity 8192"]
    D --> E["single writer thread"]
    E --> F["redb logs table"]
    D -- full --> G["drop record<br/>DROPPED_LOG_RECORDS + 1"]
```

设计点：

- redb 写事务是同步 fsync，不能跑在 tokio worker 热路径上。
- `db_log` 使用单独 std thread 串行写 redb。
- 队列是有界 `sync_channel(8192)`。
- producer 使用 `try_send`，满了丢日志并计数，不阻塞打印链路。
- filter 诊断文件由 `printdog_filter.dll` 自己写到 `[capture].log_dir` 下，`retention_days > 0` 才会采样每任务输入包。

## 9. 部署包链路

开发机打包：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_package.ps1
```

产物：

```text
target\dist\printdog-v4-deploy\
target\dist\printdog-v4-deploy.zip
```

部署包包含：

- `printdog.exe`
- `driver\printdog_filter.dll`
- `driver\pdfium.dll`
- `driver\inf\PrintDog.inf`
- `driver\inf\PrintDog-manifest.ini`
- `driver\inf\PrintDog-pipelineconfig.xml`
- `driver\PrintDog.cat`
- `driver\PrintDog-cert.cer`
- `scripts\v4_deploy.ps1`
- `scripts\v4_dev_install.ps1`
- `scripts\v4_dev_uninstall.ps1`

默认不包含：

- `mutool.exe`
- Microsoft `PDFRenderFilter.dll`

安装入口：

```text
INSTALL.cmd
```

安装脚本会：

1. 校验签名清单。
2. 信任测试证书。
3. 安装 v4 driver package。
4. 创建 `PrintDog V4` 打印队列。
5. 安装/启动 `PrintDog` Windows service。
6. 写/修复 `C:\printdog\printdog.toml`。
7. 设置 `PRINTDOG_CONFIG`。
8. 授权 LocalService 读取配置和写诊断目录。
9. 重启 spooler，让 filter 读取新配置。

## 10. 环境支持边界

推荐支持：

- Windows 10/11 x64
- Windows Server 2016/2019/2022/2025

能力探测后可支持：

- Windows Server 2012/2012 R2
- 前提是系统存在 `PDFRenderFilter.dll`，Microsoft Print to PDF 能正常输出 PDF，且 PrintDog smoke test 通过。

不支持当前 v4 链路：

- Windows Server 2008/2008 R2
- 原因：不满足 v4 print driver model 的基础要求。

安装前关键预检：

```powershell
Get-ChildItem "C:\Windows\System32\DriverStore\FileRepository" `
  -Recurse -Filter PDFRenderFilter.dll -ErrorAction SilentlyContinue |
  Select-Object -First 1
```

## 11. 快速排查入口

确认 driver pipeline：

```powershell
Get-Printer -Name "PrintDog V4"
Get-PrinterDriver -Name "PrintDog Virtual Printer" | Format-List *
```

确认 daemon：

```powershell
Invoke-RestMethod http://127.0.0.1:631/health
Get-Service PrintDog
```

确认 PDFRenderFilter 链路：

```powershell
Get-ChildItem C:\printdog\logs\filter\diagnostics -Recurse -Filter input.pdf |
  Sort-Object LastWriteTime -Descending |
  Select-Object -First 1
```

如果诊断输入是 `input.pdf` 且文件头是 `%PDF-1.7`，说明：

```text
PDFRenderFilter.dll 已经成功运行，printdog_filter.dll 捕获的是 PDF。
```

如果看到 `input.xps`，说明当前不是默认 PDFRenderFilter 主链路，或正在走旧 XPS 后端/实验路径。

## 12. 当前关键设计决策

- 生产主链路使用 Windows `PDFRenderFilter.dll`，不再依赖 MuPDF 做 XPS 转 PDF。
- PrintDog 不分发 Microsoft DLL，只通过 v4 driver manifest 声明依赖。
- `printdog_filter.dll` 收到 PDF 后直接 passthrough，避免二次转换带来的版式风险。
- filter LOG frame 不在 tokio worker 上同步写 redb，而是进入 bounded `db_log` 队列。
- `capture.pdf_dir` 用于业务系统要“转换后 PDF 文件”的场景；不配置时使用内部 job 存储和 worker 队列。
- 诊断默认关闭（`retention_days = 0`）；临时排查时可改成 `7` 采样 `input.pdf/input.xps/ticket.json`，结束后改回 `0`。
