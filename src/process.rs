//! Deadline-aware child execution for explicit shell commands and local OCR.
//! The child, its pipes, and its cleanup all share the same lifetime.

use anyhow::{Context, Result};
use std::{
    process::{Child, Command, ExitStatus, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

#[cfg(all(unix, not(target_os = "macos")))]
mod unix;
#[cfg(all(unix, not(target_os = "macos")))]
use unix as platform;
#[cfg(not(all(unix, not(target_os = "macos"))))]
mod portable;
#[cfg(not(all(unix, not(target_os = "macos"))))]
use portable as platform;

const POLL_INTERVAL: Duration = Duration::from_millis(20);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Termination {
    Exited,
    TimedOut,
    Cancelled,
}

#[derive(Clone, Default)]
pub struct CancellationToken {
    cancelled: Arc<AtomicBool>,
}

impl CancellationToken {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }
}

pub(crate) enum Event<'a> {
    Stdout(&'a [u8]),
    Stderr(&'a [u8]),
    Tick,
}

pub(crate) struct Outcome {
    pub status: Option<ExitStatus>,
    pub termination: Termination,
}

struct ManagedChild {
    child: Child,
    reaped: bool,
}

impl Drop for ManagedChild {
    fn drop(&mut self) {
        // Pipe setup, I/O, and consumer errors must also reap the child.
        if !self.reaped {
            platform::kill(&mut self.child);
            let _ = self.child.wait();
        }
    }
}

pub(crate) fn run(
    command: &mut Command,
    input: Option<Vec<u8>>,
    timeout: Duration,
    cancellation: &CancellationToken,
    mut handle: impl FnMut(Event<'_>) -> Result<()>,
) -> Result<Outcome> {
    if cancellation.is_cancelled() {
        return Ok(Outcome {
            status: None,
            termination: Termination::Cancelled,
        });
    }
    let start = Instant::now();
    command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::os::unix::process::CommandExt;
        command.process_group(0);
    }
    let mut process = ManagedChild {
        child: command.spawn().context("failed to start child process")?,
        reaped: false,
    };
    let mut pipes = platform::Pipes::new(&mut process.child, input)?;
    loop {
        let remaining = timeout.saturating_sub(start.elapsed());
        if cancellation.is_cancelled() || remaining.is_zero() {
            let termination = if cancellation.is_cancelled() {
                Termination::Cancelled
            } else {
                Termination::TimedOut
            };
            platform::terminate(&mut process.child);
            let status = process
                .child
                .wait()
                .context("failed to reap child process")?;
            process.reaped = true;
            return Ok(Outcome {
                status: Some(status),
                termination,
            });
        }

        if let Some(status) = process
            .child
            .try_wait()
            .context("failed to inspect child process")?
        {
            process.reaped = true;
            // A background descendant can inherit either output descriptor.
            // Drain buffered data, but never wait indefinitely for its EOF.
            pipes.finish(&mut handle)?;
            return Ok(Outcome {
                status: Some(status),
                termination: Termination::Exited,
            });
        }
        pipes.pump(remaining.min(POLL_INTERVAL), &mut handle)?;
        handle(Event::Tick)?;
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    use super::*;

    fn shell(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.arg("-c").arg(script);
        command
    }

    #[test]
    fn blocked_input_obeys_the_same_deadline_as_the_child() {
        let start = Instant::now();
        let outcome = run(
            &mut shell("exec sleep 3"),
            Some(vec![1; 1024 * 1024]),
            Duration::from_millis(120),
            &CancellationToken::new(),
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(outcome.termination, Termination::TimedOut);
        assert!(start.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn inherited_pipes_do_not_hold_completed_commands_open() {
        let mut stdout = Vec::new();
        let start = Instant::now();
        let outcome = run(
            &mut shell("sleep 1 & printf done"),
            None,
            Duration::from_secs(2),
            &CancellationToken::new(),
            |event| {
                if let Event::Stdout(bytes) = event {
                    stdout.extend_from_slice(bytes);
                }
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(outcome.termination, Termination::Exited);
        assert_eq!(stdout, b"done");
        assert!(start.elapsed() < Duration::from_millis(800));
    }

    #[test]
    fn pipes_move_large_input_and_output_without_deadlock_or_lost_tail() {
        let input = vec![0xab; 512 * 1024];
        let mut output = Vec::new();
        let outcome = run(
            &mut Command::new("cat"),
            Some(input.clone()),
            Duration::from_secs(3),
            &CancellationToken::new(),
            |event| {
                if let Event::Stdout(bytes) = event {
                    output.extend_from_slice(bytes);
                }
                Ok(())
            },
        )
        .unwrap();
        assert!(outcome.status.unwrap().success());
        assert_eq!(output, input);
    }

    #[test]
    fn cancellation_before_start_never_launches_the_program() {
        let token = CancellationToken::new();
        token.cancel();
        let outcome = run(
            &mut Command::new("does-not-exist"),
            None,
            Duration::from_secs(1),
            &token,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(outcome.termination, Termination::Cancelled);
        assert!(outcome.status.is_none());
    }
}
