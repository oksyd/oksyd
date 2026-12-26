//! Observe only the login that owns this process. The same user can have an
//! unrelated SSH session or another graphical desktop open at the same time.
use std::{env, future::Future, thread, time::Duration};

use async_io::Timer;
use futures_util::{
    StreamExt,
    future::{Either, select},
};
use zbus::{
    Connection, Proxy,
    proxy::{MethodFlags, SignalStream},
    zvariant::{OwnedObjectPath, OwnedValue},
};

const LOGIN: &str = "org.freedesktop.login1";
const SESSION: &str = "org.freedesktop.login1.Session";
const SCREEN_SAVER: &str = "org.gnome.ScreenSaver";
const TIMEOUT: Duration = Duration::from_millis(750);
const RETRY: Duration = Duration::from_secs(15);
const REFRESH: Duration = Duration::from_secs(60);

pub(crate) struct SessionMonitor {
    stop: async_channel::Sender<()>,
}

impl SessionMonitor {
    pub(crate) fn start(notify: impl Fn(bool, bool) + Send + 'static) -> anyhow::Result<Self> {
        let (stop, receiver) = async_channel::bounded(1);
        thread::Builder::new()
            .name("desktop-session".into())
            .spawn(move || {
                async_io::block_on(async {
                    let stop = std::pin::pin!(receiver.recv());
                    let watching = std::pin::pin!(watch(notify));
                    let _ = select(stop, watching).await;
                });
            })?;
        Ok(Self { stop })
    }
}

impl Drop for SessionMonitor {
    fn drop(&mut self) {
        self.stop.close();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct State {
    locked: bool,
    remote: bool,
}

async fn watch(notify: impl Fn(bool, bool)) {
    let remote = ["XRDP_SESSION", "XRDP_SOCKET_PATH", "SSH_CONNECTION"]
        .iter()
        .any(|key| env::var_os(key).is_some_and(|value| !value.is_empty()));
    let mut previous = None;
    let mut found_login = false;
    loop {
        let mut source = bounded(async {
            let bus = Connection::system().await.ok()?;
            login(&bus, env::var("XDG_SESSION_ID").ok().as_deref()).await
        })
        .await;
        if source.is_some() {
            found_login = true;
        } else if !found_login {
            // The GNOME bus can be shared by multiple logins. Never let its
            // unlock override a lock already reported by our own login.
            source = bounded(async {
                let bus = Connection::session().await.ok()?;
                screen_saver(&bus, remote).await
            })
            .await;
        }
        let Some((mut state, mut changes)) = source else {
            // Report once even on unsupported desktops, then keep the last
            // known state across timeouts and bus restarts.
            if previous.is_none() {
                previous = Some(State {
                    locked: false,
                    remote,
                });
                notify(false, remote);
            }
            Timer::after(RETRY).await;
            continue;
        };
        loop {
            if previous != Some(state) {
                previous = Some(state);
                notify(state.locked, state.remote);
            }
            // A service restart can lose signals. Recheck our login in place,
            // or retry logind if only the GNOME fallback was available.
            match select(changes.signals.next(), Timer::after(REFRESH)).await {
                Either::Left((None, _)) => {
                    Timer::after(RETRY).await;
                    break;
                }
                Either::Right(_) if !found_login => break,
                _ => {}
            }
            let Some(next) = bounded(changes.read()).await else {
                break;
            };
            state = next;
        }
    }
}

async fn bounded<T>(task: impl Future<Output = Option<T>>) -> Option<T> {
    match select(std::pin::pin!(task), Timer::after(TIMEOUT)).await {
        Either::Left((result, _)) => result,
        Either::Right(_) => None,
    }
}

struct Changes {
    source: Source,
    signals: SignalStream<'static>,
}

enum Source {
    Session(Proxy<'static>),
    ScreenSaver { proxy: Proxy<'static>, remote: bool },
}

impl Changes {
    async fn read(&self) -> Option<State> {
        Some(match &self.source {
            Source::ScreenSaver { proxy, remote } => State {
                locked: proxy
                    .call_with_flags("GetActive", MethodFlags::NoAutoStart.into(), &())
                    .await
                    .ok()??,
                remote: *remote,
            },
            Source::Session(proxy) => State {
                locked: property(proxy, "LockedHint").await?,
                remote: property(proxy, "Remote").await?,
            },
        })
    }
}

async fn property(service: &Proxy<'_>, key: &str) -> Option<bool> {
    let value: OwnedValue = service.call("Get", &(SESSION, key)).await.ok()?;
    bool::try_from(value).ok()
}

async fn login(bus: &Connection, id: Option<&str>) -> Option<(State, Changes)> {
    let manager = Proxy::new(
        bus,
        LOGIN,
        "/org/freedesktop/login1",
        "org.freedesktop.login1.Manager",
    )
    .await
    .ok()?;
    // A process started by the per-user service manager may be outside
    // the login scope. Use its explicit session ID, never the user's
    // default display or the first entry in a list of sessions.
    let path: OwnedObjectPath = if let Ok(path) = manager
        .call("GetSessionByPID", &(std::process::id(),))
        .await
    {
        path
    } else {
        let id = id.filter(|id| !id.is_empty())?;
        manager.call("GetSession", &(id,)).await.ok()?
    };
    let service = Proxy::new(bus, LOGIN, path, "org.freedesktop.DBus.Properties")
        .await
        .ok()?;
    // Register before reading, so a concurrent lock cannot slip through.
    let signals = service
        .receive_signal_with_args("PropertiesChanged", &[(0, SESSION)])
        .await
        .ok()?;
    let changes = Changes {
        source: Source::Session(service),
        signals,
    };
    Some((changes.read().await?, changes))
}

async fn screen_saver(bus: &Connection, remote: bool) -> Option<(State, Changes)> {
    let proxy = Proxy::new(bus, SCREEN_SAVER, "/org/gnome/ScreenSaver", SCREEN_SAVER)
        .await
        .ok()?;
    let signals = proxy.receive_signal("ActiveChanged").await.ok()?;
    let changes = Changes {
        source: Source::ScreenSaver { proxy, remote },
        signals,
    };
    Some((changes.read().await?, changes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::future::try_join;
    use std::{
        os::unix::net::UnixStream,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering::Relaxed},
        },
    };
    use zbus::{
        Message,
        connection::Builder,
        fdo,
        message::{Flags, Header},
        zvariant::ObjectPath,
    };

    const OWNER: &str = ":1.42";
    const PATH: &str = "/org/freedesktop/login1/session/test";

    struct Bus(&'static str);

    #[zbus::interface(name = "org.freedesktop.DBus")]
    impl Bus {
        fn get_name_owner(&self, name: &str) -> fdo::Result<&'static str> {
            if matches!(name, LOGIN | SCREEN_SAVER) {
                Ok(self.0)
            } else {
                Err(fdo::Error::NameHasNoOwner(name.into()))
            }
        }
    }

    struct Manager(bool);

    #[zbus::interface(name = "org.freedesktop.login1.Manager")]
    impl Manager {
        #[zbus(name = "GetSessionByPID")]
        fn get_session_by_pid(&self, pid: u32) -> fdo::Result<ObjectPath<'static>> {
            if self.0 && pid == std::process::id() {
                Ok(ObjectPath::from_static_str(PATH).unwrap())
            } else {
                Err(fdo::Error::Failed("no login scope".into()))
            }
        }

        fn get_session(&self, id: &str) -> fdo::Result<ObjectPath<'static>> {
            if !self.0 && id == "test" {
                Ok(ObjectPath::from_static_str(PATH).unwrap())
            } else {
                Err(fdo::Error::Failed("no such session".into()))
            }
        }
    }

    struct ScreenSaver(bool);

    #[zbus::interface(name = "org.gnome.ScreenSaver")]
    impl ScreenSaver {
        fn get_active(&self, #[zbus(header)] header: Header<'_>) -> bool {
            let flags = header.into_primary().flags();
            self.0
                && flags.contains(Flags::NoAutoStart)
                && !flags.contains(Flags::AllowInteractiveAuth)
        }
    }

    struct Session {
        locked: Arc<AtomicBool>,
        remote: bool,
    }

    #[zbus::interface(name = "org.freedesktop.login1.Session")]
    impl Session {
        #[zbus(property)]
        fn locked_hint(&self) -> bool {
            self.locked.load(Relaxed)
        }

        #[zbus(property)]
        fn remote(&self) -> bool {
            self.remote
        }
    }

    // In-memory peers only. Never connect a unit test to the user's desktop.
    async fn check_login(in_scope: bool) -> anyhow::Result<()> {
        let (server, client) = UnixStream::pair()?;
        let locked = Arc::new(AtomicBool::new(true));
        let server = Builder::async_io_unix_stream(server)
            .server(zbus::Guid::generate())?
            .p2p()
            .serve_at("/org/freedesktop/DBus", Bus(OWNER))?
            .serve_at("/org/freedesktop/login1", Manager(in_scope))?
            .serve_at("/org/gnome/ScreenSaver", ScreenSaver(true))?
            .serve_at(
                PATH,
                Session {
                    locked: Arc::clone(&locked),
                    remote: in_scope,
                },
            )?;
        let client = Builder::async_io_unix_stream(client).p2p();
        let (server, client) = try_join(server.build(), client.build()).await?;
        let id = if in_scope {
            "unrelated"
        } else {
            assert!(login(&client, None).await.is_none());
            let (fallback, _) = screen_saver(&client, true).await.unwrap();
            assert!(fallback.locked && fallback.remote);
            "test"
        };
        let (state, mut changes) = login(&client, Some(id)).await.unwrap();
        assert!(state.locked);
        assert_eq!(state.remote, in_scope);
        locked.store(false, Relaxed);
        let signal = Message::signal(PATH, "org.freedesktop.DBus.Properties", "PropertiesChanged")?
            .sender(OWNER)?
            .build(&(
                SESSION,
                std::collections::HashMap::<&str, zbus::zvariant::Value<'_>>::new(),
                ["LockedHint"].as_slice(),
            ))?;
        server.send(&signal).await?;
        assert!(changes.signals.next().await.is_some());
        let state = changes.read().await.unwrap();
        assert!(!state.locked);
        assert_eq!(state.remote, in_scope);
        Ok(())
    }

    #[test]
    fn prefers_the_process_login_and_falls_back_only_to_its_explicit_id() {
        for in_scope in [true, false] {
            let test = check_login(in_scope);
            let timeout = Timer::after(Duration::from_secs(5));
            let Either::Left((result, _)) =
                async_io::block_on(select(std::pin::pin!(test), timeout))
            else {
                panic!("the isolated login session timed out");
            };
            result.unwrap();
        }
    }
}
