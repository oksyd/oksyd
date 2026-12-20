use anyhow::{Context, Result, bail};
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    process::{Pid, Signal, kill_process_group},
};
use std::{
    io::{self, Read, Write},
    os::fd::AsFd,
    process::{Child, ChildStderr, ChildStdin, ChildStdout},
    time::Duration,
};

use super::Event;

pub(super) struct Pipes {
    stdin: Option<ChildStdin>,
    input: Vec<u8>,
    written: usize,
    stdout: Option<ChildStdout>,
    stderr: Option<ChildStderr>,
}

fn nonblocking<T: AsFd>(pipe: &T) -> Result<()> {
    fcntl_setfl(pipe, fcntl_getfl(pipe)? | OFlags::NONBLOCK)?;
    Ok(())
}

impl Pipes {
    pub(super) fn new(child: &mut Child, input: Option<Vec<u8>>) -> Result<Self> {
        let stdout = child.stdout.take().context("missing stdout pipe")?;
        let stderr = child.stderr.take().context("missing stderr pipe")?;
        nonblocking(&stdout)?;
        nonblocking(&stderr)?;
        if let Some(stdin) = child.stdin.as_ref() {
            nonblocking(stdin)?;
        }
        Ok(Self {
            stdin: child.stdin.take(),
            input: input.unwrap_or_default(),
            written: 0,
            stdout: Some(stdout),
            stderr: Some(stderr),
        })
    }

    pub(super) fn pump(
        &mut self,
        timeout: Duration,
        handle: &mut impl FnMut(Event<'_>) -> Result<()>,
    ) -> Result<()> {
        let mut pipes = Vec::with_capacity(3);
        if let Some(pipe) = &self.stdin {
            pipes.push(PollFd::new(pipe, PollFlags::OUT));
        }
        if let Some(pipe) = &self.stdout {
            pipes.push(PollFd::new(pipe, PollFlags::IN));
        }
        if let Some(pipe) = &self.stderr {
            pipes.push(PollFd::new(pipe, PollFlags::IN));
        }
        let timeout = Timespec::try_from(timeout).context("invalid process polling timeout")?;
        match poll(&mut pipes, Some(&timeout)) {
            Ok(0) | Err(rustix::io::Errno::INTR) => return Ok(()),
            Ok(_) => {}
            Err(error) => return Err(error.into()),
        }
        if let Some(stdin) = self.stdin.as_mut() {
            match stdin.write(&self.input[self.written..]) {
                Ok(0) if self.written < self.input.len() => bail!("child stopped accepting input"),
                Ok(n) => self.written += n,
                Err(error) if retryable(&error) => {}
                Err(error) => return Err(error).context("failed to send input to child process"),
            }
            if self.written == self.input.len() {
                self.stdin.take();
                self.input = Vec::new();
                self.written = 0;
            }
        }
        self.read_ready(handle)?;
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        handle: &mut impl FnMut(Event<'_>) -> Result<()>,
    ) -> Result<()> {
        if self.written < self.input.len() {
            bail!("child exited before accepting all input");
        }
        for _ in 0..16 {
            if !self.read_ready(handle)? {
                break;
            }
        }
        Ok(())
    }

    fn read_ready(&mut self, handle: &mut impl FnMut(Event<'_>) -> Result<()>) -> Result<bool> {
        let stdout = drain(&mut self.stdout, |bytes| handle(Event::Stdout(bytes)))?;
        let stderr = drain(&mut self.stderr, |bytes| handle(Event::Stderr(bytes)))?;
        Ok(stdout || stderr)
    }
}

fn retryable(error: &io::Error) -> bool {
    matches!(
        error.kind(),
        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
    )
}

// Bound each burst so continuous output on one pipe cannot starve the other,
// the cancellation flag, or the timeout.
fn drain<R: Read>(pipe: &mut Option<R>, mut push: impl FnMut(&[u8]) -> Result<()>) -> Result<bool> {
    let Some(reader) = pipe.as_mut() else {
        return Ok(false);
    };
    let mut buffer = [0; 8192];
    for _ in 0..8 {
        match reader.read(&mut buffer) {
            Ok(0) => {
                pipe.take();
                return Ok(false);
            }
            Ok(n) => push(&buffer[..n])?,
            Err(error) if retryable(&error) => return Ok(false),
            Err(error) => return Err(error).context("failed to read child output"),
        }
    }
    Ok(true)
}

fn signal(child: &Child, signal: Signal) {
    if let Ok(raw) = i32::try_from(child.id())
        && let Some(group) = Pid::from_raw(raw)
    {
        let _ = kill_process_group(group, signal);
    }
}

pub(super) fn kill(child: &mut Child) {
    signal(child, Signal::KILL);
    let _ = child.kill();
}

pub(super) fn terminate(child: &mut Child) {
    signal(child, Signal::TERM);
    // Leave the leader unreaped until the group has received its final
    // signal. A child ignoring TERM may outlive its parent.
    std::thread::sleep(Duration::from_millis(100));
    kill(child);
}
