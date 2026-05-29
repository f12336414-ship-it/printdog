# printdog 打包和部署

本文档覆盖 V1 的单机部署方式：一个 `printdog` binary、SQLite 元数据、本地文件存储、后台 worker 和可选 webhook。

## 运行环境

- Rust 1.92 或更新版本，用于源码构建。
- Windows 构建需要安装 Visual Studio Build Tools，并勾选 “Desktop development with C++”。
- Linux/macOS 如果使用 `print.mode = "system"`，需要系统可用的 `lp`/CUPS。
- Windows 如果使用 `print.mode = "system"`，会调用系统默认的打印动作；生产环境更推荐配置 `print.command`。

## 本地打包

```bash
cargo fmt -- --check
cargo test
cargo build --release
```

构建产物位置：

- Windows: `target/release/printdog.exe`
- Linux/macOS: `target/release/printdog`

如果只想检查发布包会包含哪些文件：

```bash
cargo package --list
```

## 配置

复制样例配置：

```bash
cp printdog.example.toml printdog.toml
```

Windows PowerShell：

```powershell
Copy-Item printdog.example.toml printdog.toml
```

上传上限由 `[server].body_limit_bytes` 控制，样例配置默认是 `536870912` 字节，也就是 512 MiB。PDF 会流式写入本地文件，不会整份读进内存；如果现场经常打印更大的图纸或扫描件，可以按磁盘容量、反向代理限制和打印机处理能力继续调高。

数据库和 PDF 存储位置由服务端配置统一决定，客户端只提交文件内容和任务元数据，不参与选择服务器文件路径：

```toml
[database]
driver = "sqlite"
path = "data/printdog.db"

[storage]
driver = "local"
path = "data/files"
```

首次启动建议保留：

```toml
[print]
mode = "dry-run"
```

确认 API、存储和队列正常后，再切换到真实打印：

```toml
[print]
mode = "system"
```

或使用显式命令：

```toml
[print]
mode = "command"

[print.command]
program = "lp"
args = ["-d", "{printer}", "{file}", "--job-id", "{job_id}"]
```

`{file}` 会替换为上传后的文件路径，`{printer}` 会替换为任务指定的打印机名，`{job_id}`、`{name}`、`{original_filename}` 也可用于外部桥程序。命令以 program/args 形式执行，不经过 shell。

## IPP 虚拟打印机入口

方案 B 使用 Windows 内置的 Microsoft IPP Class Driver，把 printdog 暴露成一个 IPP 网络打印机。启用后，Windows 可以添加 `ipp://127.0.0.1:8642/ipp/printdog`，应用或 COM 组件只需要打印到系统里的 `PrintDog` 打印机。

```toml
[ipp]
enabled = true
printer_name = "PrintDog"
printer_uuid = "urn:uuid:35d5d45c-6f2d-4f90-9496-9bb05189a342"
printer_info = "PrintDog Virtual IPP Printer"
printer_make_and_model = "PrintDog IPP Virtual Printer"
uri_path = "/ipp/printdog"
target_printer = "default"
document_formats = ["application/pdf", "image/pwg-raster", "image/jpeg"]
```

添加打印机示例：

```powershell
Add-Printer -IppURL "ipp://127.0.0.1:8642/ipp/printdog"
```

旧版 Windows 的 `Add-Printer` 可能没有 `-IppURL` 参数。Windows 安装包里的 `install.ps1` 已经做了兼容分支，会依次尝试 `Add-Printer -IppURL`、`Internet Port + Microsoft IPP Class Driver` 和 `printui.dll + Microsoft IPP Class Driver`。现场排障时可以用 `-PrinterInstallMethod internet-port` 强制走旧系统路径。生产部署建议优先使用安装包，不要手工复制单条命令。

Windows 会忽略 `Add-Printer -Name`，打印机名称由 IPP 属性里的 `printer-name` 决定。当前 IPP 入口支持 `Get-Printer-Attributes`、`Validate-Job`、`Print-Job`、`Create-Job`、`Send-Document`、`Get-Job-Attributes`、`Get-Jobs` 和 `Cancel-Job`。
`printer_uuid` 是 Windows 识别设备身份的稳定 ID，生产环境应固定不变；测试环境频繁删除重装同名打印机时可以换一个 UUID，避免 Windows WSD/IPP 缓存复用旧设备身份。

## 目录布局

默认数据目录如下：

```text
data/
  printdog.db
  files/
    jobs/
      job_xxx/
        input.pdf
        metadata.json
    tmp/
```

生产部署时应备份整个 `data/` 目录。SQLite 数据库和 `files/jobs/` 里的 PDF 是一组数据，恢复时需要保持一致。

## 生产安全

内网试运行可以保持默认无鉴权。只要服务暴露给其他机器，就应开启 API token：

```toml
[security]
require_auth = true
api_token = "replace-with-a-long-random-token"

[client]
api_url = "http://127.0.0.1:8642"
api_token = "replace-with-a-long-random-token"
```

也可以通过环境变量设置：

```bash
export PRINTDOG_REQUIRE_AUTH=true
export PRINTDOG_API_TOKEN='replace-with-a-long-random-token'
```

受保护接口支持 `Authorization: Bearer <token>` 和 `x-api-key: <token>`。`/health` 保持未鉴权，便于进程和负载均衡健康检查。

V1 不再启用 permissive CORS。除非后续增加 Web UI，否则生产环境不需要跨域访问。

## 启动服务

```bash
./printdog serve --config printdog.toml
```

Windows：

```powershell
.\printdog.exe serve --config .\printdog.toml
```

健康检查：

```bash
curl http://127.0.0.1:8642/health
```

CLI 也可直接访问服务：

```bash
printdog --api-url http://127.0.0.1:8642 health
printdog --api-token "$PRINTDOG_API_TOKEN" submit ./a.pdf --printer default --name invoice-001
printdog --api-token "$PRINTDOG_API_TOKEN" jobs
```

## webhook outbox

任务进入 `completed`、`failed` 或 `canceled` 后，webhook 会先写入 SQLite `webhook_outbox`，再由后台投递 worker 发送。服务重启后，未送达的 pending webhook 会继续投递。每次投递尝试会写入 `webhook_deliveries`。

```toml
[webhook]
url = "https://example.com/printdog/webhook"
timeout_secs = 10
max_attempts = 3
poll_interval_ms = 1000
batch_size = 16
```

## 保留期清理

维护任务默认开启，会清理超过保留期的终态任务及其本地 PDF 文件：

```toml
[maintenance]
enabled = true
retention_days = 30
cleanup_interval_secs = 3600
cleanup_batch_size = 100
```

清理前请确认 `data/` 已纳入备份策略。

## 环境变量覆盖

常用环境变量：

- `PRINTDOG_CONFIG`: 配置文件路径
- `PRINTDOG_HOST`: 监听地址
- `PRINTDOG_PORT`: 监听端口
- `PRINTDOG_BODY_LIMIT_BYTES`: 上传请求体大小上限，默认 512 MiB
- `PRINTDOG_DATA_DIR`: 同时设置数据库和文件存储根目录
- `PRINTDOG_DATABASE_PATH`: SQLite 文件路径
- `PRINTDOG_STORAGE_DIR`: 文件存储目录
- `PRINTDOG_API_URL`: CLI 默认服务地址
- `PRINTDOG_API_TOKEN`: 服务端和 CLI 共用的 API token
- `PRINTDOG_REQUIRE_AUTH`: 是否强制鉴权
- `PRINTDOG_PRINT_MODE`: `dry-run`、`system` 或 `command`
- `PRINTDOG_PRINT_COMMAND`: 简单兼容格式，例如 `lp -d {printer} {file}`，会按空白拆成 program/args，不经过 shell
- `PRINTDOG_PRINT_COMMAND_PROGRAM`: 自定义打印命令 program
- `PRINTDOG_PRINT_COMMAND_ARGS`: 自定义打印命令 args，推荐 JSON 数组，例如 `["-d","{printer}","{file}"]`
- `PRINTDOG_IPP_ENABLED`: 是否启用 IPP 虚拟打印机入口
- `PRINTDOG_IPP_PRINTER_NAME`: IPP 暴露给 Windows 的打印机名称
- `PRINTDOG_IPP_PRINTER_UUID`: IPP 暴露给 Windows 的稳定设备 UUID
- `PRINTDOG_IPP_TARGET_PRINTER`: IPP 打印任务进入 printdog 后使用的后端 printer 名称
- `PRINTDOG_WORKER_ENABLED`: 是否启用 worker
- `PRINTDOG_WEBHOOK_URL`: 默认 webhook 地址
- `PRINTDOG_WEBHOOK_POLL_INTERVAL_MS`: webhook outbox 轮询间隔
- `PRINTDOG_WEBHOOK_BATCH_SIZE`: webhook outbox 每批处理数量
- `PRINTDOG_MAINTENANCE_ENABLED`: 是否启用保留期清理
- `PRINTDOG_RETENTION_DAYS`: 终态任务保留天数
- `PRINTDOG_CLEANUP_INTERVAL_SECS`: 清理任务运行间隔

## systemd 示例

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

部署步骤：

```bash
sudo mkdir -p /opt/printdog
sudo cp target/release/printdog /opt/printdog/
sudo cp printdog.example.toml /opt/printdog/printdog.toml
sudo cp printdog.service /etc/systemd/system/printdog.service
sudo systemctl daemon-reload
sudo systemctl enable --now printdog
```

## Windows 服务

printdog 内置 Windows 服务安装器，`printdog service` 子命令直接对接 Windows
服务控制管理器（SCM），无需 NSSM 或计划任务：

```powershell
printdog.exe service install --config C:\printdog\printdog.toml
printdog.exe service start
printdog.exe service status
printdog.exe service restart
printdog.exe service stop
printdog.exe service uninstall
```

`service install` 注册的服务名为 `PrintDog`：开机自启（Automatic）、以
LocalSystem 账户运行、不依赖 Print Spooler、崩溃后自动重启。`install --config`
写入的是配置文件的绝对路径，服务以 system32 为默认工作目录也能找到它。

`packaging/windows/install.ps1` 和 `scripts/v4_dev_install.ps1` 两条安装脚本
都会自动调用 `service install` + `service start`，无需手动执行上面的命令。

配置不支持热加载：改完 `printdog.toml` 后，`printdog.exe service restart`
干净停再起、重新读取配置即可生效。

服务模式没有控制台，运行日志按天滚动写到 `<安装目录>\logs\printdog.log.<date>`。

请确保运行账号（默认 LocalSystem）有以下权限：

- 读取 `printdog.toml`
- 读写 `data/`
- 调用目标打印机或打印命令
- 访问 webhook 目标网络

## 升级和恢复

1. 停止服务。
2. 备份 `data/` 和当前 binary。
3. 替换 binary。
4. 启动服务。

服务启动时会恢复超时的 `processing`、`dispatching`、`printing` 任务，将其重新放回队列。已经完成、失败或取消的任务不会自动重跑。

## 发布前检查清单

- `cargo fmt -- --check` 通过。
- `cargo test` 通过。
- `printdog.toml` 中真实打印机已配置。
- 生产暴露前已设置 `security.require_auth = true` 和高强度 `api_token`。
- 首次生产运行前已用 `dry-run` 提交 PDF 验证 API、SQLite 和文件存储。
- `data/` 已纳入备份。
- webhook 目标可访问，并已确认 outbox 和失败投递记录会写入数据库。
- 保留期清理策略符合业务审计要求。
