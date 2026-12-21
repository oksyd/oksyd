//! Privacy-preserving local diagnostics.

use std::{
    fmt::Write as _,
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

mod panic_report;

const LOG_FILE_NAME: &str = "oksyd.log";
const MAX_LOG_BYTES: u64 = 1024 * 1024;
const ROTATION_COUNT: usize = 19;
const SUMMARY_LOG_BYTES: usize = 48 * 1024;
const MAX_LOG_AGE: Duration = Duration::from_hours(168);
const BUILD: &str = if cfg!(debug_assertions) {
    "debug"
} else {
    "release"
};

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
    pid: u32,
    version: &'static str,
    build: &'static str,
    component: &'a str,
    message: &'a str,
}

/// Runs an application entry point without changing its exit status or panic handling.
///
/// # Errors
///
/// Returns the original application error. Diagnostics are always best-effort.
pub fn run(process: &'static str, application: impl FnOnce() -> Result<()>) -> Result<()> {
    if let Err(error) = init(process) {
        let _ = writeln!(
            std::io::stderr(),
            "oksyd diagnostics initialization failed: {error:#}"
        );
    }
    let result = application();
    match &result {
        Ok(()) => info("lifecycle", "process exited normally"),
        Err(cause) => {
            // Dynamic error chains may contain command arguments, paths or native messages.
            let mut message = String::from("process failed");
            if let Some(context) = cause.downcast_ref::<&'static str>() {
                message.push_str(": ");
                message.push_str(context);
            }
            if let Some(io) = cause.downcast_ref::<std::io::Error>() {
                let _ = write!(message, " ({:?})", io.kind());
            }
            error("lifecycle", &message);
        }
    }
    result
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
    if LOGGER.set(logger).is_ok() {
        panic_report::install();
        info("lifecycle", "process started");
    }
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
    let _ = writeln!(std::io::stderr(), "oksyd {component}: {message}");
    let Some(logger) = LOGGER.get() else {
        return;
    };
    let _guard = logger
        .write_lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    prune_expired(logger);
    append(logger, level, component, &message, true);
}

fn append(logger: &Logger, level: &str, component: &str, message: &str, rotate: bool) {
    let record = Record {
        timestamp: unix_timestamp(),
        level,
        process: logger.process,
        pid: std::process::id(),
        version: env!("CARGO_PKG_VERSION"),
        build: BUILD,
        component,
        message,
    };
    let Ok(mut line) = serde_json::to_vec(&record) else {
        return;
    };
    line.push(b'\n');
    if rotate && rotate_if_needed(logger, line.len()).is_err() {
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
        "oksyd diagnostics\nversion: {}\nbuild: {BUILD}\nos: {}\narch: {}\nsession: {}\ndesktop: {}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        sanitized_environment("XDG_SESSION_TYPE"),
        sanitized_environment("XDG_CURRENT_DESKTOP"),
    );
    if let Some(logger) = LOGGER.get() {
        let _guard = logger
            .write_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let logs = recent_logs(&logger.directory);
        if !logs.is_empty() {
            summary.push_str("\nrecent logs:\n");
            summary.push_str(&logs);
        }
    }
    redact(&summary)
}

fn recent_logs(directory: &Path) -> String {
    // A restart can rotate the file that holds the preceding panic.
    let mut logs = fs::read(directory.join(LOG_FILE_NAME)).unwrap_or_default();
    if logs.len() < SUMMARY_LOG_BYTES
        && let Ok(mut previous) = fs::read(rotated_path(directory, 1))
    {
        previous.append(&mut logs);
        logs = previous;
    }
    String::from_utf8_lossy(tail_bytes(&logs, SUMMARY_LOG_BYTES)).into_owned()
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
    fn restart_summary_keeps_the_preceding_rotated_panic() {
        let dir = tempfile::tempdir().unwrap();
        let previous = super::rotated_path(dir.path(), 1);
        let old = "x".repeat(super::SUMMARY_LOG_BYTES);
        std::fs::write(previous, format!("{old}\nprevious panic\n")).unwrap();
        std::fs::write(dir.path().join(super::LOG_FILE_NAME), "restart\n").unwrap();
        let logs = super::recent_logs(dir.path());
        assert!(logs.ends_with("previous panic\nrestart\n"));
        assert!(logs.len() <= super::SUMMARY_LOG_BYTES);
    }

    // The test harness catches the original panic in a disposable process.
    // Never install a global hook or change XDG directories in the test runner.
    #[cfg(target_os = "linux")]
    #[test]
    fn lifecycle_and_real_panic_are_persisted_in_an_isolated_process() {
        use anyhow::Context;
        use std::{env, path::PathBuf, process::Command};

        const CHILD: &str = "OKSYD_DIAGNOSTICS_TEST_CHILD";
        const SECRET: &str = "private-test-payload";
        if let Some(directory) = env::var_os(CHILD) {
            assert_eq!(Some(&directory), env::var_os("XDG_DATA_HOME").as_ref());
            assert_eq!(PathBuf::from(directory), env::current_dir().unwrap());
            super::run("desktop", || Ok(())).unwrap();
            let failure = super::run("desktop", || {
                Err(anyhow::anyhow!("dynamic input {SECRET}")).context("test failure")
            });
            assert!(format!("{:#}", failure.unwrap_err()).contains(SECRET));
            assert!(super::summary().contains("process exited normally"));
            let _guard = super::LOGGER.get().unwrap().write_lock.lock().unwrap();
            let _ = super::run("desktop", || panic!("{SECRET}"));
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let output = Command::new(env::current_exe().unwrap())
            .args([
                "--exact",
                "diagnostics::tests::lifecycle_and_real_panic_are_persisted_in_an_isolated_process",
                "--nocapture",
            ])
            .current_dir(dir.path())
            .env(CHILD, dir.path())
            .env("XDG_DATA_HOME", dir.path())
            .env("RUST_BACKTRACE", "0")
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains(SECRET));
        let log = std::fs::read_to_string(dir.path().join("oksyd/logs/oksyd.log")).unwrap();
        assert!(!log.contains(SECRET));
        assert!(!log.contains(dir.path().to_str().unwrap()));
        let records: Vec<serde_json::Value> = log
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert!(records.iter().all(|record| {
            record["version"] == env!("CARGO_PKG_VERSION")
                && record["build"] == super::BUILD
                && record["process"] == "desktop"
                && record["pid"].as_u64().is_some_and(|pid| pid > 0)
        }));
        let messages: Vec<_> = records
            .iter()
            .map(|record| record["message"].as_str().unwrap())
            .collect();
        assert_eq!(
            &messages[..3],
            &[
                "process started",
                "process exited normally",
                "process failed: test failure"
            ]
        );
        assert_eq!(records[3]["component"], "panic");
        assert!(messages[3].contains("diagnostics.rs:"));
        assert!(messages[4].contains("Backtrace"));
        assert!(messages[4].contains("file+0x"));
        assert_eq!(messages.len(), 5);
    }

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
