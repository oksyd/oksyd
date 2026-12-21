use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use slint::{ComponentHandle, Timer, TimerMode};

use crate::{
    i18n::{Preferences, ShortcutPreferences},
    ui::{I18n, LauncherWindow, MainWindow, runtime},
};

#[cfg(all(unix, not(target_os = "macos")))]
mod wayland;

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
        preferences: &Arc<Mutex<Preferences>>,
    ) -> Result<Self> {
        let preference = preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .shortcuts();
        preference.validate()?;
        #[cfg(all(unix, not(target_os = "macos")))]
        if std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland")) {
            wayland::install(main, launcher, preference, Arc::clone(preferences))?;
            return Ok(Self::default());
        }
        main.set_hotkey_display(preference.launcher.display_name().into());
        main.set_clipboard_shortcut(preference.clipboard.display_name().into());
        Self::register_native(main, launcher, preference, Registration::Startup)
    }

    fn register_native(
        main: &MainWindow,
        launcher: &LauncherWindow,
        preference: ShortcutPreferences,
        mode: Registration,
    ) -> Result<Self> {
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
        anyhow::ensure!(
            !main.get_system_shortcuts(),
            "the desktop manages global shortcuts"
        );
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
        *self = Self::register_native(main, launcher, preference, mode)?;
        Ok(())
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

#[cfg(all(test, unix, not(target_os = "macos")))]
mod tests {
    use super::{HotKey, Registration, change_bindings};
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
}
