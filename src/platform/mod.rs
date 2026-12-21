#[cfg(all(unix, not(target_os = "macos")))]
pub mod autostart;
#[cfg(all(unix, not(target_os = "macos")))]
pub mod desktop_integration;
pub mod file_dialog;
pub mod hotkey;
pub mod instance;
pub mod open;
pub(crate) mod packagekit;
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) mod paste;
#[cfg(not(all(unix, not(target_os = "macos"))))]
pub(crate) mod paste {
    pub(crate) struct PasteTarget;

    impl PasteTarget {
        pub(crate) const fn focused() -> Option<Self> {
            None
        }
        pub(crate) fn paste(self, _: &str) {}
    }
}
#[cfg(all(unix, not(target_os = "macos")))]
pub(crate) mod portal;
#[cfg(all(unix, not(target_os = "macos")))]
pub mod tray;
