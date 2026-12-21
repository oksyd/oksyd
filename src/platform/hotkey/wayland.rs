use crate::{
    i18n::{HotkeyPreference, NativeText, Preferences, ShortcutPreferences, native_text},
    ui::{I18n, LauncherWindow, MainWindow, ShortcutTarget, runtime},
};
use anyhow::{Context, Result};
use ashpd::desktop::global_shortcuts::NewShortcut;
use async_channel::Receiver;
use slint::ComponentHandle;
use std::{
    cell::Cell,
    rc::Rc,
    sync::{Arc, Mutex},
};
mod gnome;
mod session;
mod trigger;

const LAUNCHER: &str = "toggle";
const CLIPBOARD: &str = "clipboard";

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct Actions {
    launcher: bool,
    clipboard: bool,
}

impl Actions {
    fn with(mut self, target: ShortcutTarget) -> Self {
        match target {
            ShortcutTarget::Launcher => self.launcher = true,
            ShortcutTarget::Clipboard => self.clipboard = true,
        }
        self
    }

    fn union(self, other: Self) -> Self {
        Self {
            launcher: self.launcher || other.launcher,
            clipboard: self.clipboard || other.clipboard,
        }
    }

    fn shortcuts(self, hints: ShortcutPreferences) -> Vec<NewShortcut> {
        let mut shortcuts = Vec::with_capacity(2);
        if self.launcher {
            shortcuts.push(
                NewShortcut::new(LAUNCHER, native_text(NativeText::ShowOksyd))
                    .preferred_trigger(Some(hints.launcher.portal_trigger().as_str())),
            );
        }
        if self.clipboard {
            shortcuts.push(
                NewShortcut::new(CLIPBOARD, native_text(NativeText::OpenClipboard))
                    .preferred_trigger(Some(hints.clipboard.portal_trigger().as_str())),
            );
        }
        shortcuts
    }
}

#[derive(Clone, Copy)]
struct Authorization {
    target: ShortcutTarget,
    suggestion: HotkeyPreference,
}

enum Command {
    Authorize(Authorization),
    Configure,
}

struct Worker {
    main: slint::Weak<MainWindow>,
    launcher: slint::Weak<LauncherWindow>,
    preferences: Arc<Mutex<Preferences>>,
    gnome: bool,
    commands: Receiver<Command>,
}

impl Worker {
    fn activate(&self, id: &str) {
        match id {
            LAUNCHER => {
                let _ = self
                    .launcher
                    .upgrade_in_event_loop(|launcher| runtime::toggle_launcher(&launcher));
            }
            CLIPBOARD => {
                let _ = self
                    .main
                    .upgrade_in_event_loop(|main| main.invoke_open_clipboard(true));
            }
            _ => {}
        }
    }

    fn publish(&self, bindings: PortalBindings, failed: Actions) {
        let preferences = Arc::clone(&self.preferences);
        let launcher = self.launcher.clone();
        let _ = self.main.upgrade_in_event_loop(move |main| {
            if let Err(error) = bindings.sync_preferences(
                &mut preferences
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner),
            ) {
                crate::diagnostics::error("shortcut preference sync", &format!("{error:#}"));
            }
            let label = bindings.launcher.map_or_default(|key| key.label);
            let changed = main.get_hotkey_display().as_str() != label
                || main.get_hotkey_error() != failed.launcher;
            main.set_launcher_managed(bindings.managed.launcher);
            main.set_clipboard_managed(bindings.managed.clipboard);
            main.set_hotkey_display(label.as_str().into());
            main.set_clipboard_shortcut(bindings.clipboard.map_or_default(|key| key.label).into());
            main.set_hotkey_error(failed.launcher);
            main.set_clipboard_shortcut_error(failed.clipboard);
            let messages = main.global::<I18n>();
            main.set_hotkey_status(if failed.launcher {
                messages.invoke_hotkey_unavailable()
            } else if label.is_empty() {
                "".into()
            } else {
                messages.invoke_hotkey_ready()
            });
            main.set_shortcuts_pending(false);
            if changed && let Some(window) = launcher.upgrade() {
                let messages = window.global::<I18n>();
                if failed.launcher {
                    window.invoke_present_status(messages.invoke_hotkey_portal_status(), true);
                } else if !label.is_empty() {
                    window.invoke_present_status(
                        messages.invoke_hotkey_ready_launcher(label.into()),
                        false,
                    );
                }
            }
        });
    }
}

pub(super) fn install(
    main: &MainWindow,
    launcher: &LauncherWindow,
    hints: ShortcutPreferences,
    preferences: Arc<Mutex<Preferences>>,
) -> Result<()> {
    let (sender, commands) = async_channel::bounded(1);
    let gnome = gnome::is_gnome(&std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default());
    let worker = Worker {
        main: main.as_weak(),
        launcher: launcher.as_weak(),
        preferences,
        gnome,
        commands,
    };
    main.set_system_shortcuts(true);
    main.set_hotkey_display("".into());
    main.set_clipboard_shortcut("".into());
    main.set_launcher_suggestion(hints.launcher.display_name().into());
    main.set_clipboard_suggestion(hints.clipboard.display_name().into());

    // Suggestions belong to this window. Only portal reports can update the
    // persisted preferences or the global shortcut hints in the workspace.
    let draft = Rc::new(Cell::new(hints));
    let editing = Rc::clone(&draft);
    let weak = main.as_weak();
    main.on_set_hotkey(move |target, text, ctrl, alt, shift, logo| {
        let Some(main) = weak.upgrade() else { return };
        if !can_request(&main, target) {
            return;
        }
        let Some(key) = HotkeyPreference::from_ui_event(&text, [ctrl, alt, shift, logo]) else {
            main.invoke_present_status(main.global::<I18n>().invoke_shortcut_invalid(), true);
            return;
        };
        if conflicts(&main, target, key) {
            return;
        }
        let mut next = editing.get();
        match target {
            ShortcutTarget::Launcher => {
                next.launcher = key;
                main.set_launcher_suggestion(key.display_name().into());
            }
            ShortcutTarget::Clipboard => {
                next.clipboard = key;
                main.set_clipboard_suggestion(key.display_name().into());
            }
        }
        editing.set(next);
    });

    let weak = main.as_weak();
    let authorize = sender.clone();
    main.on_authorize_shortcut(move |target| {
        let Some(main) = weak.upgrade() else { return };
        if !can_request(&main, target) {
            return;
        }
        let suggestion = match target {
            ShortcutTarget::Launcher => draft.get().launcher,
            ShortcutTarget::Clipboard => draft.get().clipboard,
        };
        if conflicts(&main, target, suggestion) {
            return;
        }
        let command = Command::Authorize(Authorization { target, suggestion });
        if let Err(error) = authorize.try_send(command) {
            configuration_failed(&weak, &error);
        } else {
            main.set_shortcuts_pending(true);
        }
    });
    let weak = main.as_weak();
    main.on_configure_shortcuts(move || {
        if gnome {
            gnome::open_settings(weak.clone());
        } else if let Err(error) = sender.try_send(Command::Configure) {
            configuration_failed(&weak, &error);
        }
    });
    std::thread::Builder::new()
        .name("oksyd-shortcuts".into())
        .spawn(move || async_io::block_on(worker.run()))
        .context("failed to start the global shortcut service")?;
    main.set_shortcuts_pending(true);
    Ok(())
}

fn can_request(main: &MainWindow, target: ShortcutTarget) -> bool {
    !main.get_shortcuts_pending()
        && match target {
            ShortcutTarget::Launcher => !main.get_launcher_managed(),
            ShortcutTarget::Clipboard => {
                !main.get_clipboard_managed() && main.get_clipboard_history_enabled()
            }
        }
}

fn conflicts(main: &MainWindow, target: ShortcutTarget, suggestion: HotkeyPreference) -> bool {
    let other = match target {
        ShortcutTarget::Launcher => main.get_clipboard_shortcut(),
        ShortcutTarget::Clipboard => main.get_hotkey_display(),
    };
    if trigger::parse(&other) == Some(suggestion) {
        main.invoke_present_status(main.global::<I18n>().invoke_shortcut_conflict(), true);
        return true;
    }
    false
}

fn configuration_failed(main: &slint::Weak<MainWindow>, error: &dyn std::fmt::Display) {
    crate::diagnostics::error("shortcut settings", &format!("{error:#}"));
    let _ = main.upgrade_in_event_loop(|main| {
        main.invoke_present_status(
            main.global::<I18n>().invoke_shortcut_settings_failed(),
            true,
        );
    });
}

enum PortalEvent {
    Activated(ashpd::desktop::global_shortcuts::Activated),
    ShortcutsChanged(ashpd::desktop::global_shortcuts::ShortcutsChanged),
}

impl PortalEvent {
    fn belongs_to(&self, handle: &str) -> bool {
        match self {
            Self::Activated(event) => event.session_handle().as_str() == handle,
            Self::ShortcutsChanged(event) => event.session_handle().as_str() == handle,
        }
    }
}

#[derive(Default)]
struct PortalBindings {
    managed: Actions,
    launcher: Option<PortalShortcut>,
    clipboard: Option<PortalShortcut>,
}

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
            match id {
                LAUNCHER => {
                    bindings.managed.launcher = true;
                    bindings.launcher = PortalShortcut::new(description);
                }
                CLIPBOARD => {
                    bindings.managed.clipboard = true;
                    bindings.clipboard = PortalShortcut::new(description);
                }
                _ => {}
            }
        }
        bindings
    }

    fn sync_preferences(&self, preferences: &mut Preferences) -> Result<()> {
        let current = preferences.shortcuts();
        let next = ShortcutPreferences {
            launcher: self
                .launcher
                .as_ref()
                .and_then(|key| key.binding)
                .unwrap_or(current.launcher),
            clipboard: self
                .clipboard
                .as_ref()
                .and_then(|key| key.binding)
                .unwrap_or(current.clipboard),
        };
        // Unknown or multiple triggers are display-only. Never overwrite a
        // valid pair of startup hints with an ambiguous partial update.
        if next != current && next.validate().is_ok() {
            preferences.save_shortcuts(next)?;
        }
        Ok(())
    }
}

#[derive(Debug)]
struct PortalShortcut {
    label: String,
    binding: Option<crate::i18n::HotkeyPreference>,
}

impl PortalShortcut {
    fn new(description: &str) -> Option<Self> {
        let label = description.trim();
        if label.is_empty() {
            return None;
        }
        let binding = trigger::parse(label);
        Some(Self {
            label: binding.map_or_else(
                || label.to_owned(),
                crate::i18n::HotkeyPreference::display_name,
            ),
            binding,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn portal_reports_only_assigned_keys_by_id() {
        let bindings = PortalBindings::from_descriptions([
            (CLIPBOARD, " Super+Shift+V "),
            ("ignored", "Alt+I"),
            (LAUNCHER, "Alt+Space"),
        ]);
        assert_eq!(bindings.launcher.unwrap().label, "Alt + Space");
        assert_eq!(bindings.clipboard.unwrap().label, "Super + Shift + V");

        let partial = PortalBindings::from_descriptions([(LAUNCHER, " "), (CLIPBOARD, "Alt+C")]);
        assert!(partial.launcher.is_none());
        assert_eq!(partial.clipboard.unwrap().label, "Alt + C");

        let legacy = PortalBindings::from_descriptions([(LAUNCHER, "Alt+Space")]);
        assert!(legacy.clipboard.is_none());
    }

    #[test]
    fn only_the_desktops_confirmed_binding_replaces_the_saved_hint() {
        let dir = tempfile::tempdir().unwrap();
        let mut prefs = crate::i18n::Preferences::test_defaults(dir.path().join("prefs.json"));
        let requested = ShortcutPreferences {
            clipboard: HotkeyPreference::from_ui_event("v", [false, false, false, true]).unwrap(),
            ..ShortcutPreferences::default()
        };
        prefs.save_shortcuts(requested).unwrap();
        let old = PortalBindings::from_descriptions([
            (LAUNCHER, "Press <Alt>space"),
            (CLIPBOARD, "Press <Shift><Super>v"),
        ]);
        old.sync_preferences(&mut prefs).unwrap();
        assert_eq!(prefs.shortcuts(), ShortcutPreferences::default());
        let changed = PortalBindings::from_descriptions([(CLIPBOARD, "Press <Super>v")]);
        changed.sync_preferences(&mut prefs).unwrap();
        assert_eq!(prefs.shortcuts(), requested);
        assert_eq!(changed.clipboard.unwrap().label, "Super + V");

        for label in ["", "Alt+Space", "Press <Super>v or <Alt>k"] {
            let other = PortalBindings::from_descriptions([(CLIPBOARD, label)]);
            other.sync_preferences(&mut prefs).unwrap();
            assert_eq!(prefs.shortcuts(), requested);
        }
    }
}
