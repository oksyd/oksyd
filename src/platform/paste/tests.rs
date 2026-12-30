use std::{
    os::unix::net::UnixStream,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, AtomicUsize, Ordering::Relaxed},
    },
};

use atspi::{ObjectRef, zbus};
use zbus::zvariant::ObjectPath;

use super::*;

#[test]
fn paste_requires_an_unambiguous_editable_text_target() {
    let ready = StateSet::new(State::Editable | State::Focused);
    assert!(safe_field(Role::Text, ready));
    assert!(safe_field(Role::Entry, ready));
    for role in [Role::PasswordText, Role::Terminal, Role::DocumentWeb] {
        assert!(!safe_field(role, ready));
    }
    assert!(!safe_field(Role::Text, State::Editable.into()));
    assert!(!safe_field(Role::Text, State::Focused.into()));
    for denial in [State::ReadOnly, State::Defunct] {
        let mut state = ready;
        state.insert(denial);
        assert!(!safe_field(Role::Text, state));
    }
}

#[derive(Default)]
struct Entry {
    focused: AtomicBool,
    multiline: AtomicBool,
    single_line: AtomicBool,
    caret: AtomicI32,
    selections: AtomicI32,
    pastes: AtomicUsize,
    decline: AtomicBool,
    slow_reply: AtomicBool,
}

struct Accessible {
    children: Vec<ObjectRefOwned>,
    entry: Option<Arc<Entry>>,
}

#[zbus::interface(crate = "atspi::zbus", name = "org.a11y.atspi.Accessible")]
impl Accessible {
    fn get_children(&self) -> Vec<ObjectRefOwned> {
        self.children.clone()
    }

    fn get_state(&self) -> StateSet {
        match &self.entry {
            Some(entry) if entry.focused.load(Relaxed) => {
                let mut state = StateSet::new(State::Editable | State::Focused);
                if entry.multiline.load(Relaxed) {
                    state.insert(State::MultiLine);
                }
                if entry.single_line.load(Relaxed) {
                    state.insert(State::SingleLine);
                }
                state
            }
            Some(_) => State::Editable.into(),
            None => State::Active.into(),
        }
    }

    fn get_role(&self) -> Role {
        if self.entry.is_some() {
            Role::Entry
        } else {
            Role::Frame
        }
    }

    fn get_interfaces(&self) -> Vec<&'static str> {
        if self.entry.is_some() {
            vec!["org.a11y.atspi.Text", "org.a11y.atspi.EditableText"]
        } else {
            Vec::new()
        }
    }
}

struct Text(Arc<Entry>);

#[zbus::interface(crate = "atspi::zbus", name = "org.a11y.atspi.Text")]
impl Text {
    #[zbus(name = "GetNSelections")]
    fn get_n_selections(&self) -> i32 {
        self.0.selections.load(Relaxed)
    }

    #[zbus(property)]
    fn caret_offset(&self) -> i32 {
        self.0.caret.load(Relaxed)
    }
}

struct Editable(Arc<Entry>);

#[zbus::interface(crate = "atspi::zbus", name = "org.a11y.atspi.EditableText")]
impl Editable {
    async fn paste_text(&self, position: i32) -> bool {
        self.0.pastes.fetch_add(1, Relaxed);
        if self.0.slow_reply.load(Relaxed) {
            Timer::after(Duration::from_secs(1)).await;
        }
        !self.0.decline.load(Relaxed) && self.0.caret.load(Relaxed) == position
    }
}

fn entry_server(stream: UnixStream, entry: &Arc<Entry>) -> zbus::Result<Builder<'static>> {
    // With serve_at, build() waits for the method dispatcher to subscribe
    // before the socket reader can receive the client's first request.
    let mut server = Builder::async_io_unix_stream(stream)
        .server(zbus::Guid::generate())?
        .p2p();
    for (path, child) in [
        ("/org/a11y/atspi/accessible/root", "/app"),
        ("/app", "/window"),
        ("/window", "/field"),
    ] {
        let child = ObjectRef::new_owned(
            zbus::names::UniqueName::from_static_str(":1.42")?,
            ObjectPath::from_static_str(child)?,
        );
        server = server.serve_at(
            path,
            Accessible {
                children: vec![child],
                entry: None,
            },
        )?;
    }
    server
        .serve_at(
            "/field",
            Accessible {
                children: Vec::new(),
                entry: Some(Arc::clone(entry)),
            },
        )?
        .serve_at("/field", Text(Arc::clone(entry)))?
        .serve_at("/field", Editable(Arc::clone(entry)))
}

async fn entry_bus(entry: &Arc<Entry>) -> zbus::Result<(Connection, Connection)> {
    let (server, client) = UnixStream::pair()?;
    let server = entry_server(server, entry)?;
    let client = Builder::async_io_unix_stream(client).p2p();
    futures_util::future::try_join(server.build(), client.build()).await
}

async fn add_sibling(
    bus: &Connection,
    parent: &'static str,
    entry: Option<Arc<Entry>>,
) -> zbus::Result<()> {
    let server = bus.object_server();
    server
        .at(
            "/second",
            Accessible {
                children: Vec::new(),
                entry,
            },
        )
        .await?;
    let app = server.interface::<_, Accessible>(parent).await?;
    app.get_mut().await.children.push(ObjectRef::new_owned(
        zbus::names::UniqueName::from_static_str(":1.42")?,
        ObjectPath::from_static_str("/second")?,
    ));
    Ok(())
}

#[test]
fn fallback_ignores_unfocused_siblings_but_rejects_two_focused_entries() {
    let entry = Arc::new(Entry {
        focused: AtomicBool::new(true),
        ..Entry::default()
    });
    let sibling = Arc::new(Entry::default());
    let result = async_io::block_on(bounded(Duration::from_secs(5), async {
        let (bus, client) = entry_bus(&entry).await.unwrap();
        add_sibling(&bus, "/window", Some(sibling.clone()))
            .await
            .unwrap();
        assert!(on_bus(client.clone()).await.is_some());
        sibling.focused.store(true, Relaxed);
        assert!(on_bus(client).await.is_none());
        assert_eq!(entry.pastes.load(Relaxed), 0);
        Some(())
    }));
    assert!(result.is_some());
}

// The real session bus, desktop accessibility settings and clipboard are never touched.
#[test]
fn paste_rechecks_the_original_entry_on_an_isolated_bus() {
    let entry = Arc::new(Entry {
        focused: AtomicBool::new(true),
        caret: AtomicI32::new(4),
        ..Entry::default()
    });
    let result = async_io::block_on(bounded(Duration::from_secs(5), async {
        let (bus, client) = entry_bus(&entry).await.unwrap();
        let capture = || on_bus(client.clone());
        let pending = CancellationToken::new();
        let target = capture().await.expect("the active entry should be found");
        assert_eq!(
            target.paste_once("Note", &pending, || true).await,
            PasteOutcome::Pasted
        );
        assert_eq!(entry.pastes.load(Relaxed), 1);
        let target = capture().await.unwrap();
        assert_eq!(
            target.paste_once("Note", &pending, || false).await,
            PasteOutcome::ClipboardChanged
        );
        // Simulate a privacy change between checking the copied text and
        // dispatching the request to the focused field.
        let target = capture().await.unwrap();
        let cancelled = CancellationToken::new();
        assert_eq!(
            target
                .paste_once("Note", &cancelled, || {
                    cancelled.cancel();
                    true
                })
                .await,
            PasteOutcome::CopyOnly
        );
        assert_eq!(entry.pastes.load(Relaxed), 1);
        let target = capture().await.unwrap();
        entry.caret.store(3, Relaxed);
        assert_eq!(
            target.paste_once("Note", &pending, || true).await,
            PasteOutcome::CopyOnly
        );
        let target = capture().await.unwrap();
        entry.selections.store(1, Relaxed);
        assert_eq!(
            target.paste_once("Note", &pending, || true).await,
            PasteOutcome::CopyOnly
        );
        assert!(capture().await.is_none());
        entry.selections.store(0, Relaxed);
        let target = capture().await.unwrap();
        entry.focused.store(false, Relaxed);
        assert_eq!(
            target.paste_once("Note", &pending, || true).await,
            PasteOutcome::CopyOnly
        );
        entry.focused.store(true, Relaxed);
        assert_eq!(entry.pastes.load(Relaxed), 1);

        let target = capture().await.unwrap();
        entry.decline.store(true, Relaxed);
        assert_eq!(
            target.paste_once("Note", &pending, || true).await,
            PasteOutcome::Unconfirmed
        );
        assert_eq!(entry.pastes.load(Relaxed), 2);
        entry.decline.store(false, Relaxed);
        let target = capture().await.unwrap();
        entry.slow_reply.store(true, Relaxed);
        assert_eq!(
            target.paste_once("Note", &pending, || true).await,
            PasteOutcome::Unconfirmed
        );
        assert_eq!(entry.pastes.load(Relaxed), 3);

        let target = capture().await.unwrap();
        add_sibling(&bus, "/app", None).await.unwrap();
        assert_eq!(
            target.paste_once("Note", &pending, || true).await,
            PasteOutcome::CopyOnly
        );
        assert!(capture().await.is_none());
        assert_eq!(entry.pastes.load(Relaxed), 3);
        Some(())
    }));
    assert!(result.is_some(), "the isolated bus test timed out");
}

#[test]
fn multiline_requires_explicit_support_from_capture_to_dispatch() {
    let entry = Arc::new(Entry {
        focused: AtomicBool::new(true),
        ..Entry::default()
    });
    let result = async_io::block_on(bounded(Duration::from_secs(5), async {
        let (_bus, client) = entry_bus(&entry).await.unwrap();
        let capture = || on_bus(client.clone());
        let pending = CancellationToken::new();
        for (multi, single) in [(false, false), (false, true), (true, true)] {
            entry.multiline.store(multi, Relaxed);
            entry.single_line.store(single, Relaxed);
            let target = capture().await.unwrap();
            assert!(!target.allows_multiline());
            // A later change must not broaden the original permission.
            entry.multiline.store(true, Relaxed);
            entry.single_line.store(false, Relaxed);
            assert_eq!(
                target
                    .paste_once("Note\n", &pending, || panic!("unexpected clipboard read"))
                    .await,
                PasteOutcome::CopyOnly
            );
        }
        let target = capture().await.unwrap();
        assert!(target.allows_multiline());
        entry.multiline.store(false, Relaxed);
        assert_eq!(
            target
                .paste_once("a\rb", &pending, || panic!("lost multiline support"))
                .await,
            PasteOutcome::CopyOnly
        );
        entry.multiline.store(true, Relaxed);
        let target = capture().await.unwrap();
        assert_eq!(
            target
                .paste_once("a\u{2028}b", &pending, || {
                    entry.single_line.store(true, Relaxed);
                    true
                })
                .await,
            PasteOutcome::CopyOnly
        );
        assert_eq!(entry.pastes.load(Relaxed), 0);
        entry.single_line.store(false, Relaxed);
        let target = capture().await.unwrap();
        assert_eq!(
            target.paste_once("a\r\nb", &pending, || true).await,
            PasteOutcome::Pasted
        );
        assert_eq!(entry.pastes.load(Relaxed), 1);
        Some(())
    }));
    assert!(result.is_some(), "the isolated bus test timed out");
}
