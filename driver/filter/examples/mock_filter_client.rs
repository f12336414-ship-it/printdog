//! Rust mock filter client.
//!
//! Sends a single wire-v1 frame to a running PrintDog daemon's pipe acceptor.
//! Functionally equivalent to `scripts/v4_mock_filter.ps1`, but:
//!  - exercises `printdog-filter::ipc::pipe_client::PipeClient` on a real
//!    Windows Named Pipe (the unit tests only cover `tokio::io::duplex`)
//!  - keeps the byte-level wire spec verifiable from a single language
//!  - usable from Rust integration scripts and CI without leaving cargo
//!
//! Usage:
//!     cargo run --example mock_filter_client -p printdog-filter --release -- \
//!         --pipe '\\.\pipe\printdog\spool\v1' \
//!         --job-name 'rust-mock-1' \
//!         --pdf path/to/test.pdf
//!
//! All flags are optional; defaults match the daemon's defaults.

#![cfg(windows)]

use printdog_filter::ipc::FrameFlags;
use printdog_filter::ipc::pipe_client::{DEFAULT_PIPE_NAME, PipeClient};
use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, Instant};

const DEFAULT_TIMEOUT_MS: u64 = 5_000;

#[derive(Debug)]
struct Args {
    pipe_name: String,
    job_uuid: String,
    job_name: String,
    pdf_path: Option<PathBuf>,
    abort: bool,
    connect_timeout_ms: u64,
}

impl Args {
    fn parse() -> Self {
        let mut pipe_name =
            std::env::var("PRINTDOG_PIPE_NAME").unwrap_or_else(|_| DEFAULT_PIPE_NAME.to_string());
        let mut job_uuid = generate_uuid();
        let mut job_name = format!("rust-mock-{}", &job_uuid[0..8]);
        let mut pdf_path: Option<PathBuf> = None;
        let mut abort = false;
        let mut connect_timeout_ms = DEFAULT_TIMEOUT_MS;

        let mut iter = std::env::args().skip(1);
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--pipe" => pipe_name = iter.next().expect("--pipe requires a value"),
                "--job-uuid" => job_uuid = iter.next().expect("--job-uuid requires a value"),
                "--job-name" => job_name = iter.next().expect("--job-name requires a value"),
                "--pdf" => {
                    pdf_path = Some(PathBuf::from(iter.next().expect("--pdf requires a path")));
                }
                "--abort" => abort = true,
                "--timeout-ms" => {
                    let v = iter.next().expect("--timeout-ms requires a value");
                    connect_timeout_ms = v.parse().expect("--timeout-ms must be a number");
                }
                "-h" | "--help" => {
                    print_usage();
                    std::process::exit(0);
                }
                other => {
                    eprintln!("unknown argument: {other}");
                    print_usage();
                    std::process::exit(2);
                }
            }
        }

        Self {
            pipe_name,
            job_uuid,
            job_name,
            pdf_path,
            abort,
            connect_timeout_ms,
        }
    }
}

fn print_usage() {
    eprintln!(
        "Usage: mock_filter_client [options]\n\
         \n\
         --pipe <NAME>          Pipe path (default: {})\n\
         --job-uuid <UUID>      job_uuid for the ticket (default: random GUID)\n\
         --job-name <NAME>      Display name (default: rust-mock-<short>)\n\
         --pdf <PATH>           Send the contents of this file as the PDF body\n\
                                (default: a tiny inline %PDF stub)\n\
         --abort                Send an ABORT frame (no PDF body)\n\
         --timeout-ms <N>       Connect timeout in milliseconds (default: {})\n\
         --help                 Print this message\n",
        DEFAULT_PIPE_NAME, DEFAULT_TIMEOUT_MS
    );
}

fn generate_uuid() -> String {
    use windows::Win32::System::Com::CoCreateGuid;
    // SAFETY: CoCreateGuid is documented as effectively infallible on a
    // properly initialized Windows runtime. Falling back to zeros gives a
    // useful but rejected sentinel UUID, exactly what we want for diagnostics.
    let guid = unsafe { CoCreateGuid().unwrap_or(windows::core::GUID::zeroed()) };
    let mut b = [0u8; 16];
    b[0..4].copy_from_slice(&guid.data1.to_be_bytes());
    b[4..6].copy_from_slice(&guid.data2.to_be_bytes());
    b[6..8].copy_from_slice(&guid.data3.to_be_bytes());
    b[8..16].copy_from_slice(&guid.data4);
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0],
        b[1],
        b[2],
        b[3],
        b[4],
        b[5],
        b[6],
        b[7],
        b[8],
        b[9],
        b[10],
        b[11],
        b[12],
        b[13],
        b[14],
        b[15],
    )
}

fn pdf_stub() -> Vec<u8> {
    // Minimal valid PDF skeleton. Daemon won't crack it open — for P1 the
    // daemon just stores the bytes — but a real PDF reader can.
    b"%PDF-1.7\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n\
      2 0 obj<</Type/Pages/Count 0/Kids[]>>endobj\n\
      xref\n0 3\n0000000000 65535 f\n0000000010 00000 n\n0000000060 00000 n\n\
      trailer<</Size 3/Root 1 0 R>>\nstartxref\n115\n%%EOF\n"
        .to_vec()
}

fn build_ticket(job_uuid: &str, job_name: &str, abort: bool) -> String {
    if abort {
        format!(
            r#"{{"version":1,"job_uuid":"{job_uuid}","job_name":"{job_name}","extra":{{"reason":"rust-mock-abort"}}}}"#
        )
    } else {
        format!(
            r#"{{"version":1,"job_uuid":"{job_uuid}","job_name":"{job_name}","source_app":"mock_filter_client"}}"#
        )
    }
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let args = Args::parse();

    let pdf_bytes = if args.abort {
        Vec::new()
    } else if let Some(path) = args.pdf_path.as_ref() {
        let mut f = std::fs::File::open(path)?;
        let mut buf = Vec::new();
        f.read_to_end(&mut buf)?;
        buf
    } else {
        pdf_stub()
    };

    let ticket = build_ticket(&args.job_uuid, &args.job_name, args.abort);
    let ticket_bytes = ticket.as_bytes();

    println!(
        "mock_filter_client: pipe={} job_uuid={} ticket={}B pdf={}B abort={}",
        args.pipe_name,
        args.job_uuid,
        ticket_bytes.len(),
        pdf_bytes.len(),
        args.abort
    );

    let started = Instant::now();
    let mut pipe = PipeClient::connect(
        &args.pipe_name,
        Duration::from_millis(args.connect_timeout_ms),
    )?;

    let flags = if args.abort {
        FrameFlags::ABORT
    } else {
        FrameFlags::empty()
    };
    pipe.write_header(flags, ticket_bytes.len() as u32, pdf_bytes.len() as u64)?;
    pipe.write_ticket(ticket_bytes)?;
    if !pdf_bytes.is_empty() {
        // Send in 64 KiB chunks to mirror the production filter's streaming.
        for chunk in pdf_bytes.chunks(64 * 1024) {
            pipe.write_pdf_chunk(chunk)?;
        }
    }
    pipe.write_trailer()?;
    drop(pipe);

    println!(
        "mock_filter_client: frame written in {} ms",
        started.elapsed().as_millis()
    );
    println!("{}", args.job_uuid); // last line = uuid for shell consumers
    Ok(())
}

#[cfg(not(windows))]
fn main() {
    eprintln!("mock_filter_client is Windows-only.");
    std::process::exit(2);
}
