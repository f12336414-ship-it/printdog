# printdog

printdog is a lightweight print server focused on stable async job handling.

V1 targets a single-node deployment:

- Rust server
- redb metadata and durable queue
- Local file storage
- REST API
- CLI
- Background workers
- PDF-first printing through the Windows v4 driver, future CUPS/Linux sources, or platform print commands

See [docs/PLAN.md](docs/PLAN.md) for the current V1 plan.

## Quick start

```bash
cp printdog.example.toml printdog.toml
cargo run -- serve --config printdog.toml
```

In another shell:

```bash
cargo run -- health
cargo run -- submit ./a.pdf --printer default --name invoice-001
cargo run -- submit-path C:/printdog/inbox/a.pdf --printer default --name invoice-001-fast
cargo run -- jobs
```

The example config uses `print.mode = "dry-run"` so the server can be verified before it talks to a real printer.

`submit-path` is the fast local-file path: the server reads a file already on the PrintDog machine instead of receiving an upload or going through the Windows default-printer stack. It is disabled until `[local_file].enabled = true` and `[local_file].allowed_roots` includes the source directory.

For packaging and single-node deployment, see [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md).

Project guide: [中文](docs/PROJECT_GUIDE.zh-CN.md) / [English](docs/PROJECT_GUIDE.en-US.md).

For the current end-to-end Windows v4 data flow, see [docs/CURRENT_PROJECT_PIPELINE.md](docs/CURRENT_PROJECT_PIPELINE.md).

For a Windows production trial with the v4 virtual printer, see [docs/WINDOWS_PRODUCTION_TEST.md](docs/WINDOWS_PRODUCTION_TEST.md).
