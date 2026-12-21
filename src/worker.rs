//! Failure boundary for finite background tasks. UI callbacks are never
//! executed inside the unwind boundary, and side effects are never retried.
use std::{
    cell::Cell,
    fmt,
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
    sync::{Mutex, MutexGuard},
    thread,
};

use anyhow::Result;

pub(crate) trait RecoverLock<T> {
    fn lock_recover(&self) -> MutexGuard<'_, T>;
}

impl<T> RecoverLock<T> for Mutex<T> {
    fn lock_recover(&self) -> MutexGuard<'_, T> {
        self.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

#[derive(Debug)]
pub(crate) struct WorkerFailure(&'static str);

impl fmt::Display for WorkerFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for WorkerFailure {}

fn failure(name: &'static str, reason: &'static str) -> anyhow::Error {
    crate::diagnostics::error(name, reason);
    WorkerFailure(reason).into()
}

/// Only wrap independent jobs or read-only renders. The panic hook logs
/// details. Never retry a task that may have already applied side effects.
pub(crate) fn attempt<T>(name: &'static str, task: impl FnOnce() -> T) -> Result<T> {
    catch_unwind(AssertUnwindSafe(task)).map_err(|_| failure(name, "background task panicked"))
}

pub(crate) async fn unblock<T: Send + 'static>(
    name: &'static str,
    task: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    receive_from_worker(name, move |sender| {
        thread::Builder::new().name(name.to_owned()).spawn(move || {
            let _ = sender.try_send(attempt(name, task).flatten());
        })
    })
    .await
}

async fn receive_from_worker<T>(
    name: &'static str,
    start: impl FnOnce(async_channel::Sender<Result<T>>) -> std::io::Result<thread::JoinHandle<()>>,
) -> Result<T> {
    let (sender, receiver) = async_channel::bounded(1);
    start(sender).map_err(|error| {
        crate::diagnostics::error(name, &format!("failed to start worker: {error}"));
        WorkerFailure("failed to start worker")
    })?;
    receiver
        .recv()
        .await
        .map_err(|_| failure(name, "background task ended without a result"))?
}

/// Called on the Slint thread. Scheduling failure returns control to the same
/// completion path as a normal error, without running the task on the UI thread.
pub(crate) fn run<T: Send + 'static>(
    name: &'static str,
    task: impl FnOnce() -> Result<T> + Send + 'static,
    finish: impl FnOnce(Result<T>) + 'static,
) {
    let completion = Rc::new(Cell::new(Some(finish)));
    let pending = completion.clone();
    if slint::spawn_local(async move {
        let result = unblock(name, task).await;
        if let Some(finish) = pending.take() {
            finish(result);
        }
    })
    .is_err()
        && let Some(finish) = completion.take()
    {
        finish(Err(failure(name, "could not schedule the background task")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pollster::block_on;
    use std::sync::Arc;

    #[test]
    fn failed_start_and_lost_result_are_worker_failures() {
        let refused = block_on(receive_from_worker::<()>("test", |_| {
            Err(std::io::ErrorKind::WouldBlock.into())
        }));
        assert!(refused.unwrap_err().is::<WorkerFailure>());
        let dropped = block_on(receive_from_worker::<()>("test", |sender| {
            thread::Builder::new().spawn(move || drop(sender))
        }));
        assert!(dropped.unwrap_err().is::<WorkerFailure>());
    }

    #[test]
    fn a_panicking_worker_is_not_retried_and_does_not_expose_its_payload() {
        let calls = Arc::new(Mutex::new(0));
        let recorded = Arc::clone(&calls);
        let error = block_on(unblock("test", move || -> Result<()> {
            let mut count = recorded.lock_recover();
            *count += 1;
            panic!("private task data");
        }))
        .unwrap_err();
        assert!(error.is::<WorkerFailure>());
        assert!(!format!("{error:#}").contains("private task data"));
        assert!(calls.is_poisoned());
        assert_eq!(*calls.lock_recover(), 1);
        assert_eq!(block_on(unblock("test", || Ok(42))).unwrap(), 42);
    }

    #[test]
    fn domain_errors_remain_distinguishable_from_worker_failures() {
        let error = block_on(unblock("test", || -> Result<()> {
            Err(std::io::Error::from(std::io::ErrorKind::InvalidData).into())
        }))
        .unwrap_err();
        assert!(error.is::<std::io::Error>());
        assert!(!error.is::<WorkerFailure>());
    }
}
