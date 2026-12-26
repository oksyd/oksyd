use std::{
    env,
    sync::atomic::{AtomicU8, Ordering},
};

use anyhow::{Result, anyhow};
use serde::{Deserialize, Serialize};

mod native;
mod preferences;
mod webauthn;

pub use native::{NativeText, native_text};
pub(crate) use preferences::{
    ClipboardClear, ClipboardPause, ClipboardPolicy, ClipboardPrivacy, PortablePreferences,
};
pub use preferences::{
    ClipboardClearPreference, HotkeyPreference, Preferences, ShortcutPreferences, ThemePreference,
};
pub use webauthn::ActiveWebAuthnMessages;

const LANGUAGE_ENGLISH: u8 = 1;
const LANGUAGE_SIMPLIFIED_CHINESE: u8 = 2;
const LANGUAGE_GERMAN: u8 = 3;

static ACTIVE_LANGUAGE: AtomicU8 = AtomicU8::new(LANGUAGE_ENGLISH);

/// User-selected language behavior persisted in the application preferences.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum LanguagePreference {
    #[default]
    System,
    English,
    SimplifiedChinese,
    German,
}

impl LanguagePreference {
    #[must_use]
    pub const fn from_ui_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::System),
            1 => Some(Self::English),
            2 => Some(Self::SimplifiedChinese),
            3 => Some(Self::German),
            _ => None,
        }
    }

    #[must_use]
    pub const fn ui_index(self) -> i32 {
        match self {
            Self::System => 0,
            Self::English => 1,
            Self::SimplifiedChinese => 2,
            Self::German => 3,
        }
    }

    #[must_use]
    pub fn resolved(self) -> UiLanguage {
        match self {
            Self::System => system_language(),
            Self::English => UiLanguage::English,
            Self::SimplifiedChinese => UiLanguage::SimplifiedChinese,
            Self::German => UiLanguage::German,
        }
    }
}

/// Languages shipped in the executable.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum UiLanguage {
    English,
    SimplifiedChinese,
    German,
}

impl UiLanguage {
    const fn slint_locale(self) -> &'static str {
        match self {
            // Slint uses the source strings for an empty locale.
            Self::English => "",
            Self::SimplifiedChinese => "zh_CN",
            Self::German => "de_DE",
        }
    }

    const fn code(self) -> u8 {
        match self {
            Self::English => LANGUAGE_ENGLISH,
            Self::SimplifiedChinese => LANGUAGE_SIMPLIFIED_CHINESE,
            Self::German => LANGUAGE_GERMAN,
        }
    }
}

/// Selects the Slint translation bundle for this process.
///
/// This must be called after creating the first Slint component.
///
/// # Errors
///
/// Returns an error if the compiled UI does not contain the requested bundle.
pub fn activate(preference: LanguagePreference) -> Result<()> {
    let language = preference.resolved();
    slint::select_bundled_translation(language.slint_locale())
        .map_err(|error| anyhow!("failed to select UI language: {error}"))?;
    ACTIVE_LANGUAGE.store(language.code(), Ordering::Release);
    Ok(())
}

/// Records a resolved language for non-Slint surfaces without selecting a
/// Slint bundle.
pub fn record_resolved_language(preference: LanguagePreference) {
    ACTIVE_LANGUAGE.store(preference.resolved().code(), Ordering::Release);
}

#[must_use]
pub fn active_language() -> UiLanguage {
    match ACTIVE_LANGUAGE.load(Ordering::Acquire) {
        LANGUAGE_SIMPLIFIED_CHINESE => UiLanguage::SimplifiedChinese,
        LANGUAGE_GERMAN => UiLanguage::German,
        _ => UiLanguage::English,
    }
}

fn system_language() -> UiLanguage {
    let values = ["LANGUAGE", "LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .filter_map(env::var_os)
        .map(|value| value.to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    resolve_locale_values(values.iter().map(String::as_str))
}

fn resolve_locale_values<'a>(values: impl IntoIterator<Item = &'a str>) -> UiLanguage {
    for value in values {
        for locale in value.split(':') {
            let normalized = locale
                .split(['.', '@'])
                .next()
                .unwrap_or(locale)
                .replace('-', "_")
                .to_ascii_lowercase();
            if normalized == "zh"
                || normalized.starts_with("zh_cn")
                || normalized.starts_with("zh_sg")
                || normalized.starts_with("zh_hans")
            {
                return UiLanguage::SimplifiedChinese;
            }
            if normalized.starts_with("en") || matches!(normalized.as_str(), "c" | "posix") {
                return UiLanguage::English;
            }
            if normalized == "de" || normalized.starts_with("de_") {
                return UiLanguage::German;
            }
        }
    }
    UiLanguage::English
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::path::PathBuf;

    use super::{
        ClipboardClearPreference, ClipboardPause, ClipboardPolicy, ClipboardPrivacy,
        HotkeyPreference, LanguagePreference, Preferences, ThemePreference, UiLanguage,
        resolve_locale_values,
    };

    #[test]
    fn language_indices_are_stable() {
        for (index, expected) in [
            (0, LanguagePreference::System),
            (1, LanguagePreference::English),
            (2, LanguagePreference::SimplifiedChinese),
            (3, LanguagePreference::German),
        ] {
            assert_eq!(LanguagePreference::from_ui_index(index), Some(expected));
            assert_eq!(expected.ui_index(), index);
        }
        assert_eq!(LanguagePreference::from_ui_index(4), None);
    }

    #[test]
    fn preferences_round_trip_atomically() {
        let path = std::env::temp_dir().join(format!(
            "oksyd-i18n-preferences-{}.json",
            uuid::Uuid::new_v4()
        ));
        let mut preferences = Preferences::load_from(PathBuf::from(&path)).unwrap();
        assert_eq!(preferences.language(), LanguagePreference::System);
        preferences
            .save_language(LanguagePreference::German)
            .unwrap();
        preferences.save_theme(ThemePreference::Dark).unwrap();
        preferences
            .save_hotkey(HotkeyPreference::ControlSpace)
            .unwrap();
        preferences
            .save_shell(Some(PathBuf::from("/bin/bash")), 60)
            .unwrap();
        preferences
            .save_clipboard_clear(ClipboardClearPreference::Never)
            .unwrap();
        preferences.save_clipboard_history(true).unwrap();
        let file_root = std::env::temp_dir();
        preferences
            .save_file_search(true, vec![file_root.clone()])
            .unwrap();
        preferences.save_usage_ranking(false).unwrap();
        preferences.save_update_checks(false).unwrap();
        let loaded = Preferences::load_from(path.clone()).unwrap();
        assert_eq!(loaded.language(), LanguagePreference::German);
        assert_eq!(loaded.theme(), ThemePreference::Dark);
        assert_eq!(loaded.hotkey(), HotkeyPreference::ControlSpace);
        assert_eq!(
            loaded.shell_executable(),
            Some(std::path::Path::new("/bin/bash"))
        );
        assert_eq!(loaded.shell_timeout_seconds(), 60);
        assert_eq!(loaded.clipboard_clear(), ClipboardClearPreference::Never);
        assert!(loaded.clipboard_history());
        assert!(loaded.file_search_enabled());
        assert_eq!(loaded.file_search_roots(), [file_root]);
        assert!(!loaded.usage_ranking());
        assert!(!loaded.update_checks());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn clipboard_policy_options_use_stable_indices_and_bounded_values() {
        let policy = ClipboardPolicy::default();
        assert!(!policy.persistent);
        assert!(!policy.pinned_only);
        assert!(policy.record_images);
        assert!(!policy.images_in_memory);
        assert!(policy.protect_remote);
        assert_eq!(policy.retention_seconds(), 7 * 86_400);
        assert_eq!(policy.max_items(), 40);
        for (index, days) in [(0, 1), (1, 7), (2, 30), (3, 90)] {
            let selected = policy.with_retention(index).unwrap();
            assert_eq!(selected.retention_seconds(), days * 86_400);
            assert_eq!(selected.retention_index(), index);
        }
        let hour = policy.with_retention(4).unwrap();
        assert_eq!(hour.retention_seconds(), 3_600);
        assert_eq!(hour.retention_index(), 4);
        for (index, limit) in [(0, 20), (1, 40), (2, 100)] {
            let selected = policy.with_limit(index).unwrap();
            assert_eq!(selected.max_items(), limit);
            assert_eq!(selected.limit_index(), index);
        }
        assert_eq!(policy.with_retention(-1), None);
        assert_eq!(policy.with_retention(5), None);
        assert_eq!(policy.with_limit(-1), None);
        assert_eq!(policy.with_limit(3), None);
    }

    #[test]
    fn clipboard_privacy_is_local_and_keeps_absolute_deadlines_across_restarts() {
        use std::time::{Duration, SystemTime};

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        std::fs::write(&path, br#"{"version":8,"language":"system"}"#).unwrap();
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        assert_eq!(prefs.clipboard_privacy(), ClipboardPrivacy::default());
        let before = prefs.portable();
        let deadline = SystemTime::now() + Duration::from_mins(12);
        for pause in [ClipboardPause::Until(deadline), ClipboardPause::Manual] {
            let choices = ClipboardPrivacy {
                mode: true,
                hidden: true,
                pause,
            };
            prefs.save_clipboard_privacy(choices).unwrap();
            assert!(
                serde_json::to_value(prefs.portable())
                    .unwrap()
                    .get("clipboard_privacy")
                    .is_none()
            );
            prefs.replace_portable(before.clone()).unwrap();
            prefs = Preferences::load_from(path.clone()).unwrap();
            assert_eq!(prefs.clipboard_privacy(), choices);
        }
    }

    #[test]
    fn a_failed_privacy_write_keeps_the_stronger_choice_in_memory() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        std::fs::create_dir(&path).unwrap();
        let mut prefs = Preferences::test_defaults(path.clone());
        let choices = ClipboardPrivacy {
            mode: true,
            hidden: true,
            pause: ClipboardPause::Manual,
        };
        assert!(prefs.save_clipboard_privacy(choices).is_err());
        assert!(
            prefs
                .save_clipboard_privacy(ClipboardPrivacy::default())
                .is_err()
        );
        assert_eq!(prefs.clipboard_privacy(), choices);
        std::fs::remove_dir(&path).unwrap();
        prefs.save_clipboard_history(true).unwrap();
        assert_eq!(
            Preferences::load_from(path).unwrap().clipboard_privacy(),
            choices
        );
    }

    #[test]
    fn clipboard_storage_requires_local_consent_even_after_import() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        let history_off = prefs.portable();
        let mut policy = prefs
            .clipboard_policy()
            .with_retention(2)
            .unwrap()
            .with_limit(2)
            .unwrap();
        policy.persistent = true;
        policy.pinned_only = true;
        policy.record_images = false;
        policy.images_in_memory = true;
        policy.protect_remote = false;
        assert!(prefs.save_clipboard_policy(policy).is_err());
        assert_eq!(prefs.clipboard_policy(), ClipboardPolicy::default());
        prefs.save_clipboard_history(true).unwrap();
        prefs.save_clipboard_policy(policy).unwrap();
        let history_on = prefs.portable();
        assert!(
            serde_json::to_value(&history_on)
                .unwrap()
                .get("clipboard_policy")
                .is_none()
        );

        prefs.replace_portable(history_off).unwrap();
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        assert!(prefs.clipboard_history());
        assert_eq!(prefs.clipboard_policy(), policy);

        prefs.save_clipboard_history(false).unwrap();
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        policy.persistent = false;
        assert!(!prefs.clipboard_history());
        assert!(prefs.clipboard_erase_pending());
        assert_eq!(prefs.clipboard_policy(), policy);
        prefs.replace_portable(history_on).unwrap();
        let restored = Preferences::load_from(path).unwrap();
        assert!(!restored.clipboard_history());
        assert!(restored.clipboard_erase_pending());
        assert_eq!(restored.clipboard_policy(), policy);
    }

    #[test]
    fn importing_a_disabled_history_does_not_clear_in_memory_items() {
        let dir = tempfile::tempdir().unwrap();
        let mut prefs = Preferences::load_from(dir.path().join("preferences.json")).unwrap();
        let history_off = prefs.portable();
        prefs.save_clipboard_history(true).unwrap();
        prefs.replace_portable(history_off).unwrap();
        assert!(prefs.clipboard_history());
        assert_eq!(prefs.clipboard_policy(), ClipboardPolicy::default());
    }

    #[test]
    fn legacy_encrypted_history_preserves_its_scope_and_image_support() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        std::fs::write(
            &path,
            br#"{"version":7,"language":"system","clipboard_history":true,"clipboard_policy":{"persistent":true,"retention":"thirty_days","limit":"twenty"}}"#,
        )
        .unwrap();
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        let mut policy = prefs.clipboard_policy();
        assert!(policy.persistent && policy.record_images && policy.protect_remote);
        assert!(!policy.images_in_memory && !policy.pinned_only);
        assert_eq!(policy.retention_index(), 2);
        assert_eq!(policy.max_items(), 20);
        policy = policy.with_retention(4).unwrap();
        prefs.save_clipboard_policy(policy).unwrap();
        assert_eq!(
            Preferences::load_from(path).unwrap().clipboard_policy(),
            policy
        );
    }

    #[test]
    fn pending_clipboard_clear_survives_restart_and_stale_acks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        prefs.save_clipboard_history(true).unwrap();
        let mut policy = prefs.clipboard_policy();
        policy.persistent = true;
        prefs.save_clipboard_policy(policy).unwrap();
        let first = prefs
            .save_clipboard_clear_pending(Some(86_400), false, 200_000)
            .unwrap()
            .unwrap();
        let second = prefs
            .save_clipboard_clear_pending(Some(3_600), true, 200_001)
            .unwrap()
            .unwrap();
        assert!(second.removes(first.requested_at - 7_200, false));
        assert!(!second.removes(first.requested_at - 7_200, true));
        assert!(second.removes(second.requested_at, true));
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        prefs.acknowledge_clipboard_cleanup(Some(first.id)).unwrap();
        assert_eq!(prefs.clipboard_pending_clear().unwrap().id, second.id);
        prefs
            .acknowledge_clipboard_cleanup(Some(second.id))
            .unwrap();
        assert!(
            Preferences::load_from(path)
                .unwrap()
                .clipboard_pending_clear()
                .is_none()
        );
        prefs.save_clipboard_erase_pending(true).unwrap();
        assert!(
            prefs
                .save_clipboard_clear_pending(None, false, 200_002)
                .unwrap()
                .is_none()
        );
        prefs
            .acknowledge_clipboard_cleanup(Some(second.id))
            .unwrap();
        assert!(prefs.clipboard_erase_pending());
    }

    #[test]
    fn clipboard_erasure_survives_reenable_until_acknowledged_locally() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        prefs.save_clipboard_history(true).unwrap();
        let mut policy = prefs.clipboard_policy();
        policy.persistent = true;
        prefs.save_clipboard_policy(policy).unwrap();
        assert!(!prefs.clipboard_erase_pending());
        prefs
            .save_clipboard_policy(ClipboardPolicy::default())
            .unwrap();
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        assert!(prefs.clipboard_erase_pending());
        assert!(!prefs.clipboard_policy().persistent);
        let local: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(local["clipboard_cleanup"], "erase_pending");
        assert!(
            serde_json::to_value(prefs.portable())
                .unwrap()
                .get("clipboard_cleanup")
                .is_none()
        );

        prefs.save_clipboard_policy(policy).unwrap();
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        assert!(prefs.clipboard_erase_pending());
        prefs.save_clipboard_erase_pending(false).unwrap();
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        assert!(!prefs.clipboard_erase_pending());
        prefs.save_clipboard_erase_pending(true).unwrap();
        let prefs = Preferences::load_from(path).unwrap();
        assert!(prefs.clipboard_erase_pending());
        assert!(prefs.clipboard_policy().persistent);
    }

    #[test]
    fn clipboard_history_migrates_to_memory_only_and_never_revives_stale_consent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        std::fs::write(
            &path,
            br#"{"version":7,"language":"system","clipboard_history":true}"#,
        )
        .unwrap();
        let legacy = Preferences::load_from(path.clone()).unwrap();
        assert!(legacy.clipboard_history());
        assert!(!legacy.clipboard_erase_pending());
        assert_eq!(legacy.clipboard_policy(), ClipboardPolicy::default());

        let stale = serde_json::json!({
            "version": 7,
            "language": "system",
            "clipboard_history": false,
            "clipboard_policy": { "persistent": true }
        });
        std::fs::write(&path, serde_json::to_vec(&stale).unwrap()).unwrap();
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        assert!(!prefs.clipboard_policy().persistent);
        prefs.save_clipboard_history(true).unwrap();
        let restored = Preferences::load_from(path).unwrap();
        assert!(!restored.clipboard_policy().persistent);
    }

    #[test]
    fn update_proxy_is_local_and_rejects_invalid_replacements() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        assert_eq!(prefs.update_proxy(), "");
        let backup = prefs.portable();
        prefs.save_update_proxy("127.0.0.1:7890").unwrap();
        assert!(
            prefs
                .save_update_proxy("http://user:private@host:8080")
                .is_err()
        );
        assert_eq!(prefs.update_proxy(), "http://127.0.0.1:7890");
        assert!(
            !serde_json::to_string(&prefs.portable())
                .unwrap()
                .contains("7890")
        );
        prefs.replace_portable(backup).unwrap();
        let mut restored = Preferences::load_from(path.clone()).unwrap();
        assert_eq!(restored.update_proxy(), "http://127.0.0.1:7890");
        restored.save_update_proxy("").unwrap();
        assert_eq!(Preferences::load_from(path).unwrap().update_proxy(), "");
    }

    #[test]
    fn custom_global_shortcut_round_trips_with_platform_encodings() {
        let path = std::env::temp_dir().join(format!(
            "oksyd-hotkey-preferences-{}.json",
            uuid::Uuid::new_v4()
        ));
        let hotkey = HotkeyPreference::from_ui_event("K", [true, true, false, false])
            .expect("Ctrl+Alt+K is a valid shortcut");
        assert_eq!(hotkey.display_name(), "Ctrl + Alt + K");
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            assert_eq!(hotkey.portal_trigger(), "CTRL+ALT+k");
            assert_eq!(HotkeyPreference::CLIPBOARD.portal_trigger(), "SHIFT+LOGO+v");
            assert_eq!(
                HotkeyPreference::SCREENSHOT.portal_trigger(),
                "SHIFT+LOGO+s"
            );
            assert_eq!(HotkeyPreference::AltSpace.portal_trigger(), "ALT+space");
            assert_eq!(hotkey.native_accelerator(), "control+alt+KeyK");
        }

        let mut preferences = Preferences::load_from(path.clone()).unwrap();
        preferences.save_hotkey(hotkey).unwrap();
        assert_eq!(
            Preferences::load_from(path.clone()).unwrap().hotkey(),
            hotkey
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn clipboard_shortcut_migrates_persists_and_rejects_collisions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        prefs.save_hotkey(HotkeyPreference::ControlSpace).unwrap();
        let mut old: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        old["version"] = 5.into();
        old.as_object_mut().unwrap().remove("clipboard_hotkey");
        old.as_object_mut().unwrap().remove("screenshot_hotkey");
        std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        let mut shortcuts = prefs.shortcuts();
        assert_eq!(shortcuts.launcher, HotkeyPreference::ControlSpace);
        assert_eq!(shortcuts.clipboard, HotkeyPreference::CLIPBOARD);
        assert_eq!(shortcuts.screenshot, Some(HotkeyPreference::SCREENSHOT));
        shortcuts.clipboard = HotkeyPreference::SuperSpace;
        prefs.save_shortcuts(shortcuts).unwrap();
        let saved = prefs.portable();
        assert!(prefs.save_hotkey(shortcuts.clipboard).is_err());
        assert_eq!(Preferences::load_from(path).unwrap().shortcuts(), shortcuts);
        let mut invalid = saved.clone();
        invalid.hotkey = invalid.clipboard_hotkey;
        assert!(prefs.replace_portable(invalid).is_err());
        prefs
            .save_shortcuts(super::ShortcutPreferences::default())
            .unwrap();
        prefs.replace_portable(saved).unwrap();
        assert_eq!(prefs.shortcuts(), shortcuts);
    }

    #[test]
    fn screenshot_migration_preserves_an_existing_assignment_and_explicit_disable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        for field in ["hotkey", "clipboard_hotkey"] {
            let mut old = serde_json::json!({"version": 6, "language": "german"});
            old[field] = serde_json::to_value(HotkeyPreference::SCREENSHOT).unwrap();
            std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
            let mut prefs = Preferences::load_from(path.clone()).unwrap();
            assert_eq!(prefs.language(), LanguagePreference::German);
            let shortcuts = prefs.shortcuts();
            let occupied = if field == "hotkey" {
                shortcuts.launcher
            } else {
                shortcuts.clipboard
            };
            assert_eq!(occupied, HotkeyPreference::SCREENSHOT);
            assert_eq!(shortcuts.screenshot, None);

            // Releasing the conflict later must not turn the shortcut back on.
            prefs
                .save_shortcuts(super::ShortcutPreferences {
                    screenshot: None,
                    ..super::ShortcutPreferences::default()
                })
                .unwrap();
            assert_eq!(
                Preferences::load_from(path.clone())
                    .unwrap()
                    .shortcuts()
                    .screenshot,
                None
            );
        }
    }

    #[test]
    fn screenshot_shortcut_round_trips_and_conflicts_with_either_action() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("preferences.json");
        let mut prefs = Preferences::load_from(path.clone()).unwrap();
        let mut shortcuts = prefs.shortcuts();
        assert_eq!(shortcuts.screenshot, Some(HotkeyPreference::SCREENSHOT));
        for occupied in [shortcuts.launcher, shortcuts.clipboard] {
            shortcuts.screenshot = Some(occupied);
            assert!(prefs.save_shortcuts(shortcuts).is_err());
        }
        shortcuts.screenshot = Some(HotkeyPreference::ControlSpace);
        prefs.save_shortcuts(shortcuts).unwrap();
        assert_eq!(Preferences::load_from(path).unwrap().shortcuts(), shortcuts);
    }

    #[test]
    fn shortcut_capture_rejects_unmodified_and_shift_only_keys() {
        assert_eq!(
            HotkeyPreference::from_ui_event("K", [false, false, false, false]),
            None
        );
        assert_eq!(
            HotkeyPreference::from_ui_event("K", [false, false, true, false]),
            None
        );
        assert_eq!(
            HotkeyPreference::from_ui_event(" ", [false, true, false, false]),
            Some(HotkeyPreference::AltSpace)
        );
    }

    #[test]
    fn version_one_preferences_migrate_with_safe_defaults() {
        let path = std::env::temp_dir().join(format!(
            "oksyd-i18n-preferences-v1-{}.json",
            uuid::Uuid::new_v4()
        ));
        std::fs::write(&path, br#"{"version":1,"language":"simplified_chinese"}"#).unwrap();

        let loaded = Preferences::load_from(path.clone()).unwrap();
        assert_eq!(loaded.language(), LanguagePreference::SimplifiedChinese);
        assert_eq!(loaded.theme(), ThemePreference::System);
        assert_eq!(loaded.hotkey(), HotkeyPreference::AltSpace);
        assert_eq!(loaded.shell_timeout_seconds(), 30);
        assert_eq!(
            loaded.clipboard_clear(),
            ClipboardClearPreference::After30Seconds
        );
        assert!(loaded.usage_ranking());
        assert!(loaded.update_checks());
        assert!(!loaded.clipboard_history());
        assert!(!loaded.file_search_enabled());
        assert_eq!(loaded.file_search_roots().len(), 0);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn locale_resolution_maps_every_supported_language() {
        assert_eq!(
            resolve_locale_values(["zh_CN.UTF-8"]),
            UiLanguage::SimplifiedChinese
        );
        assert_eq!(
            resolve_locale_values(["zh-Hans"]),
            UiLanguage::SimplifiedChinese
        );
        assert_eq!(resolve_locale_values(["zh_TW.UTF-8"]), UiLanguage::English);
        assert_eq!(resolve_locale_values(["de_DE.UTF-8"]), UiLanguage::German);
        assert_eq!(resolve_locale_values(["de-AT"]), UiLanguage::German);
        assert_eq!(resolve_locale_values(["C.UTF-8"]), UiLanguage::English);
        assert_eq!(
            resolve_locale_values(["fr_FR:zh_CN"]),
            UiLanguage::SimplifiedChinese
        );
    }

    #[test]
    fn simplified_chinese_catalog_matches_the_template() {
        let translation = include_str!("../../resources/translations/zh_CN/LC_MESSAGES/oksyd.po");
        assert_catalog_complete(translation);
    }

    #[test]
    fn german_catalog_matches_the_template() {
        let translation = include_str!("../../resources/translations/de_DE/LC_MESSAGES/oksyd.po");
        assert_catalog_complete(translation);
    }

    fn assert_catalog_complete(translation: &str) {
        let template = include_str!("../../resources/translations/oksyd.pot");
        assert_eq!(message_ids(template), message_ids(translation));
        for block in translation.split("\n\n").skip(1) {
            if block.trim().is_empty() {
                continue;
            }
            let translated_forms = block
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("msgstr ")
                        .or_else(|| line.strip_prefix("msgstr[0] "))
                        .or_else(|| line.strip_prefix("msgstr[1] "))
                })
                .collect::<Vec<_>>();
            assert!(
                !translated_forms.is_empty()
                    && translated_forms.iter().all(|value| *value != "\"\""),
                "translation is empty:\n{block}"
            );
        }
    }

    fn message_ids(catalog: &str) -> BTreeSet<String> {
        catalog
            .split("\n\n")
            .filter_map(|block| {
                let mut id = String::new();
                let mut collecting = false;
                for line in block.lines() {
                    if let Some(fragment) = line.strip_prefix("msgid ") {
                        collecting = true;
                        append_po_fragment(&mut id, fragment);
                    } else if collecting && line.starts_with('"') {
                        append_po_fragment(&mut id, line);
                    } else if collecting {
                        break;
                    }
                }
                (!id.is_empty()).then_some(id)
            })
            .collect()
    }

    fn append_po_fragment(target: &mut String, fragment: &str) {
        if let Some(fragment) = fragment
            .strip_prefix('"')
            .and_then(|fragment| fragment.strip_suffix('"'))
        {
            target.push_str(fragment);
        }
    }
}
