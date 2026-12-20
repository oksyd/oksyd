//! Only a successful write owns the clipboard cleanup deadline. Writes and
//! expiry are serialized so two copies of the same code cannot race a clear.
use std::{
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Context, Result};
use zeroize::Zeroizing;

use super::{ClipboardHistory, POLL_INTERVAL};

struct PendingClear {
    deadline: Instant,
    value: Zeroizing<String>,
}

#[derive(Default)]
pub(super) struct SensitiveClipboard(Mutex<Option<PendingClear>>);

impl ClipboardHistory {
    pub(crate) fn copy_code(
        &self,
        code: Zeroizing<String>,
        clear_after: Option<Duration>,
        is_current: impl FnOnce() -> bool,
    ) -> Result<()> {
        let mut clipboard =
            arboard::Clipboard::new().context("failed to access the system clipboard")?;
        self.sensitive.write(code, clear_after, |value| {
            if !is_current() {
                return Ok(false);
            }
            clipboard
                .set_text(value)
                .context("failed to write to the system clipboard")?;
            Ok(true)
        })
    }
}

impl SensitiveClipboard {
    fn write(
        &self,
        value: Zeroizing<String>,
        clear_after: Option<Duration>,
        send: impl FnOnce(&str) -> Result<bool>,
    ) -> Result<()> {
        let mut pending = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if send(&value)? {
            *pending = clear_after.map(|delay| PendingClear {
                deadline: Instant::now() + delay,
                value,
            });
        }
        Ok(())
    }

    pub(super) fn poll(&self) -> Duration {
        self.expire(Instant::now(), |expected| {
            if let Ok(mut clipboard) = arboard::Clipboard::new()
                && let Ok(text) = clipboard.get_text()
                && Zeroizing::new(text).as_str() == expected
            {
                let _ = clipboard.clear();
            }
        })
    }

    fn expire(&self, now: Instant, clear_if_matching: impl FnOnce(&str)) -> Duration {
        let mut pending = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(request) = pending.as_ref() {
            if now < request.deadline {
                return POLL_INTERVAL.min(request.deadline - now);
            }
            clear_if_matching(&request.value);
            *pending = None;
        }
        POLL_INTERVAL
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeat_copy_replaces_deadline_and_expiration_is_single_use() {
        let clipboard = SensitiveClipboard::default();
        let code = Zeroizing::new("123456".to_owned());
        let old = Instant::now() + Duration::from_secs(1);
        clipboard
            .write(code.clone(), Some(Duration::ZERO), |_| Ok(true))
            .unwrap();
        clipboard
            .write(code, Some(Duration::from_secs(60)), |_| Ok(true))
            .unwrap();
        clipboard.expire(old, |_| panic!("overlapping deadline cleared a later copy"));
        let due = Instant::now() + Duration::from_secs(61);
        let mut clears = 0;
        clipboard.expire(due, |value| {
            assert_eq!(value, "123456");
            clears += 1;
        });
        clipboard.expire(due, |_| panic!("duplicate expiry"));
        assert_eq!(clears, 1);
    }

    #[test]
    fn cancelled_copy_keeps_the_previous_deadline_and_opt_out_removes_it() {
        let clipboard = SensitiveClipboard::default();
        let code = Zeroizing::new("123456".to_owned());
        clipboard
            .write(code.clone(), Some(Duration::ZERO), |_| Ok(true))
            .unwrap();
        clipboard.write(code.clone(), None, |_| Ok(false)).unwrap();
        assert!(clipboard.0.lock().unwrap().is_some());
        clipboard.write(code, None, |_| Ok(true)).unwrap();
        assert!(clipboard.0.lock().unwrap().is_none());
    }
}
