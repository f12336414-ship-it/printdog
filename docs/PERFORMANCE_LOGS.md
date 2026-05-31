# PrintDog 性能日志速查

本文用于分析 “Windows v4 printer -> filter -> named pipe -> daemon -> storage/redb -> worker” 的耗时。

## 链路阶段

```text
Windows app / spooler
  -> printdog_filter.dll render
  -> pipe write
  -> daemon pipe accept/read
  -> job.create
  -> worker.claim
  -> print.dispatch
  -> webhook.delivery
```

## 关键事件

`perf pipe.connection`

v4 filter 到 daemon named pipe 的连接耗时。重点看：

- `duration_ms`
- `pipe_name`
- `job_id`

`perf pipe.job_received`

daemon 收到完整 pipe frame、解析 ticket、写入临时文件的耗时。重点看：

- `pdf_bytes`
- `ticket_bytes`
- `duration_ms`

`perf job.create`

从 source upload 进入 `JobService::create_job` 到 job 入库/入队完成。重点看：

- `job_id`
- `printer`
- `duration_ms`

`perf worker.claim`

worker 从队列 claim job 并推进状态机的耗时。重点看：

- `job_id`
- `attempt`
- `duration_ms`

`perf print.dispatch`

调用系统打印或外部 print command 的耗时。重点看：

- `mode`
- `printer`
- `exit_status`
- `duration_ms`

`perf webhook.delivery`

outbox 投递耗时。重点看：

- `status_code`
- `attempt`
- `duration_ms`

## 判读

- `pipe.connection` 高：daemon 未启动、pipe ACL、LocalService 权限、杀软拦截
- `pipe.job_received` 高：PDF 大、磁盘慢、ticket 过大、pipe backpressure
- `job.create` 高：redb 写入、storage 目录权限或磁盘 I/O
- `worker.claim` 高：worker 并发上限、队列积压、状态机重试
- `print.dispatch` 高：慢在真实打印机、系统默认打印动作或外部命令
- filter 日志高而 daemon 很低：慢在 Windows 应用渲染、spooler 或 XPS->PDF

## 常用命令

```powershell
Get-Content C:\printdog\logs\printdog.log.* -Tail 200
Get-ChildItem "$env:ProgramData\PrintDog\filter" -Filter "filter-*.log" |
  Sort-Object LastWriteTime -Descending |
  Select-Object -First 1 |
  Get-Content -Tail 200
C:\printdog\printdog.exe --config C:\printdog\printdog.toml jobs --limit 20
```
