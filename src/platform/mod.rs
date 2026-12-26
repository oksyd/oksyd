#[cfg(all(unix, not(target_os = "macos")))]
pub mod autostart;
#[cfg(all(unix, not(target_os = "macos")))]
pub mod desktop_integration;
pub mod file_dialog;
pub mod hotkey;
pub mod instance;
pub mod open;
pub(crate) mod packagekit;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    not(all(unix, not(target_os = "macos"))),
    allow(dead_code, reason = "this platform only supports copying")
)]
pub(crate) enum PasteOutcome {
    Pasted,
    CopyOnly,
    ClipboardChanged,
    Unconfirmed,
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) mod paste;
#[cfg(not(all(unix, not(target_os = "macos"))))]
pub(crate) mod paste {
    pub(crate) use super::PasteOutcome;

    pub(crate) fn notify_fallback(_: &str) {}

    pub(crate) struct PasteTarget;

    impl PasteTarget {
        pub(crate) const fn focused() -> Option<Self> {
            None
        }
        pub(crate) const fn allows_multiline(&self) -> bool {
            false
        }
        pub(crate) const fn paste(
            self,
            _: &str,
            _: &crate::process::CancellationToken,
        ) -> PasteOutcome {
            PasteOutcome::CopyOnly
        }
    }
}
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) mod portal;
#[cfg(all(unix, not(target_os = "macos")))]
mod session;
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) use session::SessionMonitor;
#[cfg(all(unix, not(target_os = "macos")))]
pub mod tray;
