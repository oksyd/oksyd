use std::{
    sync::mpsc,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use slint::{ComponentHandle, Timer, TimerMode};

use crate::{
    i18n::{NativeText, ShortcutPreferences, native_text},
    ui::{I18n, LauncherWindow, MainWindow, runtime},
};

const LAUNCHER: &str = "toggle";
const CLIPBOARD: &str = "clipboard";

#[derive(Clone, Copy, Eq, PartialEq)]
enum Registration {
    // At startup a partial binding still provides a useful global action.
    Startup,
    // A missing, unchanged binding must not block repairs to the other one.
    Rebind { launcher: bool, clipboard: bool },
}

impl Registration {
    fn replacement(
        previous: ShortcutPreferences,
        next: ShortcutPreferences,
        active: [bool; 2],
    ) -> Self {
        Self::Rebind {
            launcher: active[0] || previous.launcher != next.launcher,
            clipboard: active[1] || previous.clipboard != next.clipboard,
        }
    }

    fn required(self) -> [bool; 2] {
        match self {
            Self::Startup => [false, false],
            Self::Rebind {
                launcher,
                clipboard,
            } => [launcher, clipboard],
        }
    }
}

#[derive(Default)]
pub struct HotkeyService {
    preferences: ShortcutPreferences,
    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    native: Option<NativeHotkey>,
    #[cfg(all(unix, not(target_os = "macos")))]
    _portal_thread: Option<std::thread::JoinHandle<()>>,
    #[cfg(all(unix, not(target_os = "macos")))]
    portal_stop: Option<Arc<AtomicBool>>,
}

impl HotkeyService {
    /// Registers the selected shortcut using the current platform API.
    ///
    /// # Errors
    ///
    /// Returns an error when the shortcut manager rejects the binding.
    pub fn install(
        main: &MainWindow,
        launcher: &LauncherWindow,
        preference: ShortcutPreferences,
    ) -> Result<Self> {
        preference.validate()?;
        main.set_hotkey_display(preference.launcher.display_name().into());
        main.set_clipboard_shortcut(preference.clipboard.display_name().into());
        Self::register(main, launcher, preference, Registration::Startup)
    }

    fn register(
        main: &MainWindow,
        launcher: &LauncherWindow,
        preference: ShortcutPreferences,
        mode: Registration,
    ) -> Result<Self> {
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            if std::env::var("XDG_SESSION_TYPE")
                .is_ok_and(|session| session.eq_ignore_ascii_case("wayland"))
            {
                let stop = Arc::new(AtomicBool::new(false));
                let portal_thread = install_wayland_portal(
                    main.as_weak(),
                    launcher.as_weak(),
                    preference,
                    mode,
                    Arc::clone(&stop),
                )?;
                return Ok(Self {
                    preferences: preference,
                    native: None,
                    _portal_thread: Some(portal_thread),
                    portal_stop: Some(stop),
                });
            }
        }

        #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
        {
            let native = NativeHotkey::install(main, launcher, preference, mode)?;
            if main.get_hotkey_error() {
                launcher.invoke_present_status(
                    launcher.global::<I18n>().invoke_hotkey_unavailable(),
                    true,
                );
            }
            Ok(Self {
                preferences: preference,
                native: Some(native),
                #[cfg(all(unix, not(target_os = "macos")))]
                _portal_thread: None,
                #[cfg(all(unix, not(target_os = "macos")))]
                portal_stop: None,
            })
        }

        #[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
        {
            let _ = (main, launcher);
            anyhow::bail!("global shortcuts are not supported on this platform")
        }
    }

    /// Replaces both global shortcuts as one transaction.
    ///
    /// # Errors
    /// Leaves the previous binding active if the new shortcut is unavailable.
    pub fn replace(
        &mut self,
        main: &MainWindow,
        launcher: &LauncherWindow,
        preference: ShortcutPreferences,
    ) -> Result<()> {
        preference.validate()?;
        let mode = Registration::replacement(
            self.preferences,
            preference,
            [
                !main.get_hotkey_error(),
                !main.get_clipboard_shortcut_error(),
            ],
        );
        #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
        if let Some(native) = &self.native {
            native.bind(main, preference, mode)?;
            self.preferences = preference;
            return Ok(());
        }
        *self = Self::register(main, launcher, preference, mode)?;
        Ok(())
    }
}

impl Drop for HotkeyService {
    fn drop(&mut self) {
        #[cfg(all(unix, not(target_os = "macos")))]
        if let Some(stop) = &self.portal_stop {
            stop.store(true, Ordering::Release);
        }
    }
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
use global_hotkey::hotkey::HotKey;

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
struct NativeHotkey {
    manager: global_hotkey::GlobalHotKeyManager,
    keys: std::rc::Rc<std::cell::Cell<[Option<HotKey>; 2]>>,
    poll_timer: Timer,
}

#[cfg(all(unix, not(target_os = "macos")))]
enum PortalEvent {
    Activated(ashpd::desktop::global_shortcuts::Activated),
    ShortcutsChanged(ashpd::desktop::global_shortcuts::ShortcutsChanged),
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
impl NativeHotkey {
    fn install(
        main: &MainWindow,
        ui: &LauncherWindow,
        preference: ShortcutPreferences,
        mode: Registration,
    ) -> Result<Self> {
        use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};

        let native = Self {
            manager: GlobalHotKeyManager::new()
                .context("failed to initialize the global shortcut service")?,
            keys: std::rc::Rc::default(),
            poll_timer: Timer::default(),
        };
        native.bind(main, preference, mode)?;
        let keys = native.keys.clone();
        let weak_main = main.as_weak();
        let weak = ui.as_weak();
        native
            .poll_timer
            .start(TimerMode::Repeated, Duration::from_millis(35), move || {
                while let Ok(event) = GlobalHotKeyEvent::receiver().try_recv() {
                    if event.state != HotKeyState::Pressed {
                        continue;
                    }
                    let [launcher, clipboard] = keys.get();
                    if launcher.is_some_and(|key| key.id() == event.id) {
                        runtime::toggle_launcher_from_weak(&weak);
                    } else if clipboard.is_some_and(|key| key.id() == event.id)
                        && let Some(main) = weak_main.upgrade()
                    {
                        main.invoke_open_clipboard(true);
                    }
                }
            });
        Ok(native)
    }

    fn bind(
        &self,
        main: &MainWindow,
        shortcuts: ShortcutPreferences,
        mode: Registration,
    ) -> Result<()> {
        let desired = [
            shortcuts.launcher.native_accelerator().parse::<HotKey>()?,
            shortcuts.clipboard.native_accelerator().parse::<HotKey>()?,
        ];
        let installed = change_bindings(
            self.keys.get(),
            desired,
            mode,
            |key| Ok(self.manager.register(key)?),
            |key| Ok(self.manager.unregister(key)?),
        )?;
        self.keys.set(installed);
        main.set_hotkey_display(shortcuts.launcher.display_name().into());
        main.set_hotkey_error(installed[0].is_none());
        let messages = main.global::<I18n>();
        main.set_hotkey_status(if installed[0].is_some() {
            messages.invoke_hotkey_ready()
        } else {
            messages.invoke_hotkey_unavailable()
        });
        main.set_clipboard_shortcut(shortcuts.clipboard.display_name().into());
        main.set_clipboard_shortcut_error(installed[1].is_none());
        Ok(())
    }
}

// Register only new keys, then retire obsolete ones. Swapping the two actions
// needs no OS calls: the event dispatcher just gets the new routing table.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn change_bindings(
    previous: [Option<HotKey>; 2],
    desired: [HotKey; 2],
    mode: Registration,
    mut register: impl FnMut(HotKey) -> Result<()>,
    mut unregister: impl FnMut(HotKey) -> Result<()>,
) -> Result<[Option<HotKey>; 2]> {
    let mut next = desired.map(Some);
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let attempt = (|| -> Result<()> {
        for (index, key) in desired.into_iter().enumerate() {
            if previous.contains(&Some(key)) {
                continue;
            }
            match register(key) {
                Ok(()) => added.push(key),
                Err(error) if !mode.required()[index] => {
                    crate::diagnostics::error("global shortcut", &error.to_string());
                    next[index] = None;
                }
                Err(error) => return Err(error),
            }
        }
        for key in previous.into_iter().flatten() {
            if !desired.contains(&key) {
                unregister(key)?;
                removed.push(key);
            }
        }
        Ok(())
    })();
    if let Err(error) = attempt {
        for key in removed {
            register(key).context("failed to restore the previous shortcut")?;
        }
        for key in added {
            unregister(key).context("failed to undo shortcut registration")?;
        }
        return Err(error);
    }
    Ok(next)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn install_wayland_portal(
    main: slint::Weak<MainWindow>,
    launcher: slint::Weak<LauncherWindow>,
    preference: ShortcutPreferences,
    mode: Registration,
    stop: Arc<AtomicBool>,
) -> Result<std::thread::JoinHandle<()>> {
    let (ready_sender, ready_receiver) = mpsc::sync_channel(1);
    let portal_thread = std::thread::spawn(move || {
        let registration_sender = ready_sender.clone();
        if let Err(error) = async_io::block_on(run_wayland_portal(
            main.clone(),
            launcher.clone(),
            preference,
            Arc::clone(&stop),
            mode,
            (mode != Registration::Startup).then_some(registration_sender),
        )) {
            let details = format!("{error:#}");
            if mode == Registration::Startup || ready_sender.send(Err(details.clone())).is_err() {
                crate::diagnostics::error("Wayland global shortcut", &details);
                PortalBindings::default().publish(&main, &launcher, &stop);
            }
        }
    });
    // Startup must not block the first window on a portal consent dialog.
    if mode == Registration::Startup {
        return Ok(portal_thread);
    }
    match ready_receiver
        .recv()
        .context("the Wayland global shortcut registration task stopped")?
    {
        Ok(()) => Ok(portal_thread),
        Err(details) => {
            let _ = portal_thread.join();
            anyhow::bail!("{details}");
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn run_wayland_portal(
    main: slint::Weak<MainWindow>,
    launcher: slint::Weak<LauncherWindow>,
    preference: ShortcutPreferences,
    stop: Arc<AtomicBool>,
    mode: Registration,
    ready: Option<mpsc::SyncSender<std::result::Result<(), String>>>,
) -> Result<()> {
    use ashpd::desktop::global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut};
    use futures_util::StreamExt;

    super::portal::ensure_host_app_registered().await?;
    let portal = GlobalShortcuts::new()
        .await
        .context("the desktop does not provide the GlobalShortcuts portal")?;
    #[allow(clippy::default_trait_access)]
    let session = portal
        .create_session(Default::default())
        .await
        .context("failed to create a global shortcut session")?;
    let trigger = preference.launcher.portal_trigger();
    let clipboard = preference.clipboard.portal_trigger();
    let shortcuts = [
        NewShortcut::new(LAUNCHER, native_text(NativeText::ShowOksyd))
            .preferred_trigger(Some(trigger.as_str())),
        NewShortcut::new(CLIPBOARD, native_text(NativeText::OpenClipboard))
            .preferred_trigger(Some(clipboard.as_str())),
    ];
    let request = portal
        .bind_shortcuts(&session, &shortcuts, None, BindShortcutsOptions::default())
        .await
        .context("failed to request global shortcuts")?;
    let response = request
        .response()
        .context("the user or system rejected the shortcut binding")?;
    // ashpd uses one bus connection for all of our sessions. During a
    // rebind both the old and new listeners may receive the same signal.
    // Session's public serialization is the portal object path.
    let handle = serde_json::to_value(&session)?;
    let handle = handle
        .as_str()
        .context("invalid global shortcut session handle")?;
    let bindings = PortalBindings::read(response.shortcuts());
    let [require_launcher, require_clipboard] = mode.required();
    if (require_launcher && bindings.launcher.is_none())
        || (require_clipboard && bindings.clipboard.is_empty())
    {
        session.close().await?;
        anyhow::bail!("the portal did not bind the requested global shortcuts");
    }

    let activations = portal
        .receive_activated()
        .await
        .context("failed to listen for global shortcut events")?
        .map(PortalEvent::Activated);
    let changes = portal
        .receive_shortcuts_changed()
        .await
        .context("failed to listen for global shortcut changes")?
        .map(PortalEvent::ShortcutsChanged);
    let mut events = futures_util::stream::select(activations, changes);
    if let Some(ready) = ready {
        ready
            .send(Ok(()))
            .context("the shortcut registration owner stopped waiting")?;
    }
    bindings.publish(&main, &launcher, &stop);
    loop {
        if stop.load(Ordering::Acquire) {
            session
                .close()
                .await
                .context("failed to close the replaced global shortcut session")?;
            return Ok(());
        }
        let event = Box::pin(events.next());
        let timer = Box::pin(async_io::Timer::after(Duration::from_millis(100)));
        if let futures_util::future::Either::Left((event, _)) =
            futures_util::future::select(event, timer).await
        {
            let Some(event) = event else {
                anyhow::bail!("the global shortcut portal session ended");
            };
            if event.belongs_to(handle) && !stop.load(Ordering::Acquire) {
                handle_portal_event(event, &main, &launcher, &stop);
            }
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn handle_portal_event(
    event: PortalEvent,
    main: &slint::Weak<MainWindow>,
    launcher: &slint::Weak<LauncherWindow>,
    stop: &Arc<AtomicBool>,
) {
    match event {
        PortalEvent::Activated(activation) if activation.shortcut_id() == CLIPBOARD => {
            let stop = Arc::clone(stop);
            let _ = main.upgrade_in_event_loop(move |ui| {
                if !stop.load(Ordering::Acquire) {
                    ui.invoke_open_clipboard(true);
                }
            });
        }
        PortalEvent::Activated(activation) if activation.shortcut_id() == LAUNCHER => {
            let stop = Arc::clone(stop);
            let _ = launcher.upgrade_in_event_loop(move |ui| {
                if !stop.load(Ordering::Acquire) {
                    runtime::toggle_launcher(&ui);
                }
            });
        }
        PortalEvent::ShortcutsChanged(changes) => {
            PortalBindings::read(changes.shortcuts()).publish(main, launcher, stop);
        }
        PortalEvent::Activated(_) => {}
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
impl PortalEvent {
    fn belongs_to(&self, handle: &str) -> bool {
        match self {
            Self::Activated(event) => event.session_handle().as_str() == handle,
            Self::ShortcutsChanged(event) => event.session_handle().as_str() == handle,
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
#[derive(Default)]
struct PortalBindings {
    launcher: Option<String>,
    clipboard: String,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl PortalBindings {
    fn read(shortcuts: &[ashpd::desktop::global_shortcuts::Shortcut]) -> Self {
        Self::from_descriptions(
            shortcuts
                .iter()
                .map(|item| (item.id(), item.trigger_description())),
        )
    }

    fn from_descriptions<'a>(items: impl IntoIterator<Item = (&'a str, &'a str)>) -> Self {
        let mut bindings = Self::default();
        for (id, description) in items {
            let label = description.trim();
            match id {
                LAUNCHER if !label.is_empty() => bindings.launcher = Some(label.to_owned()),
                CLIPBOARD => label.clone_into(&mut bindings.clipboard),
                _ => {}
            }
        }
        bindings
    }

    fn publish(
        self,
        main: &slint::Weak<MainWindow>,
        launcher: &slint::Weak<LauncherWindow>,
        stop: &Arc<AtomicBool>,
    ) {
        let main = main.clone();
        let launcher = launcher.clone();
        let stop = Arc::clone(stop);
        let _ = slint::invoke_from_event_loop(move || {
            if stop.load(Ordering::Acquire) {
                return;
            }
            if let Some(main) = main.upgrade() {
                main.set_clipboard_shortcut_error(self.clipboard.is_empty());
                if !self.clipboard.is_empty() {
                    main.set_clipboard_shortcut(self.clipboard.into());
                }
                main.set_hotkey_error(self.launcher.is_none());
                let messages = main.global::<I18n>();
                if let Some(description) = &self.launcher {
                    main.set_hotkey_display(description.as_str().into());
                    main.set_hotkey_status(messages.invoke_hotkey_ready());
                } else {
                    main.set_hotkey_status(messages.invoke_hotkey_unavailable());
                }
            }
            if let Some(launcher) = launcher.upgrade() {
                let messages = launcher.global::<I18n>();
                if let Some(description) = self.launcher {
                    launcher.invoke_present_status(
                        messages.invoke_hotkey_ready_launcher(description.into()),
                        false,
                    );
                } else {
                    launcher.invoke_present_status(messages.invoke_hotkey_portal_status(), true);
                }
            }
        });
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    use super::{CLIPBOARD, HotKey, LAUNCHER, PortalBindings, Registration, change_bindings};
    use crate::i18n::{HotkeyPreference, ShortcutPreferences};

    #[test]
    fn unavailable_launcher_does_not_block_changing_the_clipboard_shortcut() {
        let previous = ShortcutPreferences::default();
        let next = ShortcutPreferences {
            clipboard: HotkeyPreference::ControlSpace,
            ..previous
        };
        let mode = Registration::replacement(previous, next, [false, true]);
        let busy: HotKey = previous.launcher.native_accelerator().parse().unwrap();
        let old: HotKey = previous.clipboard.native_accelerator().parse().unwrap();
        let new: HotKey = next.clipboard.native_accelerator().parse().unwrap();
        let mut released = Vec::new();
        let keys = change_bindings(
            [None, Some(old)],
            [busy, new],
            mode,
            |key| {
                anyhow::ensure!(key != busy, "launcher key is busy");
                Ok(())
            },
            |key| {
                released.push(key);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(keys, [None, Some(new)]);
        assert_eq!(released, [old]);
        assert_eq!(
            Registration::replacement(previous, next, [false, false]).required(),
            [false, true]
        );
    }

    #[test]
    fn swapping_shortcuts_does_not_reregister_active_keys() {
        let first: HotKey = "Alt+Space".parse().unwrap();
        let second: HotKey = "Control+Space".parse().unwrap();
        let keys = change_bindings(
            [Some(first), Some(second)],
            [second, first],
            Registration::Rebind {
                launcher: true,
                clipboard: true,
            },
            |_| panic!("both shortcuts already registered"),
            |_| panic!("both shortcuts still in use"),
        )
        .unwrap();
        assert_eq!(keys, [Some(second), Some(first)]);
    }

    #[test]
    fn rejected_clipboard_change_undoes_only_new_registrations() {
        let first: HotKey = "Alt+Space".parse().unwrap();
        let second: HotKey = "Control+Space".parse().unwrap();
        let next: HotKey = "Alt+KeyK".parse().unwrap();
        let busy: HotKey = "Alt+KeyJ".parse().unwrap();
        let mut released = Vec::new();
        let result = change_bindings(
            [Some(first), Some(second)],
            [next, busy],
            Registration::Rebind {
                launcher: true,
                clipboard: true,
            },
            |key| {
                anyhow::ensure!(key != busy, "key is busy");
                Ok(())
            },
            |key| {
                released.push(key);
                Ok(())
            },
        );
        assert!(result.is_err());
        assert_eq!(released, [next]);
    }

    #[test]
    fn portal_reports_only_assigned_keys_by_id() {
        let bindings = PortalBindings::from_descriptions([
            (CLIPBOARD, " Super+Shift+V "),
            ("ignored", "Alt+I"),
            (LAUNCHER, "Alt+Space"),
        ]);
        assert_eq!(bindings.launcher.as_deref(), Some("Alt+Space"));
        assert_eq!(bindings.clipboard, "Super+Shift+V");

        let partial = PortalBindings::from_descriptions([(LAUNCHER, " "), (CLIPBOARD, "Alt+C")]);
        assert!(partial.launcher.is_none());
        assert_eq!(partial.clipboard, "Alt+C");

        let legacy = PortalBindings::from_descriptions([(LAUNCHER, "Alt+Space")]);
        assert_eq!(legacy.clipboard, "");
    }
}
