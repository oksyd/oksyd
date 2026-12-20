//! Safe desktop opening and reveal operations.

use std::path::Path;

use anyhow::{Context, Result, bail};

/// Opens a file or directory with the desktop's default handler.
///
/// # Errors
///
/// Returns an error when the desktop service is unavailable or rejects the
/// path.
pub fn open(path: &Path) -> Result<()> {
    run(path, false)
}

pub(crate) fn installer(path: &Path) -> Result<()> {
    // The Snap-provided App Center may be absent from the session's MIME cache.
    #[cfg(target_os = "linux")]
    {
        use std::process::{Command, Stdio};
        let center = Path::new("/var/lib/snapd/desktop/applications/snap-store_snap-store.desktop");
        if center.is_file()
            && Command::new("gio")
                .arg("launch")
                .arg(center)
                .arg(path)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success())
        {
            return Ok(());
        }
    }
    open(path)
}

/// Reveals a file in its containing directory.
///
/// # Errors
///
/// Returns an error when the desktop file manager cannot be started.
pub fn reveal(path: &Path) -> Result<()> {
    run(path, true)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn run(path: &Path, reveal: bool) -> Result<()> {
    use std::process::{Command, Stdio};

    let target = if reveal {
        path.parent().unwrap_or(path)
    } else {
        path
    };
    let status = Command::new("gio")
        .arg("open")
        .arg(target)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .with_context(|| format!("failed to ask the desktop to open {}", target.display()))?;
    if status.success() {
        Ok(())
    } else {
        bail!("the desktop open service exited with status {status}")
    }
}

#[cfg(windows)]
fn run(path: &Path, reveal: bool) -> Result<()> {
    use std::os::windows::process::CommandExt;
    use std::process::Command;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut command = Command::new("explorer.exe");
    if reveal && path.is_file() {
        command.arg(format!("/select,{}", path.display()));
    } else if reveal {
        command.arg(path.parent().unwrap_or(path));
    } else {
        command.arg(path);
    }
    command
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .with_context(|| format!("failed to ask Explorer to open {}", path.display()))?;
    Ok(())
}

#[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
fn run(_path: &Path, _reveal: bool) -> Result<()> {
    bail!("opening paths is not supported on this platform")
}
