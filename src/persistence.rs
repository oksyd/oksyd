//! Shared I/O boundaries for user-owned state files.

pub(crate) mod encrypted;

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use atomic_write_file::AtomicWriteFile;
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const MAX_STATE_BYTES: u64 = 16 * 1024 * 1024;

/// Do not create an endpoint or change stored data without a fresh ID.
pub(crate) fn random_uuid() -> Result<uuid::Uuid> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).context("failed to generate a random identifier")?;
    Ok(uuid::Builder::from_random_bytes(bytes).into_uuid())
}

/// Check the opened object, not an earlier path lookup. The second size
/// check also covers a file growing between `metadata()` and `read_to_end()`.
pub(crate) fn read_bounded(path: &Path, limit: u64) -> Result<Vec<u8>> {
    let mut options = fs::File::options();
    options.read(true);
    // A FIFO must not block the UI before the regular-file check below.
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(rustix::fs::OFlags::NONBLOCK.bits().cast_signed());
    }
    let file = options
        .open(path)
        .with_context(|| format!("failed to open {}", path.display()))?;
    let metadata = file.metadata()?;
    ensure!(metadata.is_file(), "expected a regular file");
    ensure!(metadata.len() <= limit, "file exceeds the size limit");
    let mut bytes = Vec::new();
    file.take(limit.saturating_add(1)).read_to_end(&mut bytes)?;
    ensure!(bytes.len() as u64 <= limit, "file exceeds the size limit");
    Ok(bytes)
}

/// An absent file means first run. Permission failures and large or non-file
/// inputs must not be treated as missing state.
pub(crate) fn read_optional(path: &Path, limit: u64) -> Result<Option<Vec<u8>>> {
    match read_bounded(path, limit) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(error)
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == std::io::ErrorKind::NotFound) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

pub(crate) fn read_state<T: DeserializeOwned>(path: &Path, versions: &[u32]) -> Result<Option<T>> {
    #[derive(Deserialize)]
    struct Header {
        version: Option<u64>,
    }

    let Some(bytes) = read_optional(path, MAX_STATE_BYTES)? else {
        return Ok(None);
    };
    // Check the version before strict deserialization. A newer writer may
    // have added fields that older schemas reject as malformed.
    let header: Header = serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid state header in {}", path.display()))?;
    if let Some(version) = header.version {
        ensure!(
            versions.iter().any(|v| u64::from(*v) == version),
            "unsupported state version {version} in {}",
            path.display()
        );
    }
    serde_json::from_slice(&bytes)
        .map(Some)
        .with_context(|| format!("invalid state in {}", path.display()))
}

pub(crate) fn write_state(path: &Path, state: &impl Serialize) -> Result<()> {
    let bytes = serde_json::to_vec_pretty(state)
        .with_context(|| format!("failed to encode state for {}", path.display()))?;
    ensure!(
        bytes.len() as u64 <= MAX_STATE_BYTES,
        "state exceeds the size limit"
    );
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create {}", parent.display()))?;
    }
    write_private_atomically(path, &bytes)
}

/// Only a decoding failure justifies moving the user's file. In particular,
/// preserve future versions, transient I/O failures and unsupported settings.
pub(crate) fn load_resilient<T>(
    path: PathBuf,
    load: impl Fn(PathBuf) -> Result<T>,
) -> Result<(T, Option<anyhow::Error>)> {
    match load(path.clone()) {
        Ok(state) => Ok((state, None)),
        Err(error) if error.is::<serde_json::Error>() => {
            let backup = quarantine_invalid_file(&path)?
                .context("damaged state disappeared before recovery")?;
            let warning = error.context(format!("damaged state preserved as {}", backup.display()));
            Ok((load(path)?, Some(warning)))
        }
        Err(error) => Err(error),
    }
}

/// Atomically writes a sensitive user-owned file with private Unix mode bits.
///
/// # Errors
///
/// Returns an error when the destination cannot be opened, written, or
/// committed.
pub(crate) fn write_private_atomically(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut options = AtomicWriteFile::options();
    #[cfg(unix)]
    {
        use atomic_write_file::unix::OpenOptionsExt as AtomicOpenOptionsExt;
        use std::os::unix::fs::OpenOptionsExt;

        AtomicOpenOptionsExt::preserve_mode(&mut options, false);
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("failed to open private data file {}", path.display()))?;
    file.write_all(bytes)
        .with_context(|| format!("failed to write private data file {}", path.display()))?;
    file.commit()
        .with_context(|| format!("failed to commit private data file {}", path.display()))?;
    Ok(())
}

/// Moves an unreadable state file aside before a provider starts with defaults.
///
/// Keeping the backup next to the original makes recovery discoverable while
/// ensuring the next atomic write cannot destroy the only copy of damaged data.
///
/// # Errors
///
/// Returns an error when an existing file cannot be moved to its recovery path.
fn quarantine_invalid_file(path: &Path) -> Result<Option<PathBuf>> {
    if !path.try_exists()? {
        return Ok(None);
    }

    let file_stem = path
        .file_stem()
        .and_then(|value| value.to_str())
        .unwrap_or("oksyd-state");
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .map_or(String::new(), |value| format!(".{value}"));
    let recovery_name = format!("{file_stem}.corrupt-{}{extension}", random_uuid()?.simple());
    let recovery_path = path.with_file_name(recovery_name);
    fs::rename(path, &recovery_path).with_context(|| {
        format!(
            "failed to preserve damaged state {} as {}",
            path.display(),
            recovery_path.display()
        )
    })?;
    Ok(Some(recovery_path))
}

#[cfg(test)]
mod tests {
    use super::{quarantine_invalid_file, write_private_atomically};

    #[test]
    fn recovery_only_moves_malformed_json_and_respects_forward_versions() {
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct State {
            version: u32,
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.json");
        let load = || {
            super::load_resilient(path.clone(), |p| {
                super::read_state::<State>(&p, &[1]).map(|it| it.map(|s| s.version))
            })
        };
        assert_eq!(load().unwrap().0, None);
        let future = br#"{"extra":true,"version":2}"#;
        std::fs::write(&path, future).unwrap();
        assert!(load().is_err());
        assert_eq!(std::fs::read(&path).unwrap(), future);
        std::fs::write(&path, b"{").unwrap();
        let (state, warning) = load().unwrap();
        assert!(state.is_none() && warning.is_some());
        assert!(!path.exists());
        std::fs::create_dir(&path).unwrap();
        assert!(load().is_err());
        assert!(path.is_dir());
    }

    #[test]
    fn bounded_reads_distinguish_absent_empty_and_oversized_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("data");
        assert_eq!(super::read_optional(&file, 1).unwrap(), None);
        std::fs::write(&file, b"").unwrap();
        assert_eq!(super::read_optional(&file, 0).unwrap(), Some(vec![]));
        std::fs::write(&file, b"abcd").unwrap();
        assert_eq!(super::read_bounded(&file, 4).unwrap(), b"abcd");
        assert!(super::read_optional(&file, 3).is_err());
        assert!(super::read_optional(dir.path(), 3).is_err());
    }

    #[test]
    fn moves_invalid_state_without_overwriting_it() {
        let directory =
            std::env::temp_dir().join(format!("oksyd-persistence-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("preferences.json");
        std::fs::write(&path, b"damaged").unwrap();

        let backup = quarantine_invalid_file(&path).unwrap().unwrap();
        assert!(!path.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), b"damaged");
        assert_eq!(
            backup.extension().and_then(|value| value.to_str()),
            Some("json")
        );

        std::fs::remove_dir_all(directory).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn private_atomic_write_tightens_existing_permissions() {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

        let directory =
            std::env::temp_dir().join(format!("oksyd-private-write-test-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&directory).unwrap();
        let path = directory.join("secrets.vault");
        std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(0o644)
            .open(&path)
            .unwrap();

        write_private_atomically(&path, b"encrypted").unwrap();

        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert_eq!(std::fs::read(&path).unwrap(), b"encrypted");
        std::fs::remove_dir_all(directory).unwrap();
    }
}
