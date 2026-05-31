# printdog 打包和部署

本文覆盖单机部署：一个 `printdog` daemon、redb 元数据/队列、本地文件存储、worker、REST API、可选 webhook，以及 Windows v4 虚拟打印机入口。

## 构建

```bash
cargo fmt --all -- --check
cargo test --workspace
cargo build --release
```

Windows v4 driver 包还需要 filter DLL：

```powershell
cargo build --release -p printdog-filter
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\fetch_pdfium.ps1
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\package-windows.ps1 -SkipBuild
```

## 基础配置

从示例开始：

```bash
cp printdog.example.toml printdog.toml
```

首启建议保持：

```toml
[print]
mode = "dry-run"
```

验证 job 能创建、落盘、完成后，再切到系统打印或命令桥：

```toml
[print]
mode = "system"
```

或：

```toml
[print]
mode = "command"

[print.command]
program = "lp"
args = ["-d", "{printer}", "{file}", "--job-id", "{job_id}"]
```

## Windows v4 虚拟打印机

Windows 系统打印入口是 v4 driver + named pipe，不再暴露 IPP endpoint。

安装包入口：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\install.ps1 -ForceConfig
```

核心配置：

```toml
[server]
host = "127.0.0.1"
port = 631

[pipe]
enabled = true
name_prefix = "\\\\.\\pipe\\printdog\\spool"
target_printer = "default"
```

链路：

```text
Windows app -> PrintDog V4 printer -> printdog_filter.dll
  -> \\.\pipe\printdog\spool\v1 -> printdog daemon
  -> storage/redb -> worker -> completed/printed
```

验证：

```powershell
C:\printdog\printdog.exe driver doctor --printer-name "PrintDog V4"
.\print-test.ps1 -InstallDir "C:\printdog" -PrinterName "PrintDog V4"
```

## Linux / CUPS 兼容方向

daemon 侧保持 source 解耦：REST、local-file、Windows pipe 都只负责把输入适配成 `PendingJobUpload` 并调用 `JobService::create_job`。后续 Linux/CUPS 应新增独立 source/adapter，而不是复用 Windows pipe 配置。

建议原则：

- Linux 桌面/服务器打印入口优先用 CUPS source 或平台命令 source
- source 自己拥有路由配置，例如 `target_printer`
- job 创建、存储、队列、worker、webhook 不感知来源

## 本地文件快速入队

业务系统已经把文件写到 PrintDog 机器上时，优先用 `submit-path`，绕开 Windows 打印栈：

```toml
[local_file]
enabled = true
allowed_roots = ["C:/printdog/inbox"]
```

```powershell
C:\printdog\printdog.exe --config C:\printdog\printdog.toml submit-path `
  C:\printdog\inbox\a.pdf `
  --printer default `
  --name a-fast
```

## 安全

只在本机 v4 链路试运行时可以保持 `server.host = "127.0.0.1"` 和 `security.require_auth = false`。只要 REST API 暴露给局域网或代理，就开启 token：

```toml
[security]
require_auth = true
api_token = "replace-with-a-long-random-token"

[client]
api_url = "http://127.0.0.1:631"
api_token = "replace-with-a-long-random-token"
```

Webhook 建议配置签名密钥：

```toml
[webhook]
url = "https://example.com/printdog/webhook"
signing_secret = "replace-with-a-long-random-secret"
```

## 服务

Windows：

```powershell
printdog.exe service install --config C:\printdog\printdog.toml
printdog.exe service start
printdog.exe service status
printdog.exe service restart
printdog.exe service stop
printdog.exe service uninstall
```

Linux systemd 示例：

```ini
[Unit]
Description=printdog print server
After=network.target

[Service]
Type=simple
WorkingDirectory=/opt/printdog
ExecStart=/opt/printdog/printdog serve --config /opt/printdog/printdog.toml
Restart=on-failure
RestartSec=5
Environment=RUST_LOG=printdog=info,tower_http=info

[Install]
WantedBy=multi-user.target
```

## 环境变量

常用覆盖：

- `PRINTDOG_CONFIG`
- `PRINTDOG_HOST`
- `PRINTDOG_PORT`
- `PRINTDOG_BODY_LIMIT_BYTES`
- `PRINTDOG_DATA_DIR`
- `PRINTDOG_DATABASE_PATH`
- `PRINTDOG_STORAGE_DIR`
- `PRINTDOG_API_URL`
- `PRINTDOG_API_TOKEN`
- `PRINTDOG_REQUIRE_AUTH`
- `PRINTDOG_PRINT_MODE`
- `PRINTDOG_PRINT_COMMAND`
- `PRINTDOG_PRINT_COMMAND_PROGRAM`
- `PRINTDOG_PRINT_COMMAND_ARGS`
- `PRINTDOG_PIPE_ENABLED`
- `PRINTDOG_PIPE_NAME_PREFIX`
- `PRINTDOG_PIPE_TARGET_PRINTER`
- `PRINTDOG_PIPE_MAX_PDF_BYTES`
- `PRINTDOG_MAX_INFLIGHT_UPLOADS`
- `PRINTDOG_MAX_CONCURRENT_PIPE_ACCEPTS`
- `PRINTDOG_MAX_CONCURRENT_JOBS`
- `PRINTDOG_WORKER_ENABLED`
- `PRINTDOG_WEBHOOK_URL`
- `PRINTDOG_WEBHOOK_SIGNING_SECRET`
- `PRINTDOG_MAINTENANCE_ENABLED`

`PRINTDOG_IPP_TARGET_PRINTER` 只作为旧配置迁移兼容读取；新部署请改用 `PRINTDOG_PIPE_TARGET_PRINTER`。IPP 服务入口和 `/ipp/printdog` 路由已经移除。

## 数据与升级

默认布局：

```text
data/
  printdog.redb
  files/
    jobs/
    tmp/
```

升级前备份 redb 和 `files/jobs/`。它们是一组数据，恢复时需要保持一致。
