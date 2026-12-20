use std::{
    collections::VecDeque,
    path::{Path, PathBuf},
    process::Command,
    time::{Duration, Instant},
};

use crate::process::{self, Event};
pub use crate::process::{CancellationToken, Termination};
use anyhow::{Result, bail};
use directories::BaseDirs;

const STREAM_OUTPUT_LIMIT: usize = 512 * 1024;
const PROGRESS_INTERVAL: Duration = Duration::from_millis(80);
pub const DEFAULT_TIMEOUT_SECONDS: u32 = 30;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CapturedStream {
    pub text: String,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellOutput {
    pub stdout: CapturedStream,
    pub stderr: CapturedStream,
    pub success: bool,
    pub exit_code: Option<i32>,
    pub termination: Termination,
}

#[derive(Clone, Debug)]
pub struct ExecutionOptions {
    pub executable: Option<PathBuf>,
    pub timeout: Duration,
}

impl Default for ExecutionOptions {
    fn default() -> Self {
        Self {
            executable: None,
            timeout: Duration::from_secs(u64::from(DEFAULT_TIMEOUT_SECONDS)),
        }
    }
}

/// Executes a non-interactive command with the current user's configured shell.
///
/// # Errors
///
/// Returns an error when the command is empty, the shell cannot be started, or
/// its output cannot be collected.
pub fn execute(command: &str) -> Result<ShellOutput> {
    execute_with_options(
        command,
        &ExecutionOptions::default(),
        &CancellationToken::new(),
        |_, _| {},
    )
}

/// Executes a command with bounded output, timeout and cooperative
/// cancellation. The callback receives throttled snapshots while the process
/// is running.
///
/// # Errors
///
/// Returns an error when the command or configured shell is invalid, the
/// process cannot be managed, or its output readers fail.
pub fn execute_with_options(
    command: &str,
    options: &ExecutionOptions,
    cancellation: &CancellationToken,
    mut on_progress: impl FnMut(CapturedStream, CapturedStream),
) -> Result<ShellOutput> {
    let command = command.trim();
    if command.is_empty() {
        bail!("the shell command must not be empty");
    }
    if options.timeout.is_zero() {
        bail!("the shell timeout must be greater than zero");
    }

    let mut process = platform_shell(command, options.executable.as_deref())?;
    if let Some(base_dirs) = BaseDirs::new() {
        process.current_dir(base_dirs.home_dir());
    }
    let mut stdout = BoundedOutput::default();
    let mut stderr = BoundedOutput::default();
    let mut last_progress = Instant::now();
    let mut changed = false;
    let result = process::run(&mut process, None, options.timeout, cancellation, |event| {
        match event {
            Event::Stdout(bytes) => {
                stdout.push(bytes);
                changed = true;
            }
            Event::Stderr(bytes) => {
                stderr.push(bytes);
                changed = true;
            }
            Event::Tick if changed && last_progress.elapsed() >= PROGRESS_INTERVAL => {
                on_progress(stdout.snapshot(), stderr.snapshot());
                last_progress = Instant::now();
                changed = false;
            }
            Event::Tick => {}
        }
        Ok(())
    })?;
    let stdout = stdout.snapshot();
    let stderr = stderr.snapshot();
    on_progress(stdout.clone(), stderr.clone());

    Ok(ShellOutput {
        stdout,
        stderr,
        success: result.termination == Termination::Exited
            && result.status.is_some_and(|s| s.success()),
        exit_code: result.status.and_then(|status| status.code()),
        termination: result.termination,
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn platform_shell(command: &str, configured: Option<&Path>) -> Result<Command> {
    let shell = configured.map_or_else(
        || {
            std::env::var_os("SHELL")
                .filter(|shell| !shell.is_empty())
                .map_or_else(|| PathBuf::from("/bin/bash"), PathBuf::from)
        },
        Path::to_path_buf,
    );
    if !shell.is_absolute() {
        bail!("the configured shell executable must use an absolute path");
    }
    let mut process = Command::new(shell);
    process.arg("-lc").arg(command);
    Ok(process)
}

#[cfg(windows)]
fn platform_shell(command: &str, configured: Option<&Path>) -> Result<Command> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut process = Command::new(configured.unwrap_or_else(|| Path::new("powershell.exe")));
    process
        .args(["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"])
        .arg(command)
        .creation_flags(CREATE_NO_WINDOW);
    Ok(process)
}

#[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
fn platform_shell(_command: &str, _configured: Option<&Path>) -> Result<Command> {
    bail!("shell execution is not supported on this operating system")
}

#[derive(Default)]
struct BoundedOutput {
    bytes: VecDeque<u8>,
    truncated: bool,
}

impl BoundedOutput {
    fn push(&mut self, bytes: &[u8]) {
        if bytes.len() > STREAM_OUTPUT_LIMIT {
            self.bytes.clear();
            self.bytes
                .extend(bytes[bytes.len() - STREAM_OUTPUT_LIMIT..].iter().copied());
            self.truncated = true;
            return;
        }
        let overflow = self
            .bytes
            .len()
            .saturating_add(bytes.len())
            .saturating_sub(STREAM_OUTPUT_LIMIT);
        if overflow > 0 {
            self.bytes.drain(..overflow);
            self.truncated = true;
        }
        self.bytes.extend(bytes.iter().copied());
    }

    fn snapshot(&mut self) -> CapturedStream {
        let bytes = self.bytes.make_contiguous();
        let mut text = String::from_utf8_lossy(bytes).into_owned();
        // Invalid bytes can expand to three-byte replacement characters.
        // Apply the UI limit to the decoded string as well as the raw pipe.
        let start = text.ceil_char_boundary(text.len().saturating_sub(STREAM_OUTPUT_LIMIT));
        if start > 0 {
            text.drain(..start);
        }
        CapturedStream {
            text,
            truncated: self.truncated || start > 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::{
        CancellationToken, ExecutionOptions, STREAM_OUTPUT_LIMIT, Termination, execute_with_options,
    };

    #[test]
    fn output_limit_applies_to_rendered_utf8_and_preserves_the_tail() {
        let mut out = super::BoundedOutput::default();
        out.push(&vec![b'x'; STREAM_OUTPUT_LIMIT]);
        assert!(!out.snapshot().truncated);
        out.push(&vec![0xff; STREAM_OUTPUT_LIMIT]);
        out.push(b"end");
        let output = out.snapshot();
        assert!(output.truncated);
        assert!(output.text.len() <= STREAM_OUTPUT_LIMIT);
        assert!(output.text.ends_with("end"));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn run_shell(command: &str, timeout: Duration) -> super::ShellOutput {
        execute_with_options(
            command,
            &ExecutionOptions {
                executable: Some("/bin/sh".into()),
                timeout,
            },
            &CancellationToken::new(),
            |_, _| {},
        )
        .unwrap()
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn captures_stdout_stderr_and_exit_status() {
        let output = run_shell(
            "printf hello; printf warning >&2; exit 7",
            Duration::from_secs(10),
        );
        assert_eq!(output.stdout.text, "hello");
        assert_eq!(output.stderr.text, "warning");
        assert_eq!(output.exit_code, Some(7));
        assert!(!output.success);
        assert_eq!(output.termination, Termination::Exited);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn oversized_stdout_keeps_the_tail() {
        let output = run_shell(
            &format!("head -c {STREAM_OUTPUT_LIMIT} /dev/zero && printf tail"),
            Duration::from_secs(10),
        );
        assert!(output.success, "{}", output.stderr.text);
        assert!(output.stdout.truncated);
        assert_eq!(output.stdout.text.len(), STREAM_OUTPUT_LIMIT);
        assert!(output.stdout.text.ends_with("tail"));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn timeout_stops_continuous_output() {
        let started = Instant::now();
        let output = run_shell("exec yes output", Duration::from_millis(180));
        assert_eq!(output.termination, Termination::TimedOut);
        assert!(!output.success);
        assert!(output.stdout.text.len() <= STREAM_OUTPUT_LIMIT);
        assert!(started.elapsed() < Duration::from_secs(3));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn cancellation_terminates_descendants() {
        use rustix::process::{Pid, test_kill_process};

        // Let the shell reap its child on TERM instead of relying on PID 1.
        let command = r#"
            sleep 30 &
            trap 'wait' TERM
            printf '\nchild=%s\n' "$!"
            wait
        "#;
        let cancellation = CancellationToken::new();
        let mut child = None;
        let output = execute_with_options(
            command,
            &ExecutionOptions {
                executable: Some("/bin/sh".into()),
                timeout: Duration::from_secs(10),
            },
            &cancellation,
            |stdout, _| {
                // Progress snapshots can contain a partial line or repeat the final one.
                if child.is_none()
                    && let Some((_, line)) = stdout.text.rsplit_once("\nchild=")
                    && let Some(raw) = line.strip_suffix('\n')
                {
                    let pid = Pid::from_raw(raw.parse().expect("invalid child PID"))
                        .expect("missing child PID");
                    test_kill_process(pid).expect("child must be alive before cancellation");
                    child = Some(pid);
                    cancellation.cancel();
                }
            },
        )
        .unwrap();
        let pid = child.expect("shell did not report a child PID");
        assert_eq!(output.termination, Termination::Cancelled);
        assert_eq!(test_kill_process(pid), Err(rustix::io::Errno::SRCH));
    }
}
