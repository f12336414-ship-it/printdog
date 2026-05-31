use crate::config::{Config, PrintCommandConfig};
use crate::models::Job;
use crate::perf;
use anyhow::{Context, Result, anyhow};
use std::path::Path;
use std::process::Output;
use std::sync::Arc;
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
            run_configured_command(command, job, config.print.timeout_secs).await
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
        return run_configured_command(command, job, config.print.timeout_secs).await;
    }

    #[cfg(windows)]
    {
        let path = escape_powershell_single_quoted(&path.to_string_lossy());
        let script = format!("Start-Process -FilePath '{path}' -Verb Print -Wait");
        let mut command = Command::new("powershell");
        command.arg("-NoProfile").arg("-Command").arg(script);
        run_with_timeout(&mut command, config.print.timeout_secs).await
    }

    #[cfg(not(windows))]
    {
        let mut command = Command::new("lp");
        if !job.printer.trim().is_empty() && job.printer != "default" {
            command.arg("-d").arg(&job.printer);
        }
        command.arg(path);
        run_with_timeout(&mut command, config.print.timeout_secs).await
    }
}

async fn run_configured_command(
    command: &PrintCommandConfig,
    job: &Job,
    timeout_secs: u64,
) -> Result<String> {
    let (program, args) = expanded_command_parts(command, job);
    if program.trim().is_empty() {
        return Err(anyhow!("print.command.program is required"));
    }

    let mut child = Command::new(program);
    child.args(args);
    run_with_timeout(&mut child, timeout_secs).await
}

async fn run_with_timeout(command: &mut Command, timeout_secs: u64) -> Result<String> {
    command.kill_on_drop(true);
    let child = command.spawn().context("failed to start print command")?;
    let output = timeout(
        Duration::from_secs(timeout_secs.max(1)),
        child.wait_with_output(),
    )
    .await
    .context("print command timed out")?
    .context("failed to wait for print command")?;
    output_to_result(output)
}

fn output_to_result(output: Output) -> Result<String> {
    let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    if output.status.success() {
        if stdout.is_empty() {
            Ok("print command completed".to_string())
        } else {
            Ok(stdout)
        }
    } else {
        Err(anyhow!(
            "print command exited with {}{}{}",
            output.status,
            if stderr.is_empty() { "" } else { ": " },
            stderr
        ))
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
}
