#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented,
        clippy::print_stdout,
        clippy::print_stderr
    )
)]

pub const APP_ID: &str = "io.oksyd.Oksyd";
pub const APP_NAME: &str = "oksyd";

#[cfg(test)]
static PROCESS_BOUNDARY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
pub(crate) fn process_boundary_test_guard() -> std::sync::MutexGuard<'static, ()> {
    PROCESS_BOUNDARY_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

pub mod application;
pub mod application_preferences;
mod config_backup;
pub mod diagnostics;
pub mod favorites;
pub mod i18n;
mod matching;
pub mod passkeys;
mod persistence;
pub mod platform;
mod process;
pub mod providers;
pub mod screenshots;
pub mod search;
pub mod ui;
mod updates;
pub mod usage;
mod worker;
