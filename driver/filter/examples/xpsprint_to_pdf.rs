#![cfg(windows)]

use std::ffi::c_void;
use std::path::PathBuf;
use std::time::Instant;
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT, WIN32_ERROR,
};
use windows::Win32::Storage::Xps::Printing::{
    IXpsPrintJob, IXpsPrintJobStream, StartXpsPrintJob, XPS_JOB_COMPLETED, XPS_JOB_STATUS,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{CreateEventW, WaitForSingleObject};
use windows::core::{PCWSTR, Result};

const DEFAULT_PRINTER: &str = "Microsoft Print to PDF";
const WAIT_TIMEOUT_MS: u32 = 120_000;
const OPENXPS_NS: &[u8] = b"http://schemas.openxps.org/oxps/v1.0";
const MSXPS_NS: &[u8] = b"http://schemas.microsoft.com/xps/2005/06";
const MINIMAL_PRINT_TICKET: &[u8] = br#"<?xml version="1.0" encoding="UTF-8"?>
<psf:PrintTicket
  xmlns:psf="http://schemas.microsoft.com/windows/2003/08/printing/printschemaframework"
  xmlns:psk="http://schemas.microsoft.com/windows/2003/08/printing/printschemakeywords"
  version="1" />"#;

fn main() -> Result<()> {
    let mut args = std::env::args_os().skip(1);
    let input = args
        .next()
        .map(PathBuf::from)
        .expect("usage: xpsprint_to_pdf <input.xps> <output.pdf> [printer]");
    let output = args
        .next()
        .map(PathBuf::from)
        .expect("usage: xpsprint_to_pdf <input.xps> <output.pdf> [printer]");
    let printer = args
        .next()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| DEFAULT_PRINTER.to_string());

    if let Some(parent) = output.parent() {
        std::fs::create_dir_all(parent).expect("create output parent");
    }
    if output.exists() {
        std::fs::remove_file(&output).expect("remove old output");
    }

    let started = Instant::now();
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
    let input_bytes = prepare_input_bytes(&input);
    let result = unsafe { run(&printer, &input_bytes, &output) };
    unsafe { CoUninitialize() };
    result?;

    let size = std::fs::metadata(&output)
        .map(|m| m.len())
        .unwrap_or_default();
    println!(
        "xpsprint_to_pdf ok printer=\"{}\" input=\"{}\" output=\"{}\" bytes={} elapsed_ms={}",
        printer,
        input.display(),
        output.display(),
        size,
        started.elapsed().as_millis()
    );
    Ok(())
}

unsafe fn run(printer: &str, input_bytes: &[u8], output: &PathBuf) -> Result<()> {
    let printer_w = wide_null(printer);
    let job_w = wide_null("PrintDog StartXpsPrintJob demo");
    let output_w = wide_null(&output.display().to_string());
    let completion_event = unsafe { CreateEventW(None, true, false, None)? };
    let _event_guard = HandleGuard(completion_event);

    let mut job: Option<IXpsPrintJob> = None;
    let mut document_stream: Option<IXpsPrintJobStream> = None;
    let mut ticket_stream: Option<IXpsPrintJobStream> = None;
    unsafe {
        StartXpsPrintJob(
            PCWSTR(printer_w.as_ptr()),
            PCWSTR(job_w.as_ptr()),
            PCWSTR(output_w.as_ptr()),
            HANDLE::default(),
            completion_event,
            &[],
            &mut job,
            &mut document_stream,
            &mut ticket_stream,
        )?;
    }

    if let Some(stream) = ticket_stream.take() {
        write_bytes_to_stream(MINIMAL_PRINT_TICKET, &stream)?;
        unsafe { stream.Close()? };
    }

    let stream = document_stream.expect("StartXpsPrintJob did not return a document stream");
    write_bytes_to_stream(input_bytes, &stream)?;
    unsafe { stream.Close()? };

    let wait = unsafe { WaitForSingleObject(completion_event, WAIT_TIMEOUT_MS) };
    if wait == WAIT_TIMEOUT {
        if let Some(job) = &job {
            let _ = unsafe { job.Cancel() };
        }
        panic!("StartXpsPrintJob timed out after {} ms", WAIT_TIMEOUT_MS);
    }
    if wait != WAIT_OBJECT_0 {
        panic!("WaitForSingleObject failed: {:?}", WIN32_ERROR(wait.0));
    }

    let Some(job) = job else {
        return Ok(());
    };
    let mut status = XPS_JOB_STATUS::default();
    unsafe { job.GetJobStatus(&mut status)? };
    println!(
        "job_id={} completion={:?} status={:?} current_page={} total_pages={}",
        status.jobId,
        status.completion,
        status.jobStatus,
        status.currentPage,
        status.currentPageTotal
    );
    if status.completion != XPS_JOB_COMPLETED {
        panic!(
            "XPS print job did not complete: completion={:?} status={:?}",
            status.completion, status.jobStatus
        );
    }
    Ok(())
}

fn prepare_input_bytes(path: &PathBuf) -> Vec<u8> {
    let raw = std::fs::read(path).expect("read input XPS");
    let normalized = printdog_filter::xps::normalize_piecewise_package(&raw).unwrap_or(raw);
    replace_bytes(&normalized, OPENXPS_NS, MSXPS_NS)
}

fn write_bytes_to_stream(bytes: &[u8], stream: &IXpsPrintJobStream) -> Result<()> {
    for chunk in bytes.chunks(64 * 1024) {
        let mut written = 0u32;
        unsafe {
            stream
                .Write(
                    chunk.as_ptr() as *const c_void,
                    chunk.len() as u32,
                    Some(&mut written),
                )
                .ok()?;
        }
        if written != chunk.len() as u32 {
            panic!(
                "short Write to IXpsPrintJobStream: {written}/{}",
                chunk.len()
            );
        }
    }
    Ok(())
}

fn replace_bytes(input: &[u8], from: &[u8], to: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0usize;
    while i < input.len() {
        if input[i..].starts_with(from) {
            out.extend_from_slice(to);
            i += from.len();
        } else {
            out.push(input[i]);
            i += 1;
        }
    }
    out
}

fn wide_null(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.0);
        }
    }
}
