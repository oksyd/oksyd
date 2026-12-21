//! Slint component types and UI-thread window orchestration.

#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unreachable,
    clippy::todo,
    reason = "Slint compiler output"
)]
mod generated {
    slint::include_modules!();
}

pub use generated::*;

pub mod runtime;
