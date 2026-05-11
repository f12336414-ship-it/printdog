# PrintDog v4 Print Driver (Rust)

Windows v4 print driver + Render Filter, paired with the daemon in `../src`.
**Filter is implemented in Rust** (cdylib via `windows` + `windows-implement`).
See `docs/V4_DRIVER_ARCHITECTURE.md` §4 for the full design and the
"why Rust" rationale (architecture v0.3).

## Tree

```
driver/
├── README.md                  This file
├── inf/
│   ├── PrintDog.inf           Driver package metadata + install rules
│   └── PrintDogManifest.xml   v4 driver manifest (DriverCategory, RenderFilter)
└── filter/                    Cargo workspace member, crate-type = ["cdylib"]
    ├── Cargo.toml
    └── src/
        ├── lib.rs             DllMain / DllGetClassObject / DllCanUnloadNow + CLSID
        ├── filter.rs          PrintDogFilter::run / abort  (business logic)
        ├── job_context.rs     Per-job state + uuid generation (CoCreateGuid)
        ├── core/
        │   ├── error.rs       FilterError → HRESULT mapping
        │   ├── panic_guard.rs catch_unwind for FFI boundaries
        │   └── resource_guard.rs page / image / RSS hard caps
        ├── ipc/
        │   ├── mod.rs         re-export wire FrameFlags / FrameLimits
        │   └── pipe_client.rs sync Named Pipe writer (sends wire v1 frames)
        ├── ticket/
        │   └── parser.rs      PrintTicket XML → ParsedPrintTicket (quick-xml)
        ├── xps/
        │   └── reader.rs      P1: streaming passthrough reader (Read + ResourceGuard)
        └── pdf/
            ├── mod.rs         PdfWriter trait
            └── stub.rs        PassthroughXpsWriter (P1; P2 → pdfium)
```

The COM trampoline that bridges `IPrintPipelineFilter::StartOperation` from
the spooler into `PrintDogFilter::run` lives at the bottom of `filter.rs`
as a clearly marked TODO. P1-E4 (manual install + Notepad print) is the
trigger to either complete the trampoline using `windows-implement` (if
`Win32_Graphics_Printing` exposes the interface) or fall back to
`windows-bindgen`.

## What's NOT Rust (and why)

| File | Language | Why |
|---|---|---|
| `inf/PrintDog.inf` | INF text | `pnputil` mandates this format |
| `inf/PrintDogManifest.xml` | XML | Windows v4 driver schema |
| `../scripts/v4_dev_install.ps1` | PowerShell | `signtool` / `pnputil` / `Add-Printer` glue |
| `../scripts/v4_dev_uninstall.ps1` | PowerShell | Same |

Everything else is Rust.

## Build prerequisites

- Rust toolchain with `x86_64-pc-windows-msvc` target
- Visual Studio 2022 with **Desktop development with C++** (provides MSVC linker
  and Windows SDK headers needed by `windows` crate at link time)
- **Windows 11 SDK** ≥ 10.0.22621
- (Optional for P1, **required for install**) Admin rights to enable test signing

No CMake, no vcpkg, no WDK toolchain explicitly. The `windows` crate provides
all the Win32 / COM / XPS metadata needed at compile time.

## Build (dev)

```powershell
# from repo root
cargo build --release -p printdog-filter
```

Output: `target/release/printdog_filter.dll` (default target on Windows is
already `x86_64-pc-windows-msvc`).

The filter crate is excluded from the workspace's `default-members`, so
plain `cargo build` / `cargo test` from root doesn't build it. To run all
tests across the workspace (including filter): `cargo test --workspace`.

## Install (dev only — requires test signing)

P1 ships an unsigned dev workflow. WHQL/EV signing comes in P4.

```powershell
# Once per machine (admin):
.\..\..\scripts\v4_dev_install.ps1
```

The script:
1. Enables Windows test signing mode (reboot required first run)
2. Creates a self-signed test cert (PrintDogTestCert)
3. Signs `printdog_filter.dll` and the driver `.cat` with `signtool`
4. `pnputil /add-driver inf\PrintDog.inf /install`
5. `Add-Printer -Name "PrintDog V4" -DriverName "PrintDog Virtual Printer" -PortName "PRINTDOGV4PORT"`

Uninstall:

```powershell
.\..\..\scripts\v4_dev_uninstall.ps1
```

## Verifying the install

After install, with the daemon running with `[pipe].enabled = true`:

1. Open Notepad, print to "PrintDog V4"
2. Daemon log should show `perf pipe.connection`
3. New job appears in `printdog jobs --limit 5`

## Debugging the filter

Filter runs inside `PrintFilterPipelineSvc.exe` as LocalService — stdout/stderr
are not visible. Use `OutputDebugString` (wrapped by `tracing`'s
`debugger` subscriber, see `core::error`) and view with **DebugView** from
Sysinternals (run elevated, enable "Capture Global Win32" and "Capture Kernel").

## Status: P2-2 deliverables (2026-05-07)

P1-E4 真机手测已通过（`target/p1e4-report-2026-05-06/P1_E4_TEST_REPORT.md`）。

**P2-2** wire-up 完成：filter 现在通过 `PRINTDOG_FILTER_PDF_BACKEND` 选择 PDF
后端（`auto`/`pdfium`/`stub`），默认 `auto`：

* `auto`（生产默认）：尝试加载 `pdfium.dll`，加载失败时 warn 并降级到 stub。
* `pdfium`（CI/严格）：找不到 pdfium.dll 直接让 job 失败。
* `stub`（P1 行为）：把原始 XPS 字节当作 PDF payload 投递，便于诊断管道而不
  依赖 PDF 后端。

`pdfium.dll` **不**随源码分发；用 `scripts\fetch_pdfium.ps1` 从 bblanchon/pdfium-binaries
拉取，落到 `target\<config>\pdfium.dll`。INF 现在已声明它（`[PrintDog.CopyFiles]`），
所以 `pnputil /add-driver` 会把它和 `printdog_filter.dll` 一起装到
`%WINDIR%\System32\spool\drivers\x64\3\`。

**P2-2 仍待真机验证**：在装了 pdfium.dll 的开发机上跑 Notepad → PrintDog V4，
打开生成的 PDF 应能在 Adobe Reader 打开看到 1 页空白 A4（XPS→真实内容映射在 P2-3）。

## Past status: P1 deliverables

The filter shipped P1 with `pdf::stub::PassthroughXpsWriter` dumping **raw XPS
bytes** as the PDF payload (not a real PDF, but lets us verify the
install→spool→filter→pipe→daemon path end to end). P2-2 swapped in
`pdfium-render` behind the `PdfBackend` selector above.

**What this skeleton already does** (verified by `cargo test -p printdog-filter`,
20 tests passing):

- [x] Compiles to `target/{debug,release}/printdog_filter.dll`
- [x] Wire v1 frame encoder (header / ticket / pdf chunks / trailer)
      matches the daemon's reader byte-for-byte (round-trip test)
- [x] PrintTicket XML parser extracts orientation / color / copies / paper
- [x] ResourceGuard enforces page count + RSS caps and triggers abort
- [x] panic_guard converts Rust panics into `E_FAIL` (no UB at FFI boundary)
- [x] PassthroughXpsWriter streams XPS bytes to the pipe in 64 KiB chunks

**What still requires manual Windows + admin to verify**:

- [ ] `windows-implement` derives `IPrintPipelineFilter` (interface may not
      be in the default windows-rs metadata; may need `windows-bindgen`)
- [ ] INF parses with `pnputil /add-driver /test`
- [ ] Filter loads in `PrintFilterPipelineSvc`
- [ ] End-to-end: Notepad print → daemon `perf pipe.connection`

These are tracked as P1-E4 in `docs/V4_DRIVER_PLAN.md`.

## Reference

- v4 Print Driver model: <https://learn.microsoft.com/windows-hardware/drivers/print/v4-printer-driver>
- IPrintPipelineFilter: <https://learn.microsoft.com/windows/win32/printdocs/iprintpipelinefilter>
- v4 Manifest schema: <https://learn.microsoft.com/windows-hardware/drivers/print/v4-driver-manifest>
- `windows` crate: <https://github.com/microsoft/windows-rs>
- `windows-implement`: <https://docs.rs/windows-implement>
- WDK samples (C++ reference, for cross-checking interface signatures):
  <https://github.com/microsoft/Windows-driver-samples/tree/main/print>
