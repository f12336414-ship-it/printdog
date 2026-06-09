//! COM trampoline that adapts `IPrintPipelineFilter` (called by the spooler
//! via `PrintFilterPipelineSvc.exe`) to our pure-Rust `PrintDogFilter::run`.
//!
//! `IPrintPipelineFilter` lifecycle (per Microsoft docs):
//!
//! 1. Spooler calls `IClassFactory::CreateInstance` for our CLSID
//!    → returns an `IPrintPipelineFilter` instance per print job.
//! 2. Spooler calls `InitializeFilter(pIInterfaceCommon, pIInterfaceCommon, pIPropertyBag)`.
//!    The property bag holds COM ports; we save it for `StartOperation`.
//! 3. Spooler calls `StartOperation(pIProgressReport)` on a worker thread.
//!    This is where we read the input XPS stream and write the output.
//! 4. Spooler may call `ShutdownOperation()` from another thread to request
//!    cancellation. We just flip an atomic flag.
//!
//! The two `IInterfaceCommon` parameters are NOT in `windows-rs 0.58`'s
//! metadata. We accept them as `IUnknown` and never call methods on them
//! (the P1 passthrough flow doesn't need them).

#![cfg(windows)]

use crate::core::panic_guard;
use crate::core::tracing_init;
use crate::filter::PrintDogFilter;
use crate::ticket::ParsedPrintTicket;
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{BOOL, CLASS_E_NOAGGREGATION, E_ABORT, E_POINTER, HANDLE, S_OK};
use windows::Win32::Graphics::Printing::{
    ClosePrinter, GetJobW, IImgErrorInfo, IInterFilterCommunicator, IPrintPipelineFilter,
    IPrintPipelineFilter_Impl, IPrintPipelineManagerControl, IPrintPipelinePropertyBag,
    IPrintReadStream, IPrintWriteStream, JOB_INFO_1W, OpenPrinterW,
};
use windows::Win32::System::Com::Marshal::CoMarshalInterThreadInterfaceInStream;
use windows::Win32::System::Com::StructuredStorage::CoGetInterfaceAndReleaseStream;
use windows::Win32::System::Com::{
    COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize, IClassFactory, IClassFactory_Impl,
    IStream,
};
use windows::core::{BSTR, GUID, HRESULT, IUnknown, Interface, PCWSTR, Result, implement};

use crate::lib_state::ACTIVE_INSTANCE_COUNT;

static NEXT_FILTER_INSTANCE_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_START_OPERATION_SEQUENCE: AtomicU64 = AtomicU64::new(1);
const DEFAULT_FIRST_READ_TIMEOUT_SECS: u64 = 30;

/// COM-side state for one filter instance. The same instance lives across
/// `InitializeFilter` → `StartOperation` → optional `ShutdownOperation`.
struct FilterState {
    communicator: Option<IInterFilterCommunicator>,
    property_bag: Option<IPrintPipelinePropertyBag>,
    pipeline_manager: Option<IPrintPipelineManagerControl>,
    shutdown_requested: Arc<AtomicBool>,
}

impl FilterState {
    fn new() -> Self {
        Self {
            communicator: None,
            property_bag: None,
            pipeline_manager: None,
            shutdown_requested: Arc::new(AtomicBool::new(false)),
        }
    }
}

/// COM trampoline. `#[implement]` generates `_Impl` paired traits we
/// implement below.
#[implement(IPrintPipelineFilter)]
pub struct PrintDogFilterCom {
    // Mutex covers initialization writes; reads from `StartOperation` are
    // serialized after `InitializeFilter` per the spooler contract.
    state: Mutex<FilterState>,
    instance_id: u64,
    created_at: Instant,
}

impl PrintDogFilterCom {
    fn new() -> Self {
        let instance_id = NEXT_FILTER_INSTANCE_ID.fetch_add(1, Ordering::AcqRel);
        let active_instances = ACTIVE_INSTANCE_COUNT.fetch_add(1, Ordering::AcqRel) + 1;
        tracing::info!(
            instance_id,
            pid = std::process::id(),
            active_instances,
            "[printdog_filter] filter COM instance created"
        );
        Self {
            state: Mutex::new(FilterState::new()),
            instance_id,
            created_at: Instant::now(),
        }
    }
}

impl Drop for PrintDogFilterCom {
    fn drop(&mut self) {
        let active_instances = ACTIVE_INSTANCE_COUNT
            .fetch_sub(1, Ordering::AcqRel)
            .saturating_sub(1);
        tracing::info!(
            instance_id = self.instance_id,
            pid = std::process::id(),
            active_instances,
            lifetime_ms = self.created_at.elapsed().as_millis() as u64,
            "[printdog_filter] filter COM instance dropped"
        );
    }
}

impl IPrintPipelineFilter_Impl for PrintDogFilterCom_Impl {
    fn InitializeFilter(
        &self,
        piinter_filter_communicator: Option<&IInterFilterCommunicator>,
        pipropertybag: Option<&IPrintPipelinePropertyBag>,
        pipipeline_manager: Option<&IPrintPipelineManagerControl>,
    ) -> Result<()> {
        tracing_init::with_tracing_initialized(|| {
            tracing::info!(
                instance_id = self.instance_id,
                pid = std::process::id(),
                thread_id = ?std::thread::current().id(),
                active_instances = ACTIVE_INSTANCE_COUNT.load(Ordering::Acquire),
                has_communicator = piinter_filter_communicator.is_some(),
                has_property_bag = pipropertybag.is_some(),
                has_pipeline_manager = pipipeline_manager.is_some(),
                "[printdog_filter] InitializeFilter received pipeline interfaces"
            );
            panic_guard::guard_result(|| {
                let mut state = self.state.lock().map_err(|_| {
                    windows::core::Error::from(windows::Win32::Foundation::E_UNEXPECTED)
                })?;
                state.communicator = piinter_filter_communicator.cloned();
                state.property_bag = pipropertybag.cloned();
                state.pipeline_manager = pipipeline_manager.cloned();
                Ok(())
            })
        })
    }

    fn ShutdownOperation(&self) -> Result<()> {
        // Called from a *different* thread than StartOperation. Must be
        // lock-free safe; we just flip an atomic the runner polls.
        if let Ok(state) = self.state.lock() {
            state.shutdown_requested.store(true, Ordering::Release);
        }
        tracing_init::with_tracing_initialized(|| {
            tracing::warn!(
                instance_id = self.instance_id,
                pid = std::process::id(),
                thread_id = ?std::thread::current().id(),
                "[printdog_filter] ShutdownOperation requested"
            );
        });
        Ok(())
    }

    fn StartOperation(&self) -> Result<()> {
        // Spooler calls this on a worker thread. Filter is responsible for
        // pulling its own input/output handles from the property bag set up
        // in InitializeFilter; spooler does NOT pass them as arguments.
        tracing_init::with_tracing_initialized(|| {
            let sequence = NEXT_START_OPERATION_SEQUENCE.fetch_add(1, Ordering::AcqRel);
            let started = Instant::now();
            tracing::info!(
                instance_id = self.instance_id,
                start_sequence = sequence,
                pid = std::process::id(),
                thread_id = ?std::thread::current().id(),
                active_instances = ACTIVE_INSTANCE_COUNT.load(Ordering::Acquire),
                "[printdog_filter] StartOperation begin"
            );
            let result = panic_guard::guard_result(|| run_filter_pipeline(&self.state));
            match &result {
                Ok(()) => tracing::info!(
                    instance_id = self.instance_id,
                    start_sequence = sequence,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    "[printdog_filter] StartOperation completed"
                ),
                Err(err) => tracing::error!(
                    instance_id = self.instance_id,
                    start_sequence = sequence,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    error = %err,
                    "[printdog_filter] StartOperation failed"
                ),
            }
            result
        })
    }
}

fn run_filter_pipeline(state_mutex: &Mutex<FilterState>) -> Result<()> {
    tracing_init::ensure_tracing_initialized();
    let (
        communicator,
        pipeline_manager,
        document_name,
        printer_name,
        print_job_id,
        shutdown_requested,
    ) = {
        let state = state_mutex
            .lock()
            .map_err(|_| windows::core::Error::from(windows::Win32::Foundation::E_UNEXPECTED))?;
        let communicator = state
            .communicator
            .clone()
            .ok_or(windows::core::Error::from(
                windows::Win32::Foundation::E_UNEXPECTED,
            ))?;
        let (document_name, printer_name, print_job_id) =
            if let Some(bag) = state.property_bag.as_ref() {
                (
                    read_document_name_from_property_bag(bag),
                    read_bstr_property(bag, "PrinterName"),
                    read_u32_property(bag, "PrintJobId"),
                )
            } else {
                (None, None, None)
            };
        (
            communicator,
            state.pipeline_manager.clone(),
            document_name,
            printer_name,
            print_job_id,
            state.shutdown_requested.clone(),
        )
    };
    tracing::info!(
        printer_name = ?printer_name,
        print_job_id = ?print_job_id,
        document_name = ?document_name,
        "[printdog_filter] pipeline property bag snapshot"
    );

    if shutdown_requested.load(Ordering::Acquire) {
        tracing::warn!(
            "[printdog_filter] shutdown requested before input reader; closing output writer"
        );
        close_output_writer_best_effort(&communicator, "shutdown before input reader");
        return Ok(());
    }

    let reader_started = Instant::now();
    tracing::info!("[printdog_filter] requesting input reader");
    let read_stream = match request_input_read_stream(&communicator) {
        Ok(read_stream) => read_stream,
        Err(err) if shutdown_requested.load(Ordering::Acquire) => {
            tracing::warn!(
                error = %err,
                "[printdog_filter] input reader unavailable after ShutdownOperation; closing output writer"
            );
            close_output_writer_best_effort(&communicator, "shutdown before input reader acquired");
            return Ok(());
        }
        Err(err) => {
            let hr: HRESULT = err.to_hresult();
            tracing::error!(
                error = %err,
                hresult = ?hr,
                "[printdog_filter] request input reader failed"
            );
            if close_output_writer_best_effort(&communicator, "input reader request failed") {
                tracing::warn!(
                    error = %err,
                    hresult = ?hr,
                    "[printdog_filter] completing spooler job after input reader failure to avoid blocking the printer queue"
                );
                return Ok(());
            }
            return Err(windows::core::Error::from(hr));
        }
    };
    tracing::info!(
        elapsed_ms = reader_started.elapsed().as_millis() as u64,
        "[printdog_filter] input reader acquired"
    );
    let reader = ReadStreamAdapter::new(
        read_stream,
        shutdown_requested.clone(),
        pipeline_manager,
        filter_first_read_timeout(),
        ReadWatchdogContext {
            printer_name,
            print_job_id,
            document_name: document_name.clone(),
        },
    );

    // P1: ParsedPrintTicket::default() — minimal ticket info; daemon stores
    // it as-is. P2 will extract real PrintTicket XML from the property bag
    // (key = "PrintTicketXmlStream" or similar) and parse with
    // ticket::parser.
    let filter = PrintDogFilter::default();
    let outcome = match filter.run_with_document_name(
        reader,
        ParsedPrintTicket::default(),
        document_name,
    ) {
        Ok(outcome) => outcome,
        Err(err) if shutdown_requested.load(Ordering::Acquire) => {
            tracing::warn!(
                error = %err,
                "[printdog_filter] filter run stopped after ShutdownOperation; closing output writer"
            );
            close_output_writer_best_effort(&communicator, "shutdown after filter run started");
            return Ok(());
        }
        Err(err) => {
            let hr: HRESULT = err.to_hresult();
            tracing::error!(error = %err, hresult = ?hr, "[printdog_filter] filter run failed");
            if close_output_writer_best_effort(&communicator, "filter run failed") {
                tracing::warn!(
                    error = %err,
                    hresult = ?hr,
                    "[printdog_filter] completing spooler job after filter failure to avoid blocking the printer queue"
                );
                return Ok(());
            }
            return Err(windows::core::Error::from(hr));
        }
    };
    tracing::info!(
        job_uuid = %outcome.job_uuid,
        body_bytes = outcome.body_bytes,
        elapsed_ms = u64::try_from(outcome.elapsed.as_millis()).unwrap_or(u64::MAX),
        "[printdog_filter] filter run completed"
    );

    // The pipeline declares an `IPrintWriteStream` Output port
    // (PrintDog-pipelineconfig.xml). PrintDog consumes the document on the
    // daemon side, so we emit an empty output document — but the spooler
    // still requires the configured output port to be acquired and `Close`d.
    // If we skip it, the spooler treats the spool file as unfinished, marks
    // it `Error,Retained`, and retries it forever, blocking the queue at
    // Position 1 (see docs/V4_TROUBLESHOOTING.md §9.5).
    close_output_writer_for_spooler(&communicator).map_err(|err| {
        let hr: HRESULT = err.to_hresult();
        tracing::error!(
            error = %err,
            hresult = ?hr,
            "[printdog_filter] output writer close failed"
        );
        windows::core::Error::from(hr)
    })?;
    Ok(())
}

fn close_output_writer_best_effort(communicator: &IInterFilterCommunicator, reason: &str) -> bool {
    match close_output_writer_for_spooler(communicator) {
        Ok(()) => {
            tracing::info!(
                reason,
                "[printdog_filter] output writer closed after interrupted pipeline"
            );
            true
        }
        Err(err) => {
            let hr: HRESULT = err.to_hresult();
            tracing::warn!(
                reason,
                error = %err,
                hresult = ?hr,
                "[printdog_filter] could not close output writer after interrupted pipeline"
            );
            false
        }
    }
}

fn close_output_writer_for_spooler(
    communicator: &IInterFilterCommunicator,
) -> std::result::Result<(), crate::core::error::FilterError> {
    let writer_started = Instant::now();
    tracing::info!("[printdog_filter] requesting output writer");
    let write_stream = request_output_write_stream(communicator)?;
    tracing::info!(
        elapsed_ms = writer_started.elapsed().as_millis() as u64,
        "[printdog_filter] output writer acquired"
    );
    // SAFETY: `Close` finalizes the owned write stream; no further calls
    // are made on it afterwards.
    unsafe { write_stream.Close() };
    tracing::info!("[printdog_filter] output writer closed");
    Ok(())
}

fn read_document_name_from_property_bag(bag: &IPrintPipelinePropertyBag) -> Option<String> {
    if let Some(value) = read_spooler_document_name_from_property_bag(bag) {
        return Some(value);
    }

    const PROPERTY_NAMES: &[&str] = &[
        "DocumentName",
        "JobName",
        "DocumentNameW",
        "XpsDocumentName",
        "PrintDocumentName",
    ];

    for name in PROPERTY_NAMES {
        if let Some(value) = read_bstr_property(bag, name) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                tracing::info!(
                    document_name = trimmed,
                    "[printdog_filter] document name found"
                );
                return Some(trimmed.to_string());
            }
        }
    }
    tracing::info!("[printdog_filter] document name not present in property bag");
    None
}

fn read_spooler_document_name_from_property_bag(bag: &IPrintPipelinePropertyBag) -> Option<String> {
    let printer_name = read_bstr_property(bag, "PrinterName")?;
    let job_id = read_u32_property(bag, "PrintJobId")?;
    match query_spooler_document_name(&printer_name, job_id) {
        Some(name) => {
            tracing::info!(
                printer_name = %printer_name,
                job_id,
                document_name = %name,
                "[printdog_filter] spooler document name found"
            );
            Some(name)
        }
        None => {
            tracing::info!(
                printer_name = %printer_name,
                job_id,
                "[printdog_filter] spooler document name not available"
            );
            None
        }
    }
}

fn read_bstr_property(bag: &IPrintPipelinePropertyBag, name: &str) -> Option<String> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let variant = unsafe { bag.GetProperty(PCWSTR(wide.as_ptr())) }.ok()?;
    let bstr = BSTR::try_from(&variant).ok()?;
    Some(bstr.to_string())
}

fn read_u32_property(bag: &IPrintPipelinePropertyBag, name: &str) -> Option<u32> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let variant = unsafe { bag.GetProperty(PCWSTR(wide.as_ptr())) }.ok()?;
    u32::try_from(&variant).ok()
}

fn query_spooler_document_name(printer_name: &str, job_id: u32) -> Option<String> {
    if printer_name.trim().is_empty() || job_id == 0 {
        return None;
    }
    let wide_printer: Vec<u16> = printer_name
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let mut handle = HANDLE::default();
    unsafe {
        if OpenPrinterW(PCWSTR(wide_printer.as_ptr()), &mut handle, None).is_err() {
            return None;
        }
    }
    let _guard = PrinterHandle(handle);

    let mut needed = 0u32;
    unsafe {
        let _ = GetJobW(handle, job_id, 1, None, &mut needed);
    }
    if needed == 0 {
        return None;
    }

    let mut buf = vec![0u8; needed as usize];
    let ok = unsafe { GetJobW(handle, job_id, 1, Some(&mut buf), &mut needed).as_bool() };
    if !ok || buf.len() < std::mem::size_of::<JOB_INFO_1W>() {
        return None;
    }

    let info = unsafe { std::ptr::read_unaligned(buf.as_ptr() as *const JOB_INFO_1W) };
    let document = unsafe { info.pDocument.to_string().ok()? };
    let document = document.trim();
    if document.is_empty() {
        None
    } else {
        Some(document.to_string())
    }
}

struct PrinterHandle(HANDLE);

impl Drop for PrinterHandle {
    fn drop(&mut self) {
        unsafe {
            let _ = ClosePrinter(self.0);
        }
    }
}

/// Request the upstream `IPrintReadStream` port configured in
/// `PrintDog-pipelineconfig.xml`.
fn request_input_read_stream(
    communicator: &IInterFilterCommunicator,
) -> std::result::Result<IPrintReadStream, crate::core::error::FilterError> {
    use crate::core::error::FilterError;

    let mut raw_reader: *mut c_void = std::ptr::null_mut();
    // SAFETY: the pipeline writes one owned COM interface pointer into the
    // out parameter when the configured input port is available.
    unsafe {
        communicator
            .RequestReader(&mut raw_reader as *mut *mut c_void)
            .map_err(FilterError::from)?;
    }
    tracing::info!("[printdog_filter] RequestReader returned");
    if raw_reader.is_null() {
        return Err(FilterError::BadInput(
            "IInterFilterCommunicator::RequestReader returned null".to_string(),
        ));
    }

    // SAFETY: `RequestReader` returns an owned COM pointer. Wrap it so the
    // original reference is released after QueryInterface below.
    let unknown = unsafe { IUnknown::from_raw(raw_reader) };
    let stream = unknown.cast().map_err(FilterError::from)?;
    Ok(stream)
}

/// Request the downstream `IPrintWriteStream` port configured in
/// `PrintDog-pipelineconfig.xml`. The caller must `Close` the returned
/// stream so the spooler considers the spool file finished.
fn request_output_write_stream(
    communicator: &IInterFilterCommunicator,
) -> std::result::Result<IPrintWriteStream, crate::core::error::FilterError> {
    use crate::core::error::FilterError;

    let mut raw_writer: *mut c_void = std::ptr::null_mut();
    // SAFETY: the pipeline writes one owned COM interface pointer into the
    // out parameter when the configured output port is available.
    unsafe {
        communicator
            .RequestWriter(&mut raw_writer as *mut *mut c_void)
            .map_err(FilterError::from)?;
    }
    tracing::info!("[printdog_filter] RequestWriter returned");
    if raw_writer.is_null() {
        return Err(FilterError::BadInput(
            "IInterFilterCommunicator::RequestWriter returned null".to_string(),
        ));
    }

    // SAFETY: `RequestWriter` returns an owned COM pointer. Wrap it so the
    // original reference is released after QueryInterface below.
    let unknown = unsafe { IUnknown::from_raw(raw_writer) };
    let stream = unknown.cast().map_err(FilterError::from)?;
    Ok(stream)
}

/// `std::io::Read` adapter wrapping `IPrintReadStream`. Each call into
/// `ReadBytes` is a synchronous COM call; we don't try to be async because
/// `StartOperation` is single-threaded by spec.
struct ReadStreamAdapter {
    stream: IPrintReadStream,
    shutdown_requested: Arc<AtomicBool>,
    pipeline_manager: Option<IPrintPipelineManagerControl>,
    first_read_timeout: Option<Duration>,
    context: ReadWatchdogContext,
    first_read_completed: bool,
}

impl ReadStreamAdapter {
    fn new(
        stream: IPrintReadStream,
        shutdown_requested: Arc<AtomicBool>,
        pipeline_manager: Option<IPrintPipelineManagerControl>,
        first_read_timeout: Option<Duration>,
        context: ReadWatchdogContext,
    ) -> Self {
        Self {
            stream,
            shutdown_requested,
            pipeline_manager,
            first_read_timeout,
            context,
            first_read_completed: false,
        }
    }
}

impl std::io::Read for ReadStreamAdapter {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if self.shutdown_requested.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "print pipeline shutdown requested",
            ));
        }
        if buf.is_empty() {
            return Ok(0);
        }
        let mut bytes_read: u32 = 0;
        let mut end_of_file = windows::Win32::Foundation::BOOL(0);
        let _watchdog = if self.first_read_completed {
            None
        } else {
            self.first_read_timeout.and_then(|timeout| {
                FirstReadWatchdog::arm(
                    self.pipeline_manager.clone(),
                    self.shutdown_requested.clone(),
                    timeout,
                    self.context.clone(),
                )
            })
        };
        // SAFETY: `buf` is a valid mutable slice for the call duration.
        // ReadBytes writes at most `cb_buffer` bytes, returns the count
        // through `pcb_read`, and signals stream EOF via `pbendoffile`.
        unsafe {
            self.stream
                .ReadBytes(
                    buf.as_mut_ptr() as *mut c_void,
                    buf.len() as u32,
                    &mut bytes_read as *mut u32,
                    &mut end_of_file as *mut windows::Win32::Foundation::BOOL,
                )
                .map_err(|err| {
                    tracing::error!(
                        error = %err,
                        "[printdog_filter] IPrintReadStream::ReadBytes failed"
                    );
                    std::io::Error::other(format!("IPrintReadStream::ReadBytes failed: {err}"))
                })?;
        }
        if self.shutdown_requested.load(Ordering::Acquire) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::Interrupted,
                "print pipeline shutdown requested",
            ));
        }
        self.first_read_completed = true;
        Ok(bytes_read as usize)
    }
}

#[derive(Debug, Clone)]
struct ReadWatchdogContext {
    printer_name: Option<String>,
    print_job_id: Option<u32>,
    document_name: Option<String>,
}

struct FirstReadWatchdog {
    completed: Arc<(Mutex<bool>, Condvar)>,
}

impl FirstReadWatchdog {
    fn arm(
        pipeline_manager: Option<IPrintPipelineManagerControl>,
        shutdown_requested: Arc<AtomicBool>,
        timeout: Duration,
        context: ReadWatchdogContext,
    ) -> Option<Self> {
        let pipeline_manager = pipeline_manager?;
        let marshaled_pipeline_manager = match marshal_pipeline_manager(&pipeline_manager) {
            Ok(stream) => stream,
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "[printdog_filter] failed to marshal pipeline manager for first-read watchdog"
                );
                return None;
            }
        };
        let completed = Arc::new((Mutex::new(false), Condvar::new()));
        let completed_for_thread = completed.clone();
        let spawn_result = std::thread::Builder::new()
            .name("printdog-filter-first-read-watchdog".to_string())
            .spawn(move || {
                let (lock, condvar) = &*completed_for_thread;
                let timed_out = match lock.lock() {
                    Ok(done) => match condvar.wait_timeout(done, timeout) {
                        Ok((done, wait)) => wait.timed_out() && !*done,
                        Err(_) => false,
                    },
                    Err(_) => false,
                };
                if !timed_out {
                    return;
                }

                shutdown_requested.store(true, Ordering::Release);
                tracing::error!(
                    printer_name = ?context.printer_name,
                    print_job_id = ?context.print_job_id,
                    document_name = ?context.document_name,
                    timeout_ms = timeout.as_millis() as u64,
                    "[printdog_filter] first input read timed out; requesting pipeline shutdown"
                );

                let coinit = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
                if coinit.is_err() {
                    tracing::warn!(
                        hresult = ?coinit,
                        "[printdog_filter] first-read watchdog could not initialize COM"
                    );
                    return;
                }
                let _com = ComApartment;

                let manager = match marshaled_pipeline_manager.into_manager() {
                    Ok(manager) => manager,
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            "[printdog_filter] first-read watchdog could not unmarshal pipeline manager"
                        );
                        return;
                    }
                };
                if let Err(err) =
                    unsafe { manager.RequestShutdown(E_ABORT, None::<&IImgErrorInfo>) }
                {
                    tracing::warn!(
                        error = %err,
                        "[printdog_filter] RequestShutdown after first-read timeout failed"
                    );
                }
            });

        match spawn_result {
            Ok(_) => Some(Self { completed }),
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    "[printdog_filter] failed to spawn first-read watchdog"
                );
                None
            }
        }
    }
}

struct MarshaledPipelineManager {
    stream: ManuallyDrop<IStream>,
    consumed_by_com: bool,
}

// SAFETY: this wrapper is created only by CoMarshalInterThreadInterfaceInStream,
// whose purpose is transferring a marshaled interface stream to another COM
// apartment/thread. The receiving thread immediately calls
// CoGetInterfaceAndReleaseStream, consuming the stream.
unsafe impl Send for MarshaledPipelineManager {}

impl MarshaledPipelineManager {
    fn into_manager(mut self) -> windows::core::Result<IPrintPipelineManagerControl> {
        // CoGetInterfaceAndReleaseStream releases the stream pointer. The
        // ManuallyDrop wrapper prevents Rust from releasing it a second time.
        self.consumed_by_com = true;
        unsafe { CoGetInterfaceAndReleaseStream(&*self.stream) }
    }
}

impl Drop for MarshaledPipelineManager {
    fn drop(&mut self) {
        if !self.consumed_by_com {
            // SAFETY: if CoGetInterfaceAndReleaseStream was not called, Rust
            // still owns this IStream and must release it normally.
            unsafe { ManuallyDrop::drop(&mut self.stream) };
        }
    }
}

fn marshal_pipeline_manager(
    manager: &IPrintPipelineManagerControl,
) -> windows::core::Result<MarshaledPipelineManager> {
    let stream = unsafe {
        CoMarshalInterThreadInterfaceInStream(&IPrintPipelineManagerControl::IID, manager)
    }?;
    Ok(MarshaledPipelineManager {
        stream: ManuallyDrop::new(stream),
        consumed_by_com: false,
    })
}

struct ComApartment;

impl Drop for ComApartment {
    fn drop(&mut self) {
        unsafe { CoUninitialize() };
    }
}

impl Drop for FirstReadWatchdog {
    fn drop(&mut self) {
        let (lock, condvar) = &*self.completed;
        if let Ok(mut done) = lock.lock() {
            *done = true;
            condvar.notify_all();
        }
    }
}

fn filter_first_read_timeout() -> Option<Duration> {
    let secs = std::env::var("PRINTDOG_FILTER_FIRST_READ_TIMEOUT_SECS")
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .unwrap_or(DEFAULT_FIRST_READ_TIMEOUT_SECS);
    if secs == 0 {
        None
    } else {
        Some(Duration::from_secs(secs))
    }
}

// =============================================================================
// ClassFactory
// =============================================================================

#[implement(IClassFactory)]
pub struct PrintDogClassFactory;

impl IClassFactory_Impl for PrintDogClassFactory_Impl {
    fn CreateInstance(
        &self,
        punkouter: Option<&IUnknown>,
        riid: *const GUID,
        ppvobject: *mut *mut c_void,
    ) -> Result<()> {
        tracing_init::with_tracing_initialized(|| {
            tracing::info!("[printdog_filter] ClassFactory::CreateInstance");
            if punkouter.is_some() {
                return Err(CLASS_E_NOAGGREGATION.into());
            }
            if ppvobject.is_null() || riid.is_null() {
                return Err(E_POINTER.into());
            }
            // SAFETY: ppvobject is COM-required to be non-null; just checked.
            unsafe { *ppvobject = std::ptr::null_mut() };

            let filter = PrintDogFilterCom::new();
            let filter_iface: IPrintPipelineFilter = filter.into();
            // SAFETY: riid is COM-required to be a valid GUID pointer.
            let riid_ref = unsafe { &*riid };
            let unknown: IUnknown = filter_iface.cast()?;
            // SAFETY: ppvobject just zeroed; query writes a refcounted pointer.
            unsafe { unknown.query(riid_ref, ppvobject).ok() }
        })
    }

    fn LockServer(&self, flock: BOOL) -> Result<()> {
        if flock.as_bool() {
            ACTIVE_INSTANCE_COUNT.fetch_add(1, Ordering::AcqRel);
        } else {
            ACTIVE_INSTANCE_COUNT.fetch_sub(1, Ordering::AcqRel);
        }
        Ok(())
    }
}

// Returns S_OK + ClassFactory in *ppv. Wraps panics so a bad init doesn't
// crash the spooler.
pub fn dll_get_class_object(rclsid: &GUID, riid: &GUID, ppv: *mut *mut c_void) -> HRESULT {
    tracing_init::with_tracing_initialized(|| {
        panic_guard::guard_hresult(|| {
            tracing::info!("[printdog_filter] DllGetClassObject");
            if ppv.is_null() {
                return E_POINTER;
            }
            // SAFETY: COM contract — caller guarantees valid out pointer.
            unsafe { *ppv = std::ptr::null_mut() };

            if rclsid != &crate::CLSID_PRINTDOG_FILTER {
                return windows::Win32::Foundation::CLASS_E_CLASSNOTAVAILABLE;
            }
            let factory = PrintDogClassFactory;
            let factory_iface: IClassFactory = factory.into();
            let unknown: IUnknown = match factory_iface.cast() {
                Ok(u) => u,
                Err(e) => return e.code(),
            };
            // SAFETY: ppv just zeroed; query writes a valid refcounted pointer.
            match unsafe { unknown.query(riid, ppv).ok() } {
                Ok(()) => S_OK,
                Err(e) => e.code(),
            }
        })
    })
}
