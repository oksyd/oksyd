use std::{
    fs::{self, File, OpenOptions, TryLockError},
    future::poll_fn,
    io::{BufRead, BufReader, Read, Write},
    net::{Ipv4Addr, SocketAddr, SocketAddrV4, TcpListener, TcpStream},
    path::{Path, PathBuf},
    task::Poll,
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use atomic_write_file::AtomicWriteFile;
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};
use slint::ComponentHandle;
use uuid::Uuid;

use crate::ui::{LauncherWindow, MainWindow, runtime};

const PROTOCOL_VERSION: u32 = 2;
const ACTIVATION_TIMEOUT: Duration = Duration::from_secs(2);
const CONNECT_TIMEOUT: Duration = Duration::from_millis(150);
const IO_TIMEOUT: Duration = Duration::from_millis(300);
const RETRY_DELAY: Duration = Duration::from_millis(50);
const MAX_REQUEST_BYTES: u16 = 512;

#[derive(Debug, Deserialize, Serialize)]
struct Endpoint {
    protocol_version: u32,
    app_id: String,
    port: u16,
    token: String,
    process_id: u32,
}

pub enum InstanceRole {
    Primary(SingleInstance),
    Secondary,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ActivationTarget {
    Main,
    Launcher,
    Clipboard,
}

pub struct SingleInstance {
    _lock_file: File,
    endpoint_path: PathBuf,
    token: String,
    listener: Option<TcpListener>,
    listener_thread: Option<(async_channel::Sender<()>, JoinHandle<()>)>,
}

impl SingleInstance {
    /// Acquires the per-user oksyd process lock or activates the existing process.
    ///
    /// # Errors
    ///
    /// Returns an error when the per-user state directory or process lock cannot
    /// be created, or when another process owns the lock but cannot be reached.
    pub fn acquire(
        app_id: &str,
        requested_activation: Option<ActivationTarget>,
    ) -> Result<InstanceRole> {
        let project_dirs = ProjectDirs::from("io", "oksyd", "oksyd")
            .context("failed to determine the oksyd user configuration directory")?;
        let instance_root = project_dirs
            .runtime_dir()
            .unwrap_or_else(|| project_dirs.config_local_dir());
        let instance_dir = instance_root.join("instance");
        fs::create_dir_all(&instance_dir).with_context(|| {
            format!(
                "failed to create single-instance directory {}",
                instance_dir.display()
            )
        })?;
        acquire_at(
            &instance_dir.join("process.lock"),
            &instance_dir.join("endpoint.json"),
            app_id,
            requested_activation,
        )
    }

    /// Starts listening for activation requests from later oksyd processes.
    ///
    /// # Errors
    ///
    /// Returns an error if the listener was already started or its worker thread
    /// cannot be created.
    pub fn start_listener(&mut self, main: &MainWindow, launcher: &LauncherWindow) -> Result<()> {
        let main = main.as_weak();
        let launcher = launcher.as_weak();
        self.start_listener_with(move |target| match target {
            ActivationTarget::Main => {
                runtime::queue_show_main_and_hide_launcher(&main, &launcher);
            }
            ActivationTarget::Launcher => runtime::queue_show_launcher(&launcher),
            ActivationTarget::Clipboard => {
                let _ = main.upgrade_in_event_loop(|ui| ui.invoke_open_clipboard(true));
            }
        })
    }

    fn start_listener_with<F>(&mut self, on_activate: F) -> Result<()>
    where
        F: Fn(ActivationTarget) + Send + 'static,
    {
        let listener = self
            .listener
            .take()
            .context("the single-instance activation listener is already running")?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .context("failed to create the activation socket driver")?;
        let listener = {
            let _guard = runtime.enter();
            tokio::net::TcpListener::from_std(listener)?
        };
        let token = self.token.clone();
        let (stop, shutdown) = async_channel::bounded(1);
        let listener_thread = thread::Builder::new()
            .name("oksyd-instance-listener".to_owned())
            .spawn(move || {
                let service = run_listener(&listener, &token, &shutdown, &on_activate);
                if let Err(error) = runtime.block_on(service) {
                    crate::diagnostics::error(
                        "single-instance listener",
                        &format!("listener stopped unexpectedly: {error}"),
                    );
                }
            })
            .context("failed to start the single-instance activation listener thread")?;
        self.listener_thread = Some((stop, listener_thread));
        Ok(())
    }
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        if let Some((stop, listener_thread)) = self.listener_thread.take() {
            stop.close();
            let _ = listener_thread.join();
        }

        let owns_endpoint =
            read_endpoint(&self.endpoint_path).is_ok_and(|endpoint| endpoint.token == self.token);
        if owns_endpoint {
            let _ = fs::remove_file(&self.endpoint_path);
        }
    }
}

fn acquire_at(
    lock_path: &Path,
    endpoint_path: &Path,
    app_id: &str,
    requested_activation: Option<ActivationTarget>,
) -> Result<InstanceRole> {
    let lock_file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(lock_path)
        .with_context(|| {
            format!(
                "failed to open single-instance lock {}",
                lock_path.display()
            )
        })?;
    restrict_file_to_current_user(lock_path)?;

    match lock_file.try_lock() {
        Ok(()) => create_primary(lock_file, endpoint_path, app_id).map(InstanceRole::Primary),
        Err(TryLockError::WouldBlock) => {
            drop(lock_file);
            if let Some(target) = requested_activation {
                activate_existing(endpoint_path, app_id, target)?;
            }
            Ok(InstanceRole::Secondary)
        }
        Err(TryLockError::Error(error)) => {
            Err(error).with_context(|| format!("failed to lock {}", lock_path.display()))
        }
    }
}

fn create_primary(lock_file: File, endpoint_path: &Path, app_id: &str) -> Result<SingleInstance> {
    let listener = TcpListener::bind(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0))
        .context("failed to create the local single-instance activation socket")?;
    listener
        .set_nonblocking(true)
        .context("failed to configure the single-instance activation socket")?;
    let port = listener
        .local_addr()
        .context("failed to read the single-instance activation socket address")?
        .port();
    let token = crate::persistence::random_uuid()?.simple().to_string();
    let endpoint = Endpoint {
        protocol_version: PROTOCOL_VERSION,
        app_id: app_id.to_owned(),
        port,
        token: token.clone(),
        process_id: std::process::id(),
    };
    write_endpoint(endpoint_path, &endpoint)?;

    Ok(SingleInstance {
        _lock_file: lock_file,
        endpoint_path: endpoint_path.to_owned(),
        token,
        listener: Some(listener),
        listener_thread: None,
    })
}

fn activate_existing(endpoint_path: &Path, app_id: &str, target: ActivationTarget) -> Result<()> {
    let deadline = Instant::now() + ACTIVATION_TIMEOUT;

    loop {
        let error = match read_endpoint(endpoint_path)
            .and_then(|endpoint| validate_endpoint(endpoint, app_id))
            .and_then(|endpoint| send_activation(&endpoint, target))
        {
            Ok(()) => return Ok(()),
            Err(error) => error,
        };

        if Instant::now() >= deadline {
            bail!(
                "oksyd is already running, but the existing window could not be activated: {error:#}"
            );
        }
        thread::sleep(RETRY_DELAY);
    }
}

fn validate_endpoint(endpoint: Endpoint, app_id: &str) -> Result<Endpoint> {
    if endpoint.protocol_version != PROTOCOL_VERSION {
        bail!("incompatible single-instance protocol version");
    }
    if endpoint.app_id != app_id {
        bail!("the single-instance endpoint belongs to another application");
    }
    if endpoint.port == 0 {
        bail!("the single-instance endpoint has an invalid port");
    }
    Uuid::parse_str(&endpoint.token).context("the single-instance endpoint token is invalid")?;
    Ok(endpoint)
}

fn send_activation(endpoint: &Endpoint, target: ActivationTarget) -> Result<()> {
    let address = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, endpoint.port));
    let mut stream = TcpStream::connect_timeout(&address, CONNECT_TIMEOUT)
        .context("failed to connect to the existing oksyd process")?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .context("failed to set the activation response timeout")?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .context("failed to set the activation request timeout")?;
    // Send the short line together instead of waking the listener for each
    // fragment formatted by write_fmt.
    let request = format!(
        "OKSYD/{PROTOCOL_VERSION} ACTIVATE {} {}\n",
        target.protocol_name(),
        endpoint.token
    );
    stream
        .write_all(request.as_bytes())
        .context("failed to send the window activation request")?;

    let mut response = String::new();
    BufReader::new(stream)
        .take(u64::from(MAX_REQUEST_BYTES))
        .read_line(&mut response)
        .context("failed to read the window activation response")?;
    if response.trim_end() != "OK" {
        bail!("the existing oksyd process rejected the activation request");
    }
    Ok(())
}

async fn run_listener<F>(
    listener: &tokio::net::TcpListener,
    token: &str,
    shutdown: &async_channel::Receiver<()>,
    on_activate: &F,
) -> std::io::Result<()>
where
    F: Fn(ActivationTarget),
{
    // Wake on either a connection or shutdown, even if no client ever connects.
    let mut stop = std::pin::pin!(shutdown.recv());
    loop {
        let connection = poll_fn(|cx| {
            if stop.as_mut().poll(cx).is_ready() {
                return Poll::Ready(None);
            }
            listener.poll_accept(cx).map(Some)
        })
        .await;
        let Some(connection) = connection else {
            return Ok(());
        };
        let (stream, peer) = connection?;
        if peer.ip().is_loopback() {
            let _ = handle_connection(stream, token, on_activate);
        }
    }
}

fn handle_connection<F>(stream: tokio::net::TcpStream, token: &str, on_activate: &F) -> Result<()>
where
    F: Fn(ActivationTarget),
{
    // A failure setting up one client must not stop the listener.
    let mut stream = stream.into_std()?;
    stream.set_nonblocking(false)?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .context("failed to set the activation connection read timeout")?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .context("failed to set the activation connection write timeout")?;

    let mut request = String::new();
    {
        let mut reader = BufReader::new(&mut stream).take(u64::from(MAX_REQUEST_BYTES));
        reader
            .read_line(&mut request)
            .context("failed to read the window activation request")?;
    }
    let Some(target) = [
        ActivationTarget::Main,
        ActivationTarget::Launcher,
        ActivationTarget::Clipboard,
    ]
    .into_iter()
    .find(|target| {
        request.trim_end()
            == format!(
                "OKSYD/{PROTOCOL_VERSION} ACTIVATE {} {token}",
                target.protocol_name()
            )
    }) else {
        stream
            .write_all(b"ERR\n")
            .context("failed to reject an invalid activation request")?;
        return Ok(());
    };
    if request.len() >= usize::from(MAX_REQUEST_BYTES) {
        stream
            .write_all(b"ERR\n")
            .context("failed to reject an invalid activation request")?;
        return Ok(());
    }

    on_activate(target);
    stream
        .write_all(b"OK\n")
        .context("failed to acknowledge the window activation request")?;
    Ok(())
}

impl ActivationTarget {
    const fn protocol_name(self) -> &'static str {
        match self {
            Self::Main => "MAIN",
            Self::Launcher => "LAUNCHER",
            Self::Clipboard => "CLIPBOARD",
        }
    }
}

fn read_endpoint(path: &Path) -> Result<Endpoint> {
    let bytes = fs::read(path)
        .with_context(|| format!("failed to read single-instance endpoint {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .with_context(|| format!("invalid single-instance endpoint {}", path.display()))
}

fn write_endpoint(path: &Path, endpoint: &Endpoint) -> Result<()> {
    let bytes =
        serde_json::to_vec(endpoint).context("failed to encode single-instance endpoint")?;
    let mut file = AtomicWriteFile::options()
        .open(path)
        .with_context(|| format!("failed to open single-instance endpoint {}", path.display()))?;
    file.write_all(&bytes).with_context(|| {
        format!(
            "failed to write single-instance endpoint {}",
            path.display()
        )
    })?;
    file.commit().with_context(|| {
        format!(
            "failed to commit single-instance endpoint {}",
            path.display()
        )
    })?;
    restrict_file_to_current_user(path)
}

#[cfg(unix)]
fn restrict_file_to_current_user(path: &Path) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;

    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
        .with_context(|| format!("failed to secure single-instance file {}", path.display()))
}

#[cfg(not(unix))]
fn restrict_file_to_current_user(_path: &Path) -> Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("oksyd-instance-test-{}", Uuid::new_v4()));
            fs::create_dir_all(&path).expect("create test directory");
            Self(path)
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn second_instance_activates_primary() {
        let _process_boundary = crate::process_boundary_test_guard();
        let directory = TestDirectory::new();
        let lock_path = directory.0.join("process.lock");
        let endpoint_path = directory.0.join("endpoint.json");
        let mut primary = match acquire_at(
            &lock_path,
            &endpoint_path,
            "io.oksyd.Test",
            Some(ActivationTarget::Main),
        )
        .expect("acquire primary")
        {
            InstanceRole::Primary(primary) => primary,
            InstanceRole::Secondary => panic!("first instance must be primary"),
        };
        let address = primary.listener.as_ref().unwrap().local_addr().unwrap();
        let (activated_tx, activated_rx) = mpsc::channel();
        primary
            .start_listener_with(move |target| {
                activated_tx.send(target).expect("report activation");
            })
            .expect("start listener");

        // A client that fails UTF-8 decoding must not break later activations.
        TcpStream::connect(address)
            .unwrap()
            .write_all(b"\xff\n")
            .unwrap();

        for target in [
            ActivationTarget::Launcher,
            ActivationTarget::Clipboard,
            ActivationTarget::Main,
        ] {
            assert!(matches!(
                acquire_at(&lock_path, &endpoint_path, "io.oksyd.Test", Some(target))
                    .expect("activate primary"),
                InstanceRole::Secondary
            ));
            assert_eq!(
                activated_rx
                    .recv_timeout(Duration::from_secs(1))
                    .expect("primary receives activation"),
                target
            );
        }
    }

    #[test]
    fn dropping_primary_releases_lock_and_endpoint() {
        let _process_boundary = crate::process_boundary_test_guard();
        let directory = TestDirectory::new();
        let lock_path = directory.0.join("process.lock");
        let endpoint_path = directory.0.join("endpoint.json");
        let primary = match acquire_at(
            &lock_path,
            &endpoint_path,
            "io.oksyd.Test",
            Some(ActivationTarget::Main),
        )
        .expect("acquire primary")
        {
            InstanceRole::Primary(primary) => primary,
            InstanceRole::Secondary => panic!("first instance must be primary"),
        };
        assert!(endpoint_path.exists());
        drop(primary);
        assert!(!endpoint_path.exists());

        assert!(matches!(
            acquire_at(
                &lock_path,
                &endpoint_path,
                "io.oksyd.Test",
                Some(ActivationTarget::Main),
            )
            .expect("reacquire primary"),
            InstanceRole::Primary(_)
        ));
    }

    #[test]
    fn background_secondary_does_not_activate_primary() {
        let _process_boundary = crate::process_boundary_test_guard();
        let directory = TestDirectory::new();
        let lock_path = directory.0.join("process.lock");
        let endpoint_path = directory.0.join("endpoint.json");
        let mut primary = match acquire_at(
            &lock_path,
            &endpoint_path,
            "io.oksyd.Test",
            Some(ActivationTarget::Main),
        )
        .expect("acquire primary")
        {
            InstanceRole::Primary(primary) => primary,
            InstanceRole::Secondary => panic!("first instance must be primary"),
        };
        let (activated_tx, activated_rx) = mpsc::channel();
        primary
            .start_listener_with(move |target| {
                activated_tx.send(target).expect("report activation");
            })
            .expect("start listener");

        assert!(matches!(
            acquire_at(&lock_path, &endpoint_path, "io.oksyd.Test", None)
                .expect("background secondary exits"),
            InstanceRole::Secondary
        ));
        // The idle listener must wake and exit without a final activation.
        drop(primary);
        assert_eq!(
            activated_rx.try_recv(),
            Err(mpsc::TryRecvError::Disconnected)
        );
        assert!(!endpoint_path.exists());
    }
}
