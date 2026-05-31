# PrintDog v4 Driver Plan

This document tracks the current v4 direction after removing the legacy IPP
endpoint.

## Current Architecture

```text
Windows application
  -> PrintDog V4 printer
  -> printdog_filter.dll
  -> \\.\pipe\printdog\spool\v1
  -> sources::pipe
  -> JobService::create_job
  -> storage/redb/worker
```

The daemon source model is intentionally small:

- REST API source
- local-file source
- Windows pipe source
- future Linux/CUPS source

Each source owns its platform-specific intake and routing config, then hands a
`PendingJobUpload` to `JobService::create_job`. Downstream modules should not
need to know whether a job came from Windows, REST, local file, or future CUPS.

## Windows Installer

`packaging/windows/install.ps1` is the product entry point. It delegates to
`scripts/v4_dev_install.ps1`, which owns driver staging, signing/test-signing,
`pnputil`, `Add-Printer`, daemon staging, service install, and health checks.

The generated daemon config must contain:

```toml
[server]
host = "127.0.0.1"

[pipe]
enabled = true
target_printer = "default"
```

## Linux/CUPS Follow-Up

Add Linux support as a new source adapter. Do not reuse Windows pipe types or
config. Expected shape:

- `sources::cups` or equivalent platform source module
- source-local `target_printer`
- reuse `PendingJobUpload`
- reuse `JobService::create_job`
- no worker/storage/db changes unless the common job contract needs to grow

## Validation

- `cargo fmt --all -- --check`
- `cargo test --workspace`
- PowerShell parser checks for install/uninstall/e2e scripts
- Windows admin smoke: `printdog.exe driver doctor --printer-name "PrintDog V4"`
- Windows print smoke: `packaging/windows/print-test.ps1`
