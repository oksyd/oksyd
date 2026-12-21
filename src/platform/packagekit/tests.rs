use std::{
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering::Relaxed},
    },
    time::Duration,
};

use async_io::Timer;
use futures_util::future::{Either, select, try_join};
use zbus::{
    Connection, Message,
    connection::Builder,
    fdo,
    message::{Flags, Header},
    zvariant::ObjectPath,
};

use super::{Outcome, transact};

const OWNER: &str = ":1.42";
const TRANSACTION: &str = "/org/freedesktop/PackageKit/transactions/test";
const INTERFACE: &str = "org.freedesktop.PackageKit.Transaction";
const PACKAGE: &str = "/test/updates/oksyd_1.2.3-1_amd64.deb";

// A peer-to-peer connection has no bus daemon. Give the proxy a unique owner
// so that its normal D-Bus signal sender checks are exercised unchanged.
struct Bus(&'static str);

#[zbus::interface(name = "org.freedesktop.DBus")]
impl Bus {
    fn get_name_owner(&self, name: &str) -> fdo::Result<&'static str> {
        if name == "org.freedesktop.PackageKit" {
            Ok(self.0)
        } else {
            Err(fdo::Error::NameHasNoOwner(name.into()))
        }
    }
}

struct PackageKit(ObjectPath<'static>);

#[zbus::interface(name = "org.freedesktop.PackageKit")]
impl PackageKit {
    fn create_transaction(&self) -> ObjectPath<'static> {
        self.0.clone()
    }
}

struct Transaction {
    interactive: bool,
    calls: Arc<AtomicUsize>,
    exit: u32,
    error: Option<u32>,
}

#[zbus::interface(name = "org.freedesktop.PackageKit.Transaction")]
impl Transaction {
    fn set_hints(&mut self, hints: Vec<String>) {
        self.interactive = hints.into_iter().any(|hint| hint == "interactive=true");
    }

    async fn install_files(
        &self,
        flags: u64,
        paths: Vec<String>,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: Header<'_>,
    ) -> fdo::Result<()> {
        if !self.interactive
            || !header
                .primary()
                .flags()
                .contains(Flags::AllowInteractiveAuth)
            || flags != 0
            || paths != [PACKAGE]
        {
            return Err(fdo::Error::InvalidArgs(
                "unexpected installation request".into(),
            ));
        }
        self.calls.fetch_add(1, Relaxed);
        // Signals deliberately arrive before the method reply.
        if let Some(code) = self.error {
            let error = Message::signal(TRANSACTION, INTERFACE, "ErrorCode")?
                .sender(OWNER)?
                .build(&(code, "private backend details"))?;
            connection.send(&error).await?;
        }
        let finished = Message::signal(TRANSACTION, INTERFACE, "Finished")?
            .sender(OWNER)?
            .build(&(self.exit, 25_u32))?;
        connection.send(&finished).await?;
        Ok(())
    }
}

fn run_transaction(exit: u32, error: Option<u32>) -> anyhow::Result<Outcome> {
    let (server, client) = UnixStream::pair()?;
    let calls = Arc::new(AtomicUsize::new(0));
    let server = Builder::async_io_unix_stream(server)
        .server(zbus::Guid::generate())?
        .p2p()
        .serve_at("/org/freedesktop/DBus", Bus(OWNER))?
        .serve_at(
            "/org/freedesktop/PackageKit",
            PackageKit(ObjectPath::from_static_str(TRANSACTION)?),
        )?
        .serve_at(
            TRANSACTION,
            Transaction {
                interactive: false,
                calls: Arc::clone(&calls),
                exit,
                error,
            },
        )?;
    let client = Builder::async_io_unix_stream(client).p2p();
    let request = async {
        let (_service, connection) = try_join(server.build(), client.build()).await?;
        transact(&connection, PACKAGE).await
    };
    let timer = Timer::after(Duration::from_secs(5));
    let Either::Left((result, _)) = async_io::block_on(select(std::pin::pin!(request), timer))
    else {
        panic!("the isolated PackageKit transaction timed out");
    };
    assert_eq!(
        calls.load(Relaxed),
        1,
        "unexpected InstallFiles call count: {result:?}"
    );
    result
}

#[test]
fn observes_success_even_when_finished_precedes_the_method_reply() {
    assert_eq!(run_transaction(1, None).unwrap(), Outcome::Installed);
}

#[test]
fn cancellation_and_refused_authorization_are_not_success() {
    assert_eq!(run_transaction(3, None).unwrap(), Outcome::Cancelled);
    // The backend may report a failed exit with a more specific error code.
    for cancelled in [17, 48] {
        assert_eq!(
            run_transaction(2, Some(cancelled)).unwrap(),
            Outcome::Cancelled
        );
    }
}

#[test]
fn transaction_errors_override_success_without_exposing_backend_details() {
    for exit in [1, 2] {
        let error = run_transaction(exit, Some(58)).unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("58"));
        assert!(!message.contains("private backend details"));
    }
}
