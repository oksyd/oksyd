//! A short-lived, target-specific text paste. Do not enable accessibility,
//! request a remote-control session or synthesize global key presses.
use std::{future::Future, time::Duration};

use async_io::Timer;
use atspi_proxies::{
    accessible::{AccessibleProxy, ObjectRefExt},
    bus::{BusProxy, StatusProxy},
    collection::CollectionProxy,
    common::{MatchType, ObjectMatchRule, ObjectRefOwned, Role, SortOrder, State, StateSet},
    proxy_ext::ProxyExt,
};
use futures_util::{
    StreamExt,
    future::{Either, select},
    stream,
};
use zbus::{Connection, connection::Builder, proxy::CacheProperties};

pub(crate) struct PasteTarget {
    connection: Connection,
    window: ObjectRefOwned,
    field: ObjectRefOwned,
    caret: i32,
}

impl PasteTarget {
    pub(crate) fn focused() -> Option<Self> {
        bounded(Duration::from_millis(140), locate())
    }

    pub(crate) fn paste(self, expected: &str) {
        // Never retry PasteText: a missing response does not mean the
        // application failed to paste. A failed preflight is copy-only.
        let _ = bounded(
            Duration::from_millis(400),
            self.paste_once(|| {
                arboard::Clipboard::new()
                    .and_then(|mut clipboard| clipboard.get_text())
                    .is_ok_and(|current| current == expected)
            }),
        );
    }

    async fn paste_once(self, clipboard_unchanged: impl FnOnce() -> bool) -> Option<()> {
        let window = self
            .window
            .as_accessible_proxy(&self.connection)
            .await
            .ok()?;
        let field = self
            .field
            .as_accessible_proxy(&self.connection)
            .await
            .ok()?;
        for _ in 0..8 {
            if active(&window).await && editable(&field).await {
                let interfaces = field.proxies().await.ok()?;
                let text = interfaces.text().await.ok()?;
                let target = interfaces.editable_text().await.ok()?;
                if active_window(&self.connection).await? != self.window
                    || !clipboard_unchanged()
                    || !active(&window).await
                    || !editable(&field).await
                    || selection_count(&text).await? != 0
                    || text.caret_offset().await.ok()? != self.caret
                {
                    return None;
                }
                return target.paste_text(self.caret).await.ok()?.then_some(());
            }
            Timer::after(Duration::from_millis(20)).await;
        }
        None
    }
}

fn bounded<T>(limit: Duration, task: impl Future<Output = Option<T>>) -> Option<T> {
    async_io::block_on(async {
        match select(Box::pin(task), Box::pin(Timer::after(limit))).await {
            Either::Left((value, _)) => value,
            Either::Right(_) => None,
        }
    })
}

async fn locate() -> Option<PasteTarget> {
    let session = Connection::session().await.ok()?;
    if !StatusProxy::new(&session)
        .await
        .ok()?
        .is_enabled()
        .await
        .ok()?
    {
        return None;
    }
    let address = BusProxy::new(&session)
        .await
        .ok()?
        .get_address()
        .await
        .ok()?;
    let connection = Builder::address(address.as_str())
        .ok()?
        .build()
        .await
        .ok()?;
    on_bus(connection).await
}

async fn on_bus(connection: Connection) -> Option<PasteTarget> {
    let window = active_window(&connection).await?;
    let field = focused_field(&connection, &window).await?;
    let caret = {
        let control = field.as_accessible_proxy(&connection).await.ok()?;
        if !editable(&control).await {
            return None;
        }
        let interfaces = control.proxies().await.ok()?;
        interfaces.editable_text().await.ok()?;
        let text = interfaces.text().await.ok()?;
        if selection_count(&text).await? != 0 {
            return None;
        }
        text.caret_offset().await.ok()?
    };
    (caret >= 0).then_some(PasteTarget {
        connection,
        window,
        field,
        caret,
    })
}

async fn selection_count(text: &atspi_proxies::text::TextProxy<'_>) -> Option<i32> {
    // get_nselections in atspi-proxies 0.13 generates "GetNselections";
    // the actual case-sensitive AT-SPI method has a capital S.
    text.inner().call("GetNSelections", &()).await.ok()
}

async fn active_window(connection: &Connection) -> Option<ObjectRefOwned> {
    let registry = AccessibleProxy::builder(connection)
        .destination("org.a11y.atspi.Registry")
        .ok()?
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .ok()?;
    let apps = registry.get_children().await.ok()?;
    let mut windows = stream::iter(apps)
        .map(|app| async move {
            let root = app.as_accessible_proxy(connection).await.ok()?;
            let windows = root.get_children().await.ok()?;
            let mut active_windows = Vec::new();
            for window in windows {
                if window.name() == app.name()
                    && let Ok(proxy) = window.as_accessible_proxy(connection).await
                    && active(&proxy).await
                {
                    active_windows.push(window.clone());
                    if active_windows.len() > 1 {
                        break;
                    }
                }
            }
            Some(active_windows)
        })
        .buffer_unordered(12)
        .filter_map(std::future::ready)
        .flat_map(stream::iter)
        .take(2)
        .collect::<Vec<_>>()
        .await;
    if windows.len() != 1 {
        return None;
    }
    windows.pop()
}

async fn focused_field(connection: &Connection, window: &ObjectRefOwned) -> Option<ObjectRefOwned> {
    let collection = CollectionProxy::builder(connection)
        .destination(window.name()?.clone())
        .ok()?
        .path(window.path())
        .ok()?
        .cache_properties(CacheProperties::No)
        .build()
        .await
        .ok()?;
    let rule = ObjectMatchRule::builder()
        .states([State::Focused, State::Editable], MatchType::All)
        .build();
    if let Ok(mut fields) = collection
        .get_matches(rule, SortOrder::Canonical, 2, true)
        .await
    {
        if fields.len() != 1 {
            return None;
        }
        return fields.pop().filter(|field| field.name() == window.name());
    }
    // Some GTK applications expose Accessible but not Collection.
    // Inspect only state and object paths in the original active window.
    let mut pending = vec![window.clone()];
    for _ in 0..128 {
        let object = pending.pop()?;
        if object.name() != window.name() {
            continue;
        }
        let proxy = object.as_accessible_proxy(connection).await.ok()?;
        let state = proxy.get_state().await.ok()?;
        if state.contains(State::Focused) {
            return Some(object.clone());
        }
        if state.contains(State::Defunct) || state.contains(State::ManagesDescendants) {
            continue;
        }
        if let Ok(children) = proxy.get_children().await {
            pending.extend(children.into_iter().take(128).rev());
        }
    }
    None
}

async fn active(window: &AccessibleProxy<'_>) -> bool {
    window
        .get_state()
        .await
        .is_ok_and(|state| state.contains(State::Active) && !state.contains(State::Defunct))
}

async fn editable(field: &AccessibleProxy<'_>) -> bool {
    let Ok(state) = field.get_state().await else {
        return false;
    };
    field
        .get_role()
        .await
        .is_ok_and(|role| safe_field(role, state))
}

fn safe_field(role: Role, state: StateSet) -> bool {
    matches!(role, Role::Entry | Role::Text)
        && state.contains(State::Editable | State::Focused)
        && !state.contains(State::ReadOnly)
        && !state.contains(State::Defunct)
}

#[cfg(test)]
mod tests;
