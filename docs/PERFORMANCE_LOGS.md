# PrintDog 性能日志说明

本文件用于分析“Windows 虚拟打印机 -> PrintDog IPP/API -> 本地落盘 -> 入库 -> worker 打印”的耗时瓶颈。

## 启用日志

默认日志级别包含 `printdog=info` 时会输出性能日志。生产环境如果只开了 `warn`，需要临时调高：

```powershell
$env:RUST_LOG = "printdog=info,tower_http=warn"
```

服务运行时日志按天滚动写在（文件名带日期后缀）：

```text
C:\printdog\logs\printdog.log.<date>
```

筛选性能日志（取最新一个日志文件）：

```powershell
Get-Content (Get-ChildItem C:\printdog\logs\printdog.log* |
    Sort-Object LastWriteTime -Descending | Select-Object -First 1) -Tail 500 |
  Select-String "perf "
```

## 日志点

`perf api.upload_file`

REST API 上传文件写入临时文件的耗时。重点看：

- `size_bytes`：上传文件大小。
- `duration_ms`：multipart 文件流写入临时文件耗时。

`perf api.create_job`

REST API 请求从进入 handler 到 job 创建完成的总耗时。重点看：

- `duration_ms`：API 总耗时。
- `idempotent`：是否幂等重放。

`perf ipp.read_body`

IPP 请求体读取、解析属性头、将文档流写入临时文件的耗时。重点看：

- `operation_id`：IPP 操作码。`2` 是 Print-Job，`5` 是 Create-Job，`6` 是 Send-Document。
- `attribute_bytes`：IPP 属性区大小。
- `document_bytes`：实际文档字节数。
- `duration_ms`：Windows 到 PrintDog 接收落盘耗时。

`perf ipp.print_job` / `perf ipp.send_document`

IPP 文档落盘后创建 PrintDog job 的耗时。重点看：

- `create_job_ms`：从上传对象进入 JobService 到数据库 job 可见的耗时。

`perf job.create`

JobService 内部分段耗时。重点看：

- `ensure_layout_ms`：创建/确认存储目录。
- `validate_ms`：文件、printer、格式等基础校验。
- `printer_check_ms`：校验 printer 是否已配置且启用。
- `idempotency_check_ms`：幂等 key 查询。
- `persist_ms`：临时文件移动/复制到 job 目录并写 metadata。
- `db_create_ms`：写 jobs、events 等数据库记录。
- `total_ms`：JobService 总耗时。

`perf worker.tick`

worker 查询 queued job 的耗时。重点看：

- `queued_count`：本轮拿到的 job 数量。
- `db_query_ms`：查询队列耗时。

`perf worker.claim`

worker claim 到单个 job 时的等待时间。重点看：

- `queue_wait_ms`：job 从 queued 到 worker claim 的等待时间。这个值如果接近旧的 `poll_interval_ms`，说明被轮询等待拖慢；新版本已在创建 job 后主动唤醒 worker。
- `since_created_ms`：从 job 创建到被 claim 的总时间。

`perf print.dispatch`

实际打印分发耗时。重点看：

- `print_mode`：`dry-run`、`system` 或 `command`。
- `duration_ms`：执行打印逻辑耗时。如果这里很高，瓶颈在真实打印程序或 Windows 关联打印。

注意：`dry-run` 默认不再加入人为延迟。如果需要模拟慢打印，可以在 `[print]` 中设置 `dry_run_delay_ms`，或通过环境变量 `PRINTDOG_DRY_RUN_DELAY_MS` 设置。

`perf worker.process`

worker 处理 job 的总耗时。重点看：

- `print_dispatch_ms`：打印分发阶段耗时。
- `total_process_ms`：worker claim 后到完成/失败的耗时。
- `total_since_created_ms`：job 创建后到最终状态的总耗时。

## 判断瓶颈

- `perf ipp.read_body.duration_ms` 高：慢在 Windows 打印栈到 PrintDog 的传输/渲染，常见于 PWG Raster 或大图。
- `perf job.create.persist_ms` 高：慢在磁盘写入或杀毒软件扫描。
- `perf job.create.db_create_ms` 高：慢在 SQLite 写入、锁等待或磁盘。
- `perf worker.claim.queue_wait_ms` 高：慢在排队或 worker 未及时唤醒。
- `perf print.dispatch.duration_ms` 高：慢在实际打印命令、系统关联程序、物理打印机或后端转换。
- `perf worker.process.total_since_created_ms` 高但前面都低：通常是 webhook、重试、打印失败恢复或外部程序阻塞。
