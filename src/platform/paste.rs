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

pub(crate) use super::PasteOutcome;
use crate::{process::CancellationToken, providers::clipboard::has_line_break};
#[cfg(target_os = "linux")]
mod feedback;
#[cfg(target_os = "linux")]
pub(crate) use feedback::notify_fallback;
#[cfg(not(target_os = "linux"))]
pub(crate) fn notify_fallback(_: &str) {}

pub(crate) struct PasteTarget {
    connection: Connection,
    window: ObjectRefOwned,
    field: ObjectRefOwned,
    caret: i32,
    multiline: bool,
}

impl PasteTarget {
    pub(crate) fn focused() -> Option<Self> {
        async_io::block_on(bounded(Duration::from_millis(140), locate()))
    }

    pub(crate) const fn allows_multiline(&self) -> bool {
        self.multiline
    }

    pub(crate) fn paste(self, expected: &str, pending: &CancellationToken) -> PasteOutcome {
        async_io::block_on(self.paste_once(expected, pending, || {
            arboard::Clipboard::new()
                .and_then(|mut clipboard| clipboard.get_text())
                .is_ok_and(|current| current == expected)
        }))
    }

    async fn paste_once(
        self,
        expected: &str,
        pending: &CancellationToken,
        clipboard_unchanged: impl FnOnce() -> bool,
    ) -> PasteOutcome {
        let multiline = has_line_break(expected);
        if multiline && !self.allows_multiline() {
            return PasteOutcome::CopyOnly;
        }
        let mut dispatched = false;
        let attempt = self.checked_paste(multiline, pending, clipboard_unchanged, &mut dispatched);
        match bounded(Duration::from_millis(400), attempt).await {
            Some(outcome) => outcome,
            None if dispatched => PasteOutcome::Unconfirmed,
            None => PasteOutcome::CopyOnly,
        }
    }

    async fn checked_paste(
        self,
        multiline: bool,
        pending: &CancellationToken,
        clipboard_unchanged: impl FnOnce() -> bool,
        dispatched: &mut bool,
    ) -> Option<PasteOutcome> {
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
            if pending.is_cancelled() {
                return None;
            }
            if active(&window).await
                && let Some(state) = editable_state(&field).await
            {
                if multiline && !supports_multiline(state) {
                    return None;
                }
                let interfaces = field.proxies().await.ok()?;
                let text = interfaces.text().await.ok()?;
                let target = interfaces.editable_text().await.ok()?;
                if active_window(&self.connection).await? != self.window {
                    return None;
                }
                if !clipboard_unchanged() {
                    return Some(PasteOutcome::ClipboardChanged);
                }
                if !active(&window).await
                    || selection_count(&text).await? != 0
                    || text.caret_offset().await.ok()? != self.caret
                {
                    return None;
                }
                let state = editable_state(&field).await?;
                if pending.is_cancelled() || (multiline && !supports_multiline(state)) {
                    return None;
                }
                // A lost reply or timeout can follow a successful paste.
                // Mark dispatch before awaiting the call and never retry it.
                *dispatched = true;
                return target
                    .paste_text(self.caret)
                    .await
                    .ok()?
                    .then_some(PasteOutcome::Pasted);
            }
            Timer::after(Duration::from_millis(20)).await;
        }
        None
    }
}

async fn bounded<T>(limit: Duration, task: impl Future<Output = Option<T>>) -> Option<T> {
    match select(Box::pin(task), Timer::after(limit)).await {
        Either::Left((value, _)) => value,
        Either::Right(_) => None,
    }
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
    let (caret, multiline) = {
        let control = field.as_accessible_proxy(&connection).await.ok()?;
        let state = editable_state(&control).await?;
        let interfaces = control.proxies().await.ok()?;
        interfaces.editable_text().await.ok()?;
        let text = interfaces.text().await.ok()?;
        if selection_count(&text).await? != 0 {
            return None;
        }
        (text.caret_offset().await.ok()?, supports_multiline(state))
    };
    (caret >= 0).then_some(PasteTarget {
        connection,
        window,
        field,
        caret,
        multiline,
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
    // Match Collection's uniqueness rule. A partial walk cannot establish
    // that there is only one destination, even if we already saw one.
    let mut pending = vec![window.clone()];
    let mut candidate = None;
    let mut remaining = 128;
    while let Some(object) = pending.pop() {
        remaining -= 1;
        if object.name() != window.name() {
            continue;
        }
        let proxy = object.as_accessible_proxy(connection).await.ok()?;
        let state = proxy.get_state().await.ok()?;
        if state.contains(State::Defunct) {
            continue;
        }
        if state.contains(State::Focused | State::Editable) {
            if candidate.is_some() {
                return None;
            }
            candidate = Some(object.clone());
        }
        if !state.contains(State::ManagesDescendants) {
            let children = proxy.get_children().await.ok()?;
            if children.len() + pending.len() > remaining {
                return None;
            }
            pending.extend(children.into_iter().rev());
        }
    }
    candidate
}

async fn active(window: &AccessibleProxy<'_>) -> bool {
    window
        .get_state()
        .await
        .is_ok_and(|state| state.contains(State::Active) && !state.contains(State::Defunct))
}

async fn editable_state(field: &AccessibleProxy<'_>) -> Option<StateSet> {
    let state = field.get_state().await.ok()?;
    safe_field(field.get_role().await.ok()?, state).then_some(state)
}

// Missing or contradictory flags never authorize a multiline paste.
fn supports_multiline(state: StateSet) -> bool {
    state.contains(State::MultiLine) && !state.contains(State::SingleLine)
}

fn safe_field(role: Role, state: StateSet) -> bool {
    matches!(role, Role::Entry | Role::Text)
        && state.contains(State::Editable | State::Focused)
        && !state.contains(State::ReadOnly)
        && !state.contains(State::Defunct)
}

#[cfg(test)]
mod tests;
