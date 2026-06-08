use crate::config::{Config, PrintCommandConfig};
use crate::models::Job;
use crate::perf;
use anyhow::{Context, Result, anyhow};
use std::path::Path;
use std::process::{ExitStatus, Stdio};
use std::sync::Arc;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;
use tokio::time::{Duration, sleep, timeout};

pub async fn dispatch(config: Arc<Config>, job: &Job) -> Result<String> {
    let dispatch_started = std::time::Instant::now();
    let path = Path::new(&job.file_path);
    if !path.exists() {
        return Err(anyhow!("job file does not exist: {}", path.display()));
    }

    let print_mode = config.print.mode.clone();
    let result = match print_mode.as_str() {
        "dry-run" => {
            let delay_ms = config.print.dry_run_delay_ms;
            if delay_ms > 0 {
                sleep(Duration::from_millis(delay_ms)).await;
            }
            Ok(format!(
                "dry-run accepted {} for printer {}",
                path.display(),
                job.printer
            ))
        }
        "command" => {
            let command = config
                .print
                .command
                .as_ref()
                .ok_or_else(|| anyhow!("print.mode=command requires [print.command]"))?;
            run_configured_command(
                command,
                job,
                config.print.timeout_secs,
                config.limits.process_output_capture_bytes,
            )
            .await
        }
        "system" => run_system_print(job, config).await,
        other => Err(anyhow!("unsupported print mode: {other}")),
    };

    match &result {
        Ok(_) => tracing::info!(
            target: "printdog::perf",
            job_id = %job.id,
            printer = %job.printer,
            print_mode = %print_mode,
            duration_ms = perf::elapsed_ms(dispatch_started),
            ok = true,
            "perf print.dispatch"
        ),
        Err(err) => tracing::warn!(
            target: "printdog::perf",
            job_id = %job.id,
            printer = %job.printer,
            print_mode = %print_mode,
            duration_ms = perf::elapsed_ms(dispatch_started),
            ok = false,
            error = %err,
            "perf print.dispatch"
        ),
    }

    result
}

async fn run_system_print(job: &Job, config: Arc<Config>) -> Result<String> {
    let path = Path::new(&job.file_path);
    if let Some(command) = config.print.command.as_ref() {
        return run_configured_command(
            command,
            job,
            config.print.timeout_secs,
            config.limits.process_output_capture_bytes,
        )
        .await;
    }

    #[cfg(windows)]
    {
        let path = escape_powershell_single_quoted(&path.to_string_lossy());
        let script = format!("Start-Process -FilePath '{path}' -Verb Print -Wait");
        let mut command = Command::new("powershell");
        command.arg("-NoProfile").arg("-Command").arg(script);
        run_with_timeout(
            &mut command,
            config.print.timeout_secs,
            config.limits.process_output_capture_bytes,
        )
        .await
    }

    #[cfg(not(windows))]
    {
        let mut command = Command::new("lp");
        if !job.printer.trim().is_empty() && job.printer != "default" {
            command.arg("-d").arg(&job.printer);
        }
        command.arg(path);
        run_with_timeout(
            &mut command,
            config.print.timeout_secs,
            config.limits.process_output_capture_bytes,
        )
        .await
    }
}

async fn run_configured_command(
    command: &PrintCommandConfig,
    job: &Job,
    timeout_secs: u64,
    capture_bytes: usize,
) -> Result<String> {
    let (program, args) = expanded_command_parts(command, job);
    if program.trim().is_empty() {
        return Err(anyhow!("print.command.program is required"));
    }

    let mut child = Command::new(program);
    child.args(args);
    run_with_timeout(&mut child, timeout_secs, capture_bytes).await
}

async fn run_with_timeout(
    command: &mut Command,
    timeout_secs: u64,
    capture_bytes: usize,
) -> Result<String> {
    command.kill_on_drop(true);
    command.stdin(Stdio::null());
    command.stdout(Stdio::piped());
    command.stderr(Stdio::piped());

    let mut child = command.spawn().context("failed to start print command")?;
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let capture_bytes = capture_bytes.max(1);
    let stdout_task =
        tokio::spawn(async move { capture_child_stream(stdout, capture_bytes).await });
    let stderr_task =
        tokio::spawn(async move { capture_child_stream(stderr, capture_bytes).await });

    let status = match timeout(Duration::from_secs(timeout_secs.max(1)), child.wait()).await {
        Ok(status) => status.context("failed to wait for print command")?,
        Err(_) => {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let _ = stdout_task.await;
            let _ = stderr_task.await;
            return Err(anyhow!("print command timed out"));
        }
    };
    let stdout = stdout_task
        .await
        .context("stdout capture task failed")?
        .context("failed to capture stdout")?;
    let stderr = stderr_task
        .await
        .context("stderr capture task failed")?
        .context("failed to capture stderr")?;
    let output = CapturedOutput {
        status,
        stdout,
        stderr,
    };
    output_to_result(output)
}

async fn capture_child_stream<R>(
    reader: Option<R>,
    capture_bytes: usize,
) -> std::io::Result<StreamCapture>
where
    R: AsyncRead + Unpin,
{
    let mut capture = StreamCapture::new(capture_bytes);
    let Some(mut reader) = reader else {
        return Ok(capture);
    };
    let mut buf = [0_u8; 8192];
    loop {
        let read = reader.read(&mut buf).await?;
        if read == 0 {
            break;
        }
        capture.push(&buf[..read]);
    }
    Ok(capture)
}

fn output_to_result(output: CapturedOutput) -> Result<String> {
    let stdout = output.stdout.into_string().trim().to_string();
    let stderr = output.stderr.into_string().trim().to_string();
    if output.status.success() {
        if stdout.is_empty() {
            Ok("print command completed".to_string())
        } else {
            Ok(stdout)
        }
    } else {
        let detail = if stderr.is_empty() { &stdout } else { &stderr };
        Err(anyhow!(
            "print command exited with {}{}{}",
            output.status,
            if detail.is_empty() { "" } else { ": " },
            detail
        ))
    }
}

struct CapturedOutput {
    status: ExitStatus,
    stdout: StreamCapture,
    stderr: StreamCapture,
}

#[derive(Debug)]
struct StreamCapture {
    head: Vec<u8>,
    tail: Vec<u8>,
    total_read: u64,
    max_bytes: usize,
}

impl StreamCapture {
    fn new(max_bytes: usize) -> Self {
        let max_bytes = max_bytes.max(1);
        Self {
            head: Vec::with_capacity((max_bytes / 2).min(1024)),
            tail: Vec::new(),
            total_read: 0,
            max_bytes,
        }
    }

    fn push(&mut self, mut bytes: &[u8]) {
        self.total_read = self.total_read.saturating_add(bytes.len() as u64);
        let head_limit = self.head_limit();
        let head_remaining = head_limit.saturating_sub(self.head.len());
        if head_remaining > 0 {
            let take = head_remaining.min(bytes.len());
            self.head.extend_from_slice(&bytes[..take]);
            bytes = &bytes[take..];
        }

        if !bytes.is_empty() {
            self.tail.extend_from_slice(bytes);
            let tail_limit = self.tail_limit();
            if self.tail.len() > tail_limit {
                let drop_len = self.tail.len() - tail_limit;
                self.tail.drain(..drop_len);
            }
        }
    }

    fn into_string(self) -> String {
        String::from_utf8_lossy(&self.into_bytes()).into_owned()
    }

    fn into_bytes(self) -> Vec<u8> {
        if !self.is_truncated() {
            let mut out = self.head;
            out.extend_from_slice(&self.tail);
            return out;
        }

        let omitted = self
            .total_read
            .saturating_sub((self.head.len() + self.tail.len()) as u64);
        let marker = format!("\n...[truncated {omitted} bytes]...\n");
        let mut out = Vec::with_capacity(self.head.len() + marker.len() + self.tail.len());
        out.extend_from_slice(&self.head);
        out.extend_from_slice(marker.as_bytes());
        out.extend_from_slice(&self.tail);
        out
    }

    fn is_truncated(&self) -> bool {
        self.total_read > self.max_bytes as u64
    }

    fn head_limit(&self) -> usize {
        self.max_bytes / 2
    }

    fn tail_limit(&self) -> usize {
        self.max_bytes - self.head_limit()
    }
}

fn expanded_command_parts(command: &PrintCommandConfig, job: &Job) -> (String, Vec<String>) {
    (
        expand_command_token(&command.program, job),
        command
            .args
            .iter()
            .map(|arg| expand_command_token(arg, job))
            .collect(),
    )
}

fn expand_command_token(value: &str, job: &Job) -> String {
    value
        .replace("{file}", &job.file_path)
        .replace("{printer}", &job.printer)
        .replace("{job_id}", &job.id)
        .replace("{name}", job.name.as_deref().unwrap_or_default())
        .replace(
            "{original_filename}",
            job.original_filename.as_deref().unwrap_or_default(),
        )
}

#[cfg(windows)]
fn escape_powershell_single_quoted(value: &str) -> String {
    value.replace('\'', "''")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_print_command_without_shell() {
        let command = PrintCommandConfig {
            program: "lp".to_string(),
            args: vec![
                "-d".to_string(),
                "{printer}".to_string(),
                "{file}".to_string(),
            ],
        };
        let job = Job {
            id: "job_test".to_string(),
            name: Some("invoice".to_string()),
            printer: "office-a; rm -rf /".to_string(),
            status: crate::models::JobStatus::Queued,
            original_filename: Some("input.pdf".to_string()),
            file_path: "data/jobs/a/input.pdf".to_string(),
            metadata_path: "data/jobs/a/metadata.json".to_string(),
            content_type: Some("application/pdf".to_string()),
            size_bytes: 12,
            idempotency_key: None,
            webhook_url: None,
            attempts: 0,
            max_attempts: 3,
            last_error: None,
            created_at: crate::models::now(),
            updated_at: crate::models::now(),
            queued_at: None,
            started_at: None,
            completed_at: None,
            canceled_at: None,
            storage_mode: "internal".to_string(),
            output_path: None,
            output_filename: None,
            output_sha256: None,
            previous_output_exists: None,
            previous_output_size_bytes: None,
            previous_output_sha256: None,
            previous_output_modified_at: None,
            source_job_name: None,
            source_document_name: None,
        };
        let (program, args) = expanded_command_parts(&command, &job);
        assert_eq!(program, "lp");
        assert_eq!(args[0], "-d");
        assert_eq!(args[1], "office-a; rm -rf /");
        assert_eq!(args[2], "data/jobs/a/input.pdf");
    }

    #[test]
    fn stream_capture_keeps_head_and_tail_when_truncated() {
        let mut capture = StreamCapture::new(8);

        capture.push(b"abcdefghij");

        let output = capture.into_string();
        assert!(output.starts_with("abcd"));
        assert!(output.contains("truncated 2 bytes"));
        assert!(output.ends_with("ghij"));
    }
}
