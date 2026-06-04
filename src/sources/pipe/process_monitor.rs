//! Lightweight Windows print-pipeline process monitor.
//!
//! The filter DLL cannot log before Windows calls `StartOperation`. This
//! daemon-side task covers that blind spot by recording when
//! `PrintFilterPipelineSvc.exe` processes appear or disappear.

#![cfg(windows)]

use std::io;
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};

const PRINT_FILTER_PROCESS: &str = "PrintFilterPipelineSvc.exe";
const POLL_INTERVAL: Duration = Duration::from_secs(1);

pub fn spawn() -> tokio::task::JoinHandle<()> {
    tokio::spawn(run())
}

async fn run() {
    tracing::info!(
        process_name = PRINT_FILTER_PROCESS,
        poll_interval_ms = POLL_INTERVAL.as_millis() as u64,
        "print pipeline process monitor starting"
    );

    let mut last_pids: Option<Vec<u32>> = None;
    loop {
        match print_filter_pipeline_pids() {
            Ok(pids) => {
                if last_pids.as_ref() != Some(&pids) {
                    let previous = last_pids.as_deref().unwrap_or(&[]);
                    let added: Vec<u32> = pids
                        .iter()
                        .copied()
                        .filter(|pid| !previous.contains(pid))
                        .collect();
                    let removed: Vec<u32> = previous
                        .iter()
                        .copied()
                        .filter(|pid| !pids.contains(pid))
                        .collect();
                    tracing::info!(
                        process_name = PRINT_FILTER_PROCESS,
                        pids = ?pids,
                        added = ?added,
                        removed = ?removed,
                        "print pipeline process set changed"
                    );
                    last_pids = Some(pids);
                }
            }
            Err(err) => {
                tracing::warn!(
                    process_name = PRINT_FILTER_PROCESS,
                    error = %err,
                    "print pipeline process monitor poll failed"
                );
            }
        }

        tokio::time::sleep(POLL_INTERVAL).await;
    }
}

fn print_filter_pipeline_pids() -> io::Result<Vec<u32>> {
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }
        .map_err(|err| io::Error::new(io::ErrorKind::Other, err.to_string()))?;
    let _snapshot = HandleGuard(snapshot);

    let mut entry = PROCESSENTRY32W::default();
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;

    let mut pids = Vec::new();
    let mut has_entry = unsafe { Process32FirstW(snapshot, &mut entry).is_ok() };
    while has_entry {
        if process_name(&entry).eq_ignore_ascii_case(PRINT_FILTER_PROCESS) {
            pids.push(entry.th32ProcessID);
        }
        has_entry = unsafe { Process32NextW(snapshot, &mut entry).is_ok() };
    }
    pids.sort_unstable();
    Ok(pids)
}

fn process_name(entry: &PROCESSENTRY32W) -> String {
    let len = entry
        .szExeFile
        .iter()
        .position(|ch| *ch == 0)
        .unwrap_or(entry.szExeFile.len());
    String::from_utf16_lossy(&entry.szExeFile[..len])
}

struct HandleGuard(HANDLE);

impl Drop for HandleGuard {
    fn drop(&mut self) {
        let _ = unsafe { CloseHandle(self.0) };
    }
}
