//! Firefox `WebAuthn` provider and encrypted local passkey vault.
//!
//! The browser extension is deliberately a thin, untrusted bridge. Origin and
//! RP ID validation, user verification, key storage, and signing happen in the
//! native process.

pub mod engine;
pub mod firefox;
pub mod native;
pub mod protocol;
pub mod vault;

pub const FIREFOX_EXTENSION_ID: &str = "passkeys@oksyd.io";
pub const NATIVE_HOST_NAME: &str = "io.oksyd.passkeys";
