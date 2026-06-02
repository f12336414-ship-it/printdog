# PrintDog Project Guide

PrintDog is a lightweight PDF-first print service. It keeps job intake, durable storage, queueing, print dispatch, status tracking, logs, and webhook delivery inside a Rust daemon, and it also provides a Windows v4 virtual printer path so desktop applications can print into PrintDog like a normal printer.

## What It Does

- Accepts PDF jobs through a REST API.
- Accepts local-file jobs when the PDF already exists on the PrintDog machine.
- Receives output from a Windows v4 virtual printer.
- Uses redb for jobs, events, logs, and the durable queue.
- Supports capture-only mode, where PDFs from the Windows print path are written flat into a business output directory.
- Supports global webhooks for terminal job states such as completed, failed, and canceled.
- Provides a local admin UI and CLI for health, jobs, logs, and configuration.

## Directory Layout

- `src/`: daemon source code, including API, CLI, config, database, queue, worker, webhook, Windows named pipe intake, and admin backend.
- `crates/printdog-wire/`: shared wire protocol and ticket structures used by the filter and daemon.
- `driver/filter/`: Rust source for the Windows v4 print filter DLL. It receives print pipeline input, converts or passes through PDF, and sends frames to the daemon named pipe.
- `driver/inf/`: Windows v4 driver installation files such as INF, pipeline config, and manifests.
- `scripts/`: development, packaging, deployment, uninstall, end-to-end test, and dependency download scripts.
- `packaging/`: production-style Windows install, uninstall, and smoke-test scripts.
- `docs/`: architecture, deployment, test, troubleshooting, and current pipeline documentation.
- `callbackTest/`: .NET 6 webhook receiver sample and parser tests for PrintDog callback delivery.
- `target/`: Cargo build output and temporary test artifacts. It is not source code and should not be committed.

## Quick Start

Copy the sample config and start the daemon:

```powershell
Copy-Item .\printdog.example.toml .\printdog.toml
cargo run -- serve --config .\printdog.toml
```

In another terminal:

```powershell
cargo run -- health
cargo run -- submit .\sample.pdf --printer default --name sample-job
cargo run -- jobs
```

The sample config uses `print.mode = "dry-run"` so the service, queue, and database can be tested before talking to a real printer.

## Local File Jobs

If the PDF is already on the PrintDog machine, enable `[local_file]` and use `submit-path` to avoid uploading large files over HTTP:

```toml
[local_file]
enabled = true
allowed_roots = ["D:/PrintDogInput"]
```

```powershell
cargo run -- submit-path D:\PrintDogInput\a.pdf --printer default --name local-fast
```

## Windows v4 Virtual Printer Path

The Windows v4 path is built from `printdog_filter.dll` and a daemon named pipe:

1. The application prints to the PrintDog v4 printer.
2. The Windows print pipeline sends the document to `printdog_filter.dll`.
3. The filter uses Windows `PDFRenderFilter.dll` to produce or pass through PDF.
4. The filter sends the PDF and ticket to the daemon through `\\.\pipe\printdog\spool\v1`.
5. The daemon stores the job internally, or writes it directly to `[capture].pdf_dir` when capture-only mode is configured.

Install on a development/test machine:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_deploy.ps1
```

Build a deployment package only:

```powershell
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_package.ps1
```

The deployment zip is written to `target\dist\printdog-v4-deploy.zip`.

## Capture-Only Output

When `[capture].pdf_dir` is configured, the daemon writes PDFs from the Windows print path directly to the business output directory and records the job as `completed`:

```toml
[capture]
pdf_dir = "D:/PrintDogOut"
log_dir = "C:/printdog/logs/filter"
retention_days = 0
log_level = "error"
```

Notes:

- `pdf_dir` is the business PDF output directory.
- `log_dir` is for filter logs and diagnostics.
- Do not point `pdf_dir` and `log_dir` at the same directory.
- `retention_days = 0` disables per-job `input.pdf/input.xps/ticket.json` sampling.
- To investigate conversion issues temporarily, set `retention_days` above 0 and restart the Print Spooler.

## Webhook Callback

Global webhook config:

```toml
[webhook]
url = "http://127.0.0.1:5005/printdog/callback"
signing_secret = "printdog-test-secret"
```

Run the sample callback receiver:

```powershell
$env:Callback__SigningSecret = "printdog-test-secret"
dotnet run --project .\callbackTest\CallbackTest.Api\CallbackTest.Api.csproj --urls http://127.0.0.1:5005
```

Run callback parser tests:

```powershell
dotnet run --project .\callbackTest\CallbackTest.Tests\CallbackTest.Tests.csproj
```

## Common Tests

```powershell
cargo fmt
cargo test --workspace
cargo build --release
powershell -NoProfile -ExecutionPolicy Bypass -File .\scripts\v4_full_e2e.ps1 -SkipSanity -SkipInstall
```

The Windows driver/filter package is not part of the default workspace members. Test it explicitly with:

```powershell
cargo test -p printdog-filter
```

## Public Repository Notes

- Do not commit `target/`, `.codegraph/`, `.claude/`, `.vs/`, `bin/`, or `obj/`.
- Do not commit local `printdog.toml`; public config should use `printdog.example.toml`.
- Do not commit real tokens, private business paths, production logs, or diagnostic input packages.
- Windows test-signing certificates and production WHQL/EV signing should be handled separately for each deployment environment.

