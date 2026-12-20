//! Blocking pipe fallback for platforms without the Unix polling backend.
use super::Event;
use anyhow::{Context, Result};
use std::{
    io::{self, Read, Write},
    process::Child,
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::{Duration, Instant},
};

struct Chunk {
    stderr: bool,
    bytes: Vec<u8>,
}

type Sender = SyncSender<io::Result<Chunk>>;

pub(super) struct Pipes(Receiver<io::Result<Chunk>>);

fn reader(mut pipe: impl Read + Send + 'static, stderr: bool, tx: Sender) -> Result<()> {
    thread::Builder::new().spawn(move || {
        let mut buf = [0; 8192];
        loop {
            match pipe.read(&mut buf) {
                Ok(0) => break,
                Ok(size) => {
                    if tx
                        .send(Ok(Chunk {
                            stderr,
                            bytes: buf[..size].to_vec(),
                        }))
                        .is_err()
                    {
                        break;
                    }
                }
                Err(error) => {
                    let _ = tx.send(Err(error));
                    break;
                }
            }
        }
    })?;
    Ok(())
}

impl Pipes {
    pub(super) fn new(child: &mut Child, input: Option<Vec<u8>>) -> Result<Self> {
        let (tx, rx) = mpsc::sync_channel(16);
        reader(
            child.stdout.take().context("missing stdout pipe")?,
            false,
            tx.clone(),
        )?;
        reader(
            child.stderr.take().context("missing stderr pipe")?,
            true,
            tx.clone(),
        )?;
        if let (Some(mut pipe), Some(input)) = (child.stdin.take(), input) {
            thread::Builder::new().spawn(move || {
                if let Err(error) = pipe.write_all(&input) {
                    let _ = tx.send(Err(error));
                }
            })?;
        }
        Ok(Self(rx))
    }

    pub(super) fn pump(
        &mut self,
        timeout: Duration,
        handle: &mut impl FnMut(Event<'_>) -> Result<()>,
    ) -> Result<()> {
        match self.0.recv_timeout(timeout) {
            Ok(data) => dispatch(data?, handle)?,
            Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(timeout),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
        Ok(())
    }

    pub(super) fn finish(
        &mut self,
        handle: &mut impl FnMut(Event<'_>) -> Result<()>,
    ) -> Result<()> {
        let deadline = Instant::now() + Duration::from_millis(100);
        while Instant::now() < deadline {
            let Ok(data) = self
                .0
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            else {
                break;
            };
            dispatch(data?, handle)?;
        }
        Ok(())
    }
}

fn dispatch(data: Chunk, handle: &mut impl FnMut(Event<'_>) -> Result<()>) -> Result<()> {
    if data.stderr {
        handle(Event::Stderr(&data.bytes))
    } else {
        handle(Event::Stdout(&data.bytes))
    }
}

pub(super) fn kill(child: &mut Child) {
    let _ = child.kill();
}

pub(super) fn terminate(child: &mut Child) {
    kill(child);
}
