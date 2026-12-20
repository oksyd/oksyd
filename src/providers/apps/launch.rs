#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
use std::process::Command;
#[cfg(all(unix, not(target_os = "macos")))]
use std::{
    process::{Child, Stdio},
    sync::{
        OnceLock,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread,
    time::Duration,
};

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
use anyhow::Context;
use anyhow::Result;
#[cfg(all(unix, not(target_os = "macos")))]
use anyhow::{anyhow, bail};

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn launch_desktop_file(path: &std::path::Path, fallback_exec: &[String]) -> Result<()> {
    let gio_error = match launch_with_gio(path) {
        Ok(()) => return Ok(()),
        Err(error) => error,
    };

    let Some((program, args)) = fallback_exec.split_first() else {
        return Err(gio_error).context("the application has no executable fallback command");
    };
    launch_directly(program, args).with_context(|| {
        format!(
            "the desktop service failed to launch the application ({gio_error:#}), and the fallback command also failed: {}",
            path.display()
        )
    })?;
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
fn launch_with_gio(path: &std::path::Path) -> Result<()> {
    let mut command = Command::new("gio");
    command.arg("launch").arg(path);
    configure_desktop_command(&mut command);

    let status = command.status().with_context(|| {
        format!(
            "failed to ask the desktop service to launch {}",
            path.display()
        )
    })?;
    if status.success() {
        return Ok(());
    }
    bail!("the desktop launch service exited with status {status}")
}

#[cfg(all(unix, not(target_os = "macos")))]
fn launch_directly(program: &str, args: &[String]) -> Result<()> {
    let reaper = child_reaper()?;
    let mut command = Command::new(program);
    command.args(args);
    configure_desktop_command(&mut command);

    let child = command
        .spawn()
        .with_context(|| format!("failed to execute fallback command {program}"))?;
    if let Err(error) = reaper.send(child) {
        let mut child = error.0;
        let _ = child.kill();
        let _ = child.wait();
        bail!("the application process reaper stopped unexpectedly");
    }
    Ok(())
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn launch_arguments(arguments: &[String]) -> Result<()> {
    let Some((program, args)) = arguments.split_first() else {
        bail!("the desktop action has no executable command");
    };
    launch_directly(program, args)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn configure_desktop_command(command: &mut Command) {
    use std::os::unix::process::CommandExt;

    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .process_group(0);
}

#[cfg(all(unix, not(target_os = "macos")))]
static CHILD_REAPER: OnceLock<std::result::Result<Sender<Child>, String>> = OnceLock::new();

#[cfg(all(unix, not(target_os = "macos")))]
fn child_reaper() -> Result<&'static Sender<Child>> {
    let result = CHILD_REAPER.get_or_init(|| {
        let (sender, receiver) = mpsc::channel();
        thread::Builder::new()
            .name("oksyd-app-reaper".into())
            .spawn(move || reap_children(&receiver))
            .map(|_| sender)
            .map_err(|error| error.to_string())
    });

    result
        .as_ref()
        .map_err(|message| anyhow!("failed to start the application process reaper: {message}"))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn reap_children(receiver: &Receiver<Child>) {
    const POLL_INTERVAL: Duration = Duration::from_millis(250);
    let mut children = Vec::new();

    loop {
        match receiver.recv_timeout(POLL_INTERVAL) {
            Ok(child) => children.push(child),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
        children.extend(receiver.try_iter());
        children.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }

    for mut child in children {
        let _ = child.wait();
    }
}

#[cfg(windows)]
pub(super) fn launch_windows_app(app_id: &str) -> Result<()> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    Command::new("explorer.exe")
        .arg(format!(r"shell:AppsFolder\{app_id}"))
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .with_context(|| format!("failed to launch Windows application {app_id}"))?;
    Ok(())
}
