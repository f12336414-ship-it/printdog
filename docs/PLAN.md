# printdog V1 Plan

## 目标

printdog 第一版先做轻量、稳定的服务端，不做虚拟打印机、不做桌面 UI、不强制安装外部数据库。

核心目标：

- 单机部署
- 单 binary
- 默认 redb
- 本地文件存储
- REST API 提交和查询任务
- CLI 提交、查询、取消、重试任务
- 后台 worker 异步处理打印任务
- 支持任务命名、状态查询、事件日志和 webhook 通知

## 架构

```text
CLI / API Client
  |
  v
Rust HTTP Server
  |
  v
redb
  |
  v
Local File Storage
  |
  v
Worker
  |
  v
Windows v4 / CUPS / Platform Print Command
```

## V1 模块

1. 配置系统
   - `printdog.toml`
   - 环境变量覆盖
   - 默认 redb + 本地存储
   - 预留 store、queue、storage driver 配置

2. HTTP API
   - 创建任务
   - 查询任务
   - 查询任务事件
   - 取消任务
   - 重试任务
   - 查询打印机
   - 健康检查

3. CLI
   ```bash
   printdog submit ./a.pdf --printer office-a --name "invoice-001"
   printdog jobs
   printdog job job_123
   printdog job job_123 --events
   printdog cancel job_123
   printdog retry job_123
   printdog printers
   printdog health
   ```

4. redb 数据层
   - `jobs`
   - `job_events`
   - `printers`
   - `job_attempts`
   - `webhook_deliveries`

5. 本地文件存储
   ```text
   data/
     printdog.redb
     files/
       jobs/
         job_123/
           input.pdf
           metadata.json
   ```

6. 持久化队列
   - redb jobs 记录作为默认队列
   - worker 后台领取 `queued` 任务
   - 同一台打印机默认串行
   - 不同打印机可并发
   - 失败任务支持重试

7. 打印适配
   - V1 优先支持 PDF
   - Linux/macOS 优先 CUPS 或平台打印命令
   - Windows 优先平台打印命令或 Windows Print Server
   - 后续再补虚拟打印机 Agent

8. 状态机
   ```text
   received
   stored
   queued
   processing
   dispatching
   printing
   completed
   failed
   canceled
   needs_attention
   ```

9. 通知
   - webhook 可配置
   - 完成、失败、取消时通知
   - webhook 失败可重试
   - 记录每次投递结果

10. 稳定性
    - 大文件流式写入
    - 服务重启后恢复 `queued` 和超时 `processing` 任务
    - 支持 idempotency key，避免重复提交
    - 每次状态变化写入事件日志
    - 日志输出到 stdout，后续可配置 file sink

## V1 不做

- 不做 Web UI
- 不做 IPP 虚拟打印机入口（已删除；Windows 走 v4 driver）
- 不做本地桌面 Agent
- 不做 Redis
- 不做 PostgreSQL/MySQL adapter
- 不做 S3/MinIO storage
- 不做 Office/Word 自动转换
- 不做复杂权限系统
- 不做多节点高可用

## 交付顺序

1. 项目骨架和配置加载
2. redb schema 和数据访问接口
3. 文件上传和任务创建 API
4. 后台 worker 消费队列
5. 基础打印适配
6. CLI
7. 状态事件和任务日志
8. webhook 通知
9. 失败重试、取消、重启恢复
10. 打包和部署文档

## 后续扩展

- Web 管理后台
- Linux/CUPS source
- 本地 Agent
- Hot Folder
- PostgreSQL/MySQL adapter
- Redis Streams queue
- S3/MinIO artifact storage
- 多租户和权限
- 设备级状态监控
- 多节点部署
