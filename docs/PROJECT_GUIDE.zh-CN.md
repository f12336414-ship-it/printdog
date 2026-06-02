# PrintDog 项目说明

PrintDog 是一个以 PDF 为核心的轻量打印服务。它把“接收打印任务、持久化任务、调用打印后端、记录完成状态、发送回调通知”这些步骤放到一个 Rust daemon 里，同时提供 Windows v4 虚拟打印机链路，让桌面应用可以像打印到普通打印机一样把文档交给 PrintDog。

## 项目能做什么

- 通过 REST API 提交 PDF 打印任务。
- 通过本地文件路径快速提交已经在服务器上的 PDF。
- 通过 Windows v4 虚拟打印机接收应用打印输出。
- 使用 redb 保存任务、事件、日志和 durable queue。
- 支持 capture-only 模式，把 Windows 打印链路生成的 PDF 平铺输出到业务目录。
- 支持全局 webhook，在任务完成、失败、取消等终态时推送通知。
- 提供本机 admin 页面和 CLI，便于查看任务、日志和配置。

## 目录结构

- `src/`：主服务代码，包含 API、CLI、配置、数据库、队列、worker、webhook、Windows named pipe 接收器和 admin 后端。
- `crates/printdog-wire/`：filter 和 daemon 之间共享的 wire 协议与 ticket 结构。
- `driver/filter/`：Windows v4 print filter DLL 的 Rust 代码，负责接收打印管线输入、转换或透传 PDF，并写入 daemon 的 named pipe。
- `driver/inf/`：Windows v4 驱动安装需要的 INF、pipeline config、manifest 等文件。
- `scripts/`：开发、打包、部署、卸载、端到端测试和依赖下载脚本。
- `packaging/`：面向 Windows 安装包的生产安装、卸载和测试脚本。
- `docs/`：架构、部署、测试、排障和当前链路说明。
- `callbackTest/`：.NET 6 webhook 接收示例和解析测试，用于验证 PrintDog 的回调推送。
- `target/`：Cargo 构建产物和临时测试产物，不属于源码提交内容。

## 快速启动 daemon

复制示例配置，然后启动服务：

```powershell
Copy-Item .\printdog.example.toml .\printdog.toml
cargo run -- serve --config .\printdog.toml
```

另开一个终端验证：

```powershell
cargo run -- health
cargo run -- submit .\sample.pdf --printer default --name sample-job
cargo run -- jobs
```

默认示例配置使用 `print.mode = "dry-run"`，适合先验证服务、队列和数据库，不会立刻调用真实打印机。

## 本地文件提交

如果 PDF 已经在 PrintDog 所在机器上，可以启用 `[local_file]` 后使用 `submit-path`，避免 HTTP 上传大文件：

```toml
[local_file]
enabled = true
allowed_roots = ["D:/PrintDogInput"]
```

```powershell
cargo run -- submit-path D:\PrintDogInput\a.pdf --printer default --name local-fast
```

## Windows v4 虚拟打印机链路

Windows v4 链路由 `printdog_filter.dll` 和 daemon named pipe 组成：

1. 应用选择 PrintDog v4 打印机。
2. Windows 打印管线把文档交给 `printdog_filter.dll`。
3. filter 使用 Windows `PDFRenderFilter.dll` 生成或透传 PDF。
4. filter 通过 `\\.\pipe\printdog\spool\v1` 把 PDF 和 ticket 发给 daemon。
5. daemon 写入内部任务存储，或在配置了 `[capture].pdf_dir` 时直接写入业务目录。

开发机安装：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_deploy.ps1
```

仅打包部署包：

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_package.ps1
```

生成的部署包在 `target\dist\printdog-v4-deploy.zip`。

## capture-only 输出

当配置了 `[capture].pdf_dir`，daemon 会把从 Windows 打印链路来的 PDF 直接写到业务目录，并把任务记录为 `completed`：

```toml
[capture]
pdf_dir = "D:/PrintDogOut"
log_dir = "C:/printdog/logs/filter"
retention_days = 0
log_level = "error"
```

注意：

- `pdf_dir` 是业务 PDF 输出目录。
- `log_dir` 是 filter 日志和诊断目录。
- 不要把 `pdf_dir` 和 `log_dir` 指向同一个目录。
- `retention_days = 0` 表示不采样每次打印的 `input.pdf/input.xps/ticket.json`。
- 临时排查转换问题时，可以把 `retention_days` 改成大于 0，再重启 Print Spooler。

## webhook 回调

全局回调配置：

```toml
[webhook]
url = "http://127.0.0.1:5005/printdog/callback"
signing_secret = "printdog-test-secret"
```

启动示例接收端：

```powershell
$env:Callback__SigningSecret = "printdog-test-secret"
dotnet run --project .\callbackTest\CallbackTest.Api\CallbackTest.Api.csproj --urls http://127.0.0.1:5005
```

运行回调解析测试：

```powershell
dotnet run --project .\callbackTest\CallbackTest.Tests\CallbackTest.Tests.csproj
```

## 常用测试

```powershell
cargo fmt
cargo test --workspace
cargo build --release
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_full_e2e.ps1 -SkipSanity -SkipInstall
```

Windows 驱动/filter 包不在默认 workspace members 内，单独测试时使用：

```powershell
cargo test -p printdog-filter
```

## 公开仓库注意事项

- 不提交 `target/`、`.codegraph/`、`.claude/`、`.vs/`、`bin/`、`obj/`。
- 不提交本机 `printdog.toml`，公开配置请使用 `printdog.example.toml`。
- 不提交真实 token、业务目录私密路径、生产日志或诊断输入包。
- Windows 测试签名证书和正式 WHQL/EV 签名流程应按部署环境单独处理。

