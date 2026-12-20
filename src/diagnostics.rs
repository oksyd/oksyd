//! Privacy-preserving local diagnostics.

use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow};
use directories::{BaseDirs, ProjectDirs};
use serde::Serialize;

const LOG_FILE_NAME: &str = "oksyd.log";
const MAX_LOG_BYTES: u64 = 1024 * 1024;
const ROTATION_COUNT: usize = 19;
const SUMMARY_LOG_BYTES: usize = 48 * 1024;
const MAX_LOG_AGE: Duration = Duration::from_hours(168);

static LOGGER: OnceLock<Logger> = OnceLock::new();

struct Logger {
    directory: PathBuf,
    process: &'static str,
    write_lock: Mutex<()>,
}

#[derive(Serialize)]
struct Record<'a> {
    timestamp: u64,
    level: &'a str,
    process: &'a str,
    component: &'a str,
    message: &'a str,
}

/// Initializes the local rolling log. Failure is non-fatal to the application.
///
/// # Errors
///
/// Returns an error when a private application log directory cannot be created.
pub fn init(process: &'static str) -> Result<()> {
    if LOGGER.get().is_some() {
        return Ok(());
    }
    let project = ProjectDirs::from("io", "oksyd", "oksyd")
        .ok_or_else(|| anyhow!("failed to determine the user data directory"))?;
    let directory = project.data_local_dir().join("logs");
    create_private_directory(&directory)?;
    let logger = Logger {
        directory,
        process,
        write_lock: Mutex::new(()),
    };
    let _ = LOGGER.set(logger);
    info("lifecycle", "process started");
    Ok(())
}

pub fn info(component: &str, message: &str) {
    emit("INFO", component, message);
}

pub fn warn(component: &str, message: &str) {
    emit("WARN", component, message);
}

pub fn error(component: &str, message: &str) {
    emit("ERROR", component, message);
}

fn emit(level: &str, component: &str, message: &str) {
    let message = redact(message);
    eprintln!("oksyd {component}: {message}");
    let Some(logger) = LOGGER.get() else {
        return;
    };
    let _guard = logger
        .write_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    prune_expired(logger);
    let record = Record {
        timestamp: unix_timestamp(),
        level,
        process: logger.process,
        component,
        message: &message,
    };
    let Ok(mut line) = serde_json::to_vec(&record) else {
        return;
    };
    line.push(b'\n');
    if rotate_if_needed(logger, line.len()).is_err() {
        return;
    }
    if let Ok(mut file) = private_append(&logger.directory.join(LOG_FILE_NAME)) {
        let _ = file.write_all(&line);
    }
}

/// Returns a clipboard-safe summary with recent redacted logs.
#[must_use]
pub fn summary() -> String {
    let mut summary = format!(
        "oksyd diagnostics\nversion: {}\nos: {}\nsession: {}\ndesktop: {}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        sanitized_environment("XDG_SESSION_TYPE"),
        sanitized_environment("XDG_CURRENT_DESKTOP"),
    );
    if let Some(logger) = LOGGER.get() {
        let _guard = logger
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Ok(logs) = fs::read(logger.directory.join(LOG_FILE_NAME)) {
            summary.push_str("\nrecent logs:\n");
            summary.push_str(&String::from_utf8_lossy(tail_bytes(
                &logs,
                SUMMARY_LOG_BYTES,
            )));
        }
    }
    redact(&summary)
}

/// Opens the local diagnostics directory using the desktop file manager.
///
/// # Errors
///
/// Returns an error when diagnostics are unavailable or the file manager
/// cannot be started.
pub fn open_directory() -> Result<()> {
    let logger = LOGGER
        .get()
        .ok_or_else(|| anyhow!("diagnostics have not been initialized"))?;
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut command = Command::new("gio");
        command.arg("open").arg(&logger.directory);
        command
    };
    #[cfg(windows)]
    let mut command = {
        let mut command = Command::new("explorer.exe");
        command.arg(&logger.directory);
        command
    };
    #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
    return Err(anyhow!(
        "opening the diagnostics directory is unsupported on this platform"
    ));
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to open the diagnostics directory")?;
    Ok(())
}

/// Removes the bounded local log history.
///
/// # Errors
///
/// Returns an error if a log file exists but cannot be removed.
pub fn clear() -> Result<()> {
    let logger = LOGGER
        .get()
        .ok_or_else(|| anyhow!("diagnostics have not been initialized"))?;
    let _guard = logger
        .write_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    remove_if_present(&logger.directory.join(LOG_FILE_NAME))?;
    for index in 1..=ROTATION_COUNT {
        remove_if_present(&rotated_path(&logger.directory, index))?;
    }
    Ok(())
}

fn rotate_if_needed(logger: &Logger, additional_bytes: usize) -> Result<()> {
    let path = logger.directory.join(LOG_FILE_NAME);
    let current = fs::metadata(&path).map_or(0, |metadata| metadata.len());
    if current.saturating_add(additional_bytes as u64) <= MAX_LOG_BYTES {
        return Ok(());
    }
    remove_if_present(&rotated_path(&logger.directory, ROTATION_COUNT))?;
    for index in (1..ROTATION_COUNT).rev() {
        let source = rotated_path(&logger.directory, index);
        if source.exists() {
            fs::rename(&source, rotated_path(&logger.directory, index + 1))
                .context("failed to rotate an existing diagnostics log")?;
        }
    }
    if path.exists() {
        fs::rename(path, rotated_path(&logger.directory, 1))
            .context("failed to rotate the current diagnostics log")?;
    }
    Ok(())
}

fn prune_expired(logger: &Logger) {
    let current = logger.directory.join(LOG_FILE_NAME);
    for path in std::iter::once(current)
        .chain((1..=ROTATION_COUNT).map(|index| rotated_path(&logger.directory, index)))
    {
        let expired = fs::metadata(&path)
            .ok()
            .and_then(|metadata| metadata.modified().ok())
            .and_then(|modified| modified.elapsed().ok())
            .is_some_and(|age| age > MAX_LOG_AGE);
        if expired {
            let _ = fs::remove_file(path);
        }
    }
}

fn rotated_path(directory: &Path, index: usize) -> PathBuf {
    directory.join(format!("{LOG_FILE_NAME}.{index}"))
}

fn remove_if_present(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error).with_context(|| format!("failed to remove {}", path.display())),
    }
}

fn sanitized_environment(name: &str) -> String {
    std::env::var(name)
        .ok()
        .filter(|value| {
            !value.is_empty()
                && value.len() <= 80
                && value.chars().all(|character| {
                    character.is_ascii_alphanumeric() || "-_:.".contains(character)
                })
        })
        .unwrap_or_else(|| "unknown".into())
}

fn redact(input: &str) -> String {
    let home_redacted = BaseDirs::new().map_or_else(
        || input.to_owned(),
        |base| input.replace(base.home_dir().to_string_lossy().as_ref(), "<home>"),
    );
    redact_urls(&home_redacted)
}

fn redact_urls(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut remaining = input;
    loop {
        let Some(start) = remaining.match_indices("://").find_map(|(index, _)| {
            ["http", "https", "otpauth", "otpauth-migration"]
                .into_iter()
                .find_map(|scheme| {
                    let start = index.checked_sub(scheme.len())?;
                    remaining
                        .get(start..index)?
                        .eq_ignore_ascii_case(scheme)
                        .then_some(start)
                })
        }) else {
            output.push_str(remaining);
            return output;
        };
        output.push_str(&remaining[..start]);
        let tail = &remaining[start..];
        let end = tail
            .find(|character: char| {
                character.is_whitespace() || matches!(character, '"' | '\'' | ')' | ']' | '}')
            })
            .unwrap_or(tail.len());
        output.push_str("<url>");
        remaining = &tail[end..];
    }
}

fn tail_bytes(bytes: &[u8], limit: usize) -> &[u8] {
    if bytes.len() <= limit {
        return bytes;
    }
    let mut start = bytes.len() - limit;
    while start < bytes.len() && bytes[start] & 0b1100_0000 == 0b1000_0000 {
        start += 1;
    }
    &bytes[start..]
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(unix)]
fn create_private_directory(path: &Path) -> Result<()> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};

    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder
        .create(path)
        .with_context(|| format!("failed to create {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))
        .with_context(|| format!("failed to protect {}", path.display()))
}

#[cfg(not(unix))]
fn create_private_directory(path: &Path) -> Result<()> {
    fs::create_dir_all(path).with_context(|| format!("failed to create {}", path.display()))
}

fn private_append(path: &Path) -> std::io::Result<fs::File> {
    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use directories::BaseDirs;

    use super::{redact, redact_urls, tail_bytes};

    #[test]
    fn urls_are_removed_from_diagnostics() {
        assert_eq!(
            redact_urls("request https://sso.internal.example/account failed"),
            "request <url> failed"
        );
        assert_eq!(
            redact_urls(
                "import OTPAUTH://totp/example?secret=test or otpauth-migration://offline?data=test"
            ),
            "import <url> or <url>"
        );
    }

    #[test]
    fn log_tail_starts_at_a_valid_utf8_boundary() {
        let text = "状态".repeat(20);
        assert!(std::str::from_utf8(tail_bytes(text.as_bytes(), 11)).is_ok());
    }

    #[test]
    fn user_home_and_urls_are_removed_together() {
        let home = BaseDirs::new().unwrap();
        let message = format!(
            "failed at {}/.config/oksyd for https://private.example/account",
            home.home_dir().display()
        );
        let redacted = redact(&message);
        assert!(!redacted.contains(home.home_dir().to_string_lossy().as_ref()));
        assert!(!redacted.contains("private.example"));
        assert!(redacted.contains("<home>/.config/oksyd"));
        assert!(redacted.contains("<url>"));
    }
}
