use std::{
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use slint::{ComponentHandle, Timer, TimerMode};

use crate::{
    i18n::{HotkeyPreference, Preferences, ShortcutPreferences},
    ui::{I18n, LauncherWindow, MainWindow, runtime},
};

#[cfg(all(unix, not(target_os = "macos")))]
mod wayland;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Registration {
    // At startup a partial binding still provides a useful global action.
    Startup,
    // Missing, unchanged bindings must not block repairs to other actions.
    Rebind([bool; 3]),
}

impl Registration {
    fn replacement(
        previous: ShortcutPreferences,
        next: ShortcutPreferences,
        active: [bool; 3],
    ) -> Self {
        let previous = previous.bindings();
        let next = next.bindings();
        Self::Rebind(std::array::from_fn(|i| active[i] || previous[i] != next[i]))
    }

    fn required(self) -> [bool; 3] {
        match self {
            Self::Startup => [false; 3],
            Self::Rebind(required) => required,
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
        main.set_screenshot_shortcut_supported(SCREENSHOT_SUPPORTED);
        let preference = platform_shortcuts(preference);
        preference.validate()?;
        #[cfg(all(unix, not(target_os = "macos")))]
        if std::env::var("XDG_SESSION_TYPE").is_ok_and(|s| s.eq_ignore_ascii_case("wayland")) {
            wayland::install(main, launcher, preference, Arc::clone(preferences))?;
            return Ok(Self::default());
        }
        display_shortcuts(main, preference);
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

    /// Replaces the global shortcuts as one transaction.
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
        let preference = platform_shortcuts(preference);
        preference.validate()?;
        let mode = Registration::replacement(
            self.preferences,
            preference,
            [
                !main.get_hotkey_error(),
                !main.get_clipboard_shortcut_error(),
                self.preferences.screenshot.is_some() && !main.get_screenshot_shortcut_error(),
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

const SCREENSHOT_SUPPORTED: bool = cfg!(all(unix, not(target_os = "macos")));

fn platform_shortcuts(mut shortcuts: ShortcutPreferences) -> ShortcutPreferences {
    if !SCREENSHOT_SUPPORTED {
        shortcuts.screenshot = None;
    }
    shortcuts
}

fn display_shortcuts(main: &MainWindow, shortcuts: ShortcutPreferences) {
    main.set_hotkey_display(shortcuts.launcher.display_name().into());
    main.set_clipboard_shortcut(shortcuts.clipboard.display_name().into());
    main.set_screenshot_shortcut(
        shortcuts
            .screenshot
            .map_or_default(HotkeyPreference::display_name)
            .into(),
    );
}

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
use global_hotkey::hotkey::HotKey;

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
struct NativeHotkey {
    manager: global_hotkey::GlobalHotKeyManager,
    keys: std::rc::Rc<std::cell::Cell<[Option<HotKey>; 3]>>,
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
                    let [launcher, clipboard, screenshot] = keys.get();
                    if launcher.is_some_and(|key| key.id() == event.id) {
                        runtime::toggle_launcher_from_weak(&weak);
                    } else if let Some(main) = weak_main.upgrade() {
                        if clipboard.is_some_and(|key| key.id() == event.id) {
                            main.invoke_open_clipboard(true);
                        } else if screenshot.is_some_and(|key| key.id() == event.id) {
                            main.invoke_capture_area_shortcut();
                        }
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
        let [launcher, clipboard, screenshot] = shortcuts.bindings().map(|binding| {
            binding
                .map(|key| key.native_accelerator().parse::<HotKey>())
                .transpose()
        });
        let installed = change_bindings(
            self.keys.get(),
            [launcher?, clipboard?, screenshot?],
            mode,
            |key| Ok(self.manager.register(key)?),
            |key| Ok(self.manager.unregister(key)?),
        )?;
        self.keys.set(installed);
        let [launcher, clipboard, screenshot] = installed;
        display_shortcuts(main, shortcuts);
        main.set_hotkey_error(launcher.is_none());
        let messages = main.global::<I18n>();
        main.set_hotkey_status(if launcher.is_some() {
            messages.invoke_hotkey_ready()
        } else {
            messages.invoke_hotkey_unavailable()
        });
        main.set_clipboard_shortcut_error(clipboard.is_none());
        main.set_screenshot_shortcut_error(shortcuts.screenshot.is_some() && screenshot.is_none());
        Ok(())
    }
}

// Register only new keys, then retire obsolete ones. Swapping actions
// needs no OS calls: the event dispatcher just gets the new routing table.
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
fn change_bindings(
    previous: [Option<HotKey>; 3],
    desired: [Option<HotKey>; 3],
    mode: Registration,
    mut register: impl FnMut(HotKey) -> Result<()>,
    mut unregister: impl FnMut(HotKey) -> Result<()>,
) -> Result<[Option<HotKey>; 3]> {
    let mut next = desired;
    let mut added = Vec::new();
    let mut removed = Vec::new();
    let attempt = (|| -> Result<()> {
        for (slot, required) in next.iter_mut().zip(mode.required()) {
            let Some(key) = *slot else { continue };
            if previous.contains(&Some(key)) {
                continue;
            }
            match register(key) {
                Ok(()) => added.push(key),
                Err(error) if !required => {
                    crate::diagnostics::error("global shortcut", &error.to_string());
                    *slot = None;
                }
                Err(error) => return Err(error),
            }
        }
        for key in previous.into_iter().flatten() {
            if !desired.contains(&Some(key)) {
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
        let mode = Registration::replacement(previous, next, [false, true, true]);
        let busy: HotKey = previous.launcher.native_accelerator().parse().unwrap();
        let old: HotKey = previous.clipboard.native_accelerator().parse().unwrap();
        let new: HotKey = next.clipboard.native_accelerator().parse().unwrap();
        let screenshot = HotkeyPreference::SCREENSHOT
            .native_accelerator()
            .parse()
            .unwrap();
        let mut released = Vec::new();
        let keys = change_bindings(
            [None, Some(old), Some(screenshot)],
            [Some(busy), Some(new), Some(screenshot)],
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
        assert_eq!(keys, [None, Some(new), Some(screenshot)]);
        assert_eq!(released, [old]);
        assert_eq!(
            Registration::replacement(previous, next, [false; 3]).required(),
            [false, true, false]
        );
    }

    #[test]
    fn swapping_shortcuts_does_not_reregister_active_keys() {
        let first: HotKey = "Alt+Space".parse().unwrap();
        let second: HotKey = "Control+Space".parse().unwrap();
        let third: HotKey = "Alt+KeyS".parse().unwrap();
        let keys = change_bindings(
            [Some(first), Some(second), Some(third)],
            [Some(second), Some(third), Some(first)],
            Registration::Rebind([true; 3]),
            |_| panic!("all shortcuts already registered"),
            |_| panic!("all shortcuts still in use"),
        )
        .unwrap();
        assert_eq!(keys, [Some(second), Some(third), Some(first)]);
    }

    #[test]
    fn rejected_screenshot_change_undoes_only_new_registrations() {
        let first: HotKey = "Alt+Space".parse().unwrap();
        let second: HotKey = "Control+Space".parse().unwrap();
        let next: HotKey = "Alt+KeyK".parse().unwrap();
        let busy: HotKey = "Alt+KeyJ".parse().unwrap();
        let mut released = Vec::new();
        let result = change_bindings(
            [Some(first), Some(second), None],
            [Some(next), Some(second), Some(busy)],
            Registration::Rebind([true; 3]),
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
    fn busy_screenshot_at_startup_leaves_existing_actions_usable() {
        let launcher = "Alt+Space".parse().unwrap();
        let clipboard = "Control+Space".parse().unwrap();
        let screenshot = HotkeyPreference::SCREENSHOT
            .native_accelerator()
            .parse()
            .unwrap();
        let active = change_bindings(
            [None; 3],
            [Some(launcher), Some(clipboard), Some(screenshot)],
            Registration::Startup,
            |key| {
                anyhow::ensure!(key != screenshot, "screenshot key is busy");
                Ok(())
            },
            |_| panic!("no shortcuts should be released at startup"),
        )
        .unwrap();
        assert_eq!(active, [Some(launcher), Some(clipboard), None]);
    }

    #[test]
    fn disabling_screenshot_only_releases_its_key() {
        let launcher = "Alt+Space".parse().unwrap();
        let clipboard = "Control+Space".parse().unwrap();
        let screenshot = HotkeyPreference::SCREENSHOT
            .native_accelerator()
            .parse()
            .unwrap();
        let mut released = Vec::new();
        let active = change_bindings(
            [Some(launcher), Some(clipboard), Some(screenshot)],
            [Some(launcher), Some(clipboard), None],
            Registration::Rebind([true; 3]),
            |_| panic!("remaining shortcuts already registered"),
            |key| {
                released.push(key);
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(released, [screenshot]);
        assert_eq!(active, [Some(launcher), Some(clipboard), None]);
    }
}
