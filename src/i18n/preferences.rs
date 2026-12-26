use std::{
    fs,
    path::{Path, PathBuf},
    time::SystemTime,
};

use anyhow::{Context, Result, bail};
use directories::ProjectDirs;
use serde::{Deserialize, Serialize};

use super::LanguagePreference;

const PREFERENCES_VERSION: u32 = 8;

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    #[default]
    System,
    Light,
    Dark,
}

impl ThemePreference {
    #[must_use]
    pub const fn from_ui_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::System),
            1 => Some(Self::Light),
            2 => Some(Self::Dark),
            _ => None,
        }
    }

    #[must_use]
    pub const fn ui_index(self) -> i32 {
        match self {
            Self::System => 0,
            Self::Light => 1,
            Self::Dark => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HotkeyPreference {
    #[default]
    AltSpace,
    ControlSpace,
    SuperSpace,
    Custom(HotkeyBinding),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ShortcutPreferences {
    pub launcher: HotkeyPreference,
    pub clipboard: HotkeyPreference,
    pub screenshot: Option<HotkeyPreference>,
}

impl Default for ShortcutPreferences {
    fn default() -> Self {
        Self {
            launcher: HotkeyPreference::default(),
            clipboard: HotkeyPreference::CLIPBOARD,
            screenshot: Some(HotkeyPreference::SCREENSHOT),
        }
    }
}

impl ShortcutPreferences {
    pub(crate) const fn bindings(self) -> [Option<HotkeyPreference>; 3] {
        [Some(self.launcher), Some(self.clipboard), self.screenshot]
    }

    // Never take a shortcut already assigned before screenshots had their own binding.
    pub(crate) fn suggested_screenshot(
        launcher: HotkeyPreference,
        clipboard: HotkeyPreference,
    ) -> Option<HotkeyPreference> {
        let suggested = HotkeyPreference::SCREENSHOT;
        [launcher, clipboard]
            .into_iter()
            .all(|key| key.binding() != suggested.binding())
            .then_some(suggested)
    }

    pub(crate) fn validate(self) -> Result<()> {
        let mut keys = self
            .bindings()
            .into_iter()
            .flatten()
            .map(HotkeyPreference::binding);
        while let Some(key) = keys.next() {
            if !key.is_valid() {
                bail!("invalid global shortcut");
            }
            if keys.clone().any(|other| key == other) {
                bail!("global shortcuts must be distinct");
            }
        }
        Ok(())
    }
}

const fn default_clipboard_hotkey() -> HotkeyPreference {
    HotkeyPreference::CLIPBOARD
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct HotkeyBinding {
    modifiers: HotkeyModifiers,
    key: char,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(transparent)]
struct HotkeyModifiers(u8);

impl HotkeyModifiers {
    const CONTROL: u8 = 1 << 0;
    const ALT: u8 = 1 << 1;
    const SHIFT: u8 = 1 << 2;
    const SUPER: u8 = 1 << 3;
    const KNOWN: u8 = Self::CONTROL | Self::ALT | Self::SHIFT | Self::SUPER;

    const fn from_ui_flags([control, alt, shift, super_key]: [bool; 4]) -> Self {
        Self(
            if control { Self::CONTROL } else { 0 }
                | if alt { Self::ALT } else { 0 }
                | if shift { Self::SHIFT } else { 0 }
                | if super_key { Self::SUPER } else { 0 },
        )
    }

    const fn contains(self, modifier: u8) -> bool {
        self.0 & modifier != 0
    }

    const fn is_valid(self) -> bool {
        self.0 & !Self::KNOWN == 0 && self.0 & (Self::CONTROL | Self::ALT | Self::SUPER) != 0
    }
}

impl HotkeyPreference {
    /// GNOME reserves Super+V for notifications.
    pub const CLIPBOARD: Self = Self::Custom(HotkeyBinding {
        modifiers: HotkeyModifiers(HotkeyModifiers::SUPER | HotkeyModifiers::SHIFT),
        key: 'V',
    });
    pub const SCREENSHOT: Self = Self::Custom(HotkeyBinding {
        modifiers: HotkeyModifiers(HotkeyModifiers::SUPER | HotkeyModifiers::SHIFT),
        key: 'S',
    });

    #[must_use]
    pub fn from_ui_event(text: &str, modifiers: [bool; 4]) -> Option<Self> {
        let key = if text == " " || text.eq_ignore_ascii_case("space") {
            ' '
        } else {
            let mut characters = text.chars();
            let key = characters.next()?;
            if characters.next().is_some() || !key.is_ascii_alphanumeric() {
                return None;
            }
            key.to_ascii_uppercase()
        };
        let binding = HotkeyBinding {
            modifiers: HotkeyModifiers::from_ui_flags(modifiers),
            key,
        };
        if !binding.is_valid() {
            return None;
        }
        if binding == Self::AltSpace.binding() {
            Some(Self::AltSpace)
        } else if binding == Self::ControlSpace.binding() {
            Some(Self::ControlSpace)
        } else if binding == Self::SuperSpace.binding() {
            Some(Self::SuperSpace)
        } else {
            Some(Self::Custom(binding))
        }
    }

    #[must_use]
    const fn binding(self) -> HotkeyBinding {
        match self {
            Self::AltSpace => HotkeyBinding {
                modifiers: HotkeyModifiers(HotkeyModifiers::ALT),
                key: ' ',
            },
            Self::ControlSpace => HotkeyBinding {
                modifiers: HotkeyModifiers(HotkeyModifiers::CONTROL),
                key: ' ',
            },
            Self::SuperSpace => HotkeyBinding {
                modifiers: HotkeyModifiers(HotkeyModifiers::SUPER),
                key: ' ',
            },
            Self::Custom(binding) => HotkeyBinding {
                key: binding.key.to_ascii_uppercase(),
                ..binding
            },
        }
    }

    #[must_use]
    pub fn display_name(self) -> String {
        let binding = self.binding();
        let mut parts = Vec::with_capacity(5);
        if binding.modifiers.contains(HotkeyModifiers::CONTROL) {
            parts.push("Ctrl".to_owned());
        }
        if binding.modifiers.contains(HotkeyModifiers::ALT) {
            parts.push("Alt".to_owned());
        }
        if binding.modifiers.contains(HotkeyModifiers::SUPER) {
            parts.push("Super".to_owned());
        }
        if binding.modifiers.contains(HotkeyModifiers::SHIFT) {
            parts.push("Shift".to_owned());
        }
        parts.push(if binding.key == ' ' {
            "Space".to_owned()
        } else {
            binding.key.to_string()
        });
        parts.join(" + ")
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[must_use]
    pub fn portal_trigger(self) -> String {
        let binding = self.binding();
        // Portal preferred_trigger uses XDG Shortcuts, not GTK accelerators.
        let mut trigger = String::new();
        if binding.modifiers.contains(HotkeyModifiers::CONTROL) {
            trigger.push_str("CTRL+");
        }
        if binding.modifiers.contains(HotkeyModifiers::ALT) {
            trigger.push_str("ALT+");
        }
        if binding.modifiers.contains(HotkeyModifiers::SHIFT) {
            trigger.push_str("SHIFT+");
        }
        if binding.modifiers.contains(HotkeyModifiers::SUPER) {
            trigger.push_str("LOGO+");
        }
        if binding.key == ' ' {
            trigger.push_str("space");
        } else {
            trigger.push(binding.key.to_ascii_lowercase());
        }
        trigger
    }

    #[cfg(any(windows, all(unix, not(target_os = "macos"))))]
    #[must_use]
    pub fn native_accelerator(self) -> String {
        let binding = self.binding();
        let mut parts = Vec::with_capacity(5);
        if binding.modifiers.contains(HotkeyModifiers::CONTROL) {
            parts.push("control".to_owned());
        }
        if binding.modifiers.contains(HotkeyModifiers::ALT) {
            parts.push("alt".to_owned());
        }
        if binding.modifiers.contains(HotkeyModifiers::SHIFT) {
            parts.push("shift".to_owned());
        }
        if binding.modifiers.contains(HotkeyModifiers::SUPER) {
            parts.push("super".to_owned());
        }
        parts.push(if binding.key == ' ' {
            "Space".to_owned()
        } else if binding.key.is_ascii_digit() {
            format!("Digit{}", binding.key)
        } else {
            format!("Key{}", binding.key)
        });
        parts.join("+")
    }
}

impl HotkeyBinding {
    const fn is_valid(self) -> bool {
        self.modifiers.is_valid() && (self.key == ' ' || self.key.is_ascii_alphanumeric())
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ClipboardClearPreference {
    After15Seconds,
    #[default]
    After30Seconds,
    After60Seconds,
    Never,
}

impl ClipboardClearPreference {
    #[must_use]
    pub const fn from_ui_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::After15Seconds),
            1 => Some(Self::After30Seconds),
            2 => Some(Self::After60Seconds),
            3 => Some(Self::Never),
            _ => None,
        }
    }

    #[must_use]
    pub const fn ui_index(self) -> i32 {
        match self {
            Self::After15Seconds => 0,
            Self::After30Seconds => 1,
            Self::After60Seconds => 2,
            Self::Never => 3,
        }
    }

    #[must_use]
    pub const fn seconds(self) -> Option<u64> {
        match self {
            Self::After15Seconds => Some(15),
            Self::After30Seconds => Some(30),
            Self::After60Seconds => Some(60),
            Self::Never => None,
        }
    }
}

/// Only direct user choices are persisted. Lock screen and remote-session
/// overrides belong to the current login.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct ClipboardPrivacy {
    pub(crate) mode: bool,
    pub(crate) hidden: bool,
    pub(crate) pause: ClipboardPause,
}

/// Ordered from weakest to strongest for recovery from a failed save.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum ClipboardPause {
    #[default]
    Off,
    Until(SystemTime),
    Manual,
}

/// Retention and permission to store history belong to this device, not to
/// an exported configuration. Existing installations remain memory-only.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent local privacy preferences"
)]
pub(crate) struct ClipboardPolicy {
    pub(crate) persistent: bool,
    pub(crate) pinned_only: bool,
    pub(crate) record_images: bool,
    pub(crate) images_in_memory: bool,
    pub(crate) protect_remote: bool,
    retention: ClipboardRetention,
    limit: ClipboardLimit,
}

impl Default for ClipboardPolicy {
    fn default() -> Self {
        Self {
            persistent: false,
            pinned_only: false,
            record_images: true,
            images_in_memory: false,
            protect_remote: true,
            retention: ClipboardRetention::default(),
            limit: ClipboardLimit::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ClipboardRetention {
    OneDay,
    #[default]
    SevenDays,
    ThirtyDays,
    NinetyDays,
    OneHour,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum ClipboardLimit {
    Twenty,
    #[default]
    Forty,
    Hundred,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum ClipboardCleanup {
    #[default]
    Clean,
    ErasePending,
    Recent(ClipboardClear),
}

/// The saved intent contains no clipboard text or item fingerprints. The ID
/// lets the archive writer acknowledge exactly the operation it committed.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ClipboardClear {
    pub(crate) id: [u8; 16],
    pub(crate) requested_at: u64,
    unpinned_since: Option<u64>,
    pinned_since: Option<u64>,
}

impl ClipboardClear {
    pub(crate) fn add(&mut self, since: u64, include_pinned: bool) {
        let earlier = |old: Option<u64>| Some(old.map_or(since, |old| old.min(since)));
        self.unpinned_since = earlier(self.unpinned_since);
        if include_pinned {
            self.pinned_since = earlier(self.pinned_since);
        }
    }

    pub(crate) fn removes(self, captured_at: u64, pinned: bool) -> bool {
        let since = if pinned {
            self.pinned_since
        } else {
            self.unpinned_since
        };
        since.is_some_and(|cutoff| captured_at >= cutoff)
    }
}

impl ClipboardPolicy {
    pub(crate) const fn retention_seconds(self) -> u64 {
        match self.retention {
            ClipboardRetention::OneHour => 3_600,
            ClipboardRetention::OneDay => 86_400,
            ClipboardRetention::SevenDays => 7 * 86_400,
            ClipboardRetention::ThirtyDays => 30 * 86_400,
            ClipboardRetention::NinetyDays => 90 * 86_400,
        }
    }

    pub(crate) const fn max_items(self) -> usize {
        match self.limit {
            ClipboardLimit::Twenty => 20,
            ClipboardLimit::Forty => 40,
            ClipboardLimit::Hundred => 100,
        }
    }

    pub(crate) const fn retention_index(self) -> i32 {
        self.retention as i32
    }

    pub(crate) const fn limit_index(self) -> i32 {
        self.limit as i32
    }

    pub(crate) const fn with_retention(mut self, index: i32) -> Option<Self> {
        self.retention = match index {
            0 => ClipboardRetention::OneDay,
            1 => ClipboardRetention::SevenDays,
            2 => ClipboardRetention::ThirtyDays,
            3 => ClipboardRetention::NinetyDays,
            4 => ClipboardRetention::OneHour,
            _ => return None,
        };
        Some(self)
    }

    pub(crate) const fn with_limit(mut self, index: i32) -> Option<Self> {
        self.limit = match index {
            0 => ClipboardLimit::Twenty,
            1 => ClipboardLimit::Forty,
            2 => ClipboardLimit::Hundred,
            _ => return None,
        };
        Some(self)
    }
}

const fn default_shell_timeout_seconds() -> u32 {
    30
}

const fn default_usage_ranking() -> bool {
    true
}

const fn default_clipboard_history() -> bool {
    false
}

const fn default_file_search() -> bool {
    false
}

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum UpdatePolicy {
    #[default]
    Automatic,
    Manual,
}

/// Versioned, atomically persisted application preferences.
#[derive(Clone, Debug)]
pub struct Preferences {
    pub(super) path: PathBuf,
    pub(super) language: LanguagePreference,
    theme: ThemePreference,
    shortcuts: ShortcutPreferences,
    shell_executable: Option<PathBuf>,
    shell_timeout_seconds: u32,
    clipboard_clear: ClipboardClearPreference,
    clipboard_history: bool,
    clipboard_policy: ClipboardPolicy,
    clipboard_privacy: ClipboardPrivacy,
    clipboard_cleanup: ClipboardCleanup,
    file_search_enabled: bool,
    file_search_roots: Vec<PathBuf>,
    usage_ranking: bool,
    update_checks: UpdatePolicy,
    update_proxy: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct PortablePreferences {
    pub language: LanguagePreference,
    pub theme: ThemePreference,
    pub hotkey: HotkeyPreference,
    #[serde(default = "default_clipboard_hotkey")]
    pub clipboard_hotkey: HotkeyPreference,
    pub screenshot_hotkey: Option<HotkeyPreference>,
    pub shell_executable: Option<PathBuf>,
    pub shell_timeout_seconds: u32,
    pub clipboard_clear: ClipboardClearPreference,
    pub clipboard_history: bool,
    pub file_search_enabled: bool,
    pub file_search_roots: Vec<PathBuf>,
    pub usage_ranking: bool,
}

impl PortablePreferences {
    pub(crate) fn shortcuts(&self) -> ShortcutPreferences {
        ShortcutPreferences {
            launcher: self.hotkey,
            clipboard: self.clipboard_hotkey,
            screenshot: self.screenshot_hotkey,
        }
    }
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct PreferencesFile {
    version: u32,
    pub(super) language: LanguagePreference,
    #[serde(default)]
    theme: ThemePreference,
    #[serde(default)]
    hotkey: HotkeyPreference,
    #[serde(default = "default_clipboard_hotkey")]
    clipboard_hotkey: HotkeyPreference,
    screenshot_hotkey: Option<HotkeyPreference>,
    #[serde(default)]
    shell_executable: Option<PathBuf>,
    #[serde(default = "default_shell_timeout_seconds")]
    shell_timeout_seconds: u32,
    #[serde(default)]
    clipboard_clear: ClipboardClearPreference,
    #[serde(default = "default_clipboard_history")]
    clipboard_history: bool,
    #[serde(default)]
    clipboard_policy: ClipboardPolicy,
    #[serde(default)]
    clipboard_privacy: ClipboardPrivacy,
    #[serde(default)]
    clipboard_cleanup: ClipboardCleanup,
    #[serde(default = "default_file_search")]
    file_search_enabled: bool,
    #[serde(default)]
    file_search_roots: Vec<PathBuf>,
    #[serde(default = "default_usage_ranking")]
    usage_ranking: bool,
    #[serde(default)]
    update_checks: UpdatePolicy,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    update_proxy: String,
}

impl Preferences {
    /// Loads the preferences file, treating a missing file as first use.
    ///
    /// # Errors
    ///
    /// Returns an error when the preferences directory cannot be determined or
    /// an existing file cannot be read or decoded.
    pub fn load() -> Result<Self> {
        Self::load_from(default_preferences_path()?)
    }

    /// Loads preferences while recovering from a malformed existing file.
    ///
    /// The warning is returned for diagnostics and user notification. Invalid
    /// data is moved to a uniquely named recovery copy before defaults become
    /// writable at the original path.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported state, I/O failures, or when malformed
    /// data cannot be preserved before recovery.
    pub fn load_resilient() -> Result<(Self, Option<anyhow::Error>)> {
        let path = default_preferences_path()?;
        crate::persistence::load_resilient(path, Self::load_from)
    }

    pub(super) fn load_from(path: PathBuf) -> Result<Self> {
        let Some(file) = crate::persistence::read_state::<PreferencesFile>(
            &path,
            &[1, 2, 3, 4, 5, 6, 7, PREFERENCES_VERSION],
        )?
        else {
            return Ok(Self::defaults(path));
        };
        validate_shell(file.shell_executable.as_deref(), file.shell_timeout_seconds)?;
        validate_file_roots(&file.file_search_roots)?;
        let shortcuts = ShortcutPreferences {
            launcher: file.hotkey,
            clipboard: file.clipboard_hotkey,
            screenshot: if file.version < 7 {
                ShortcutPreferences::suggested_screenshot(file.hotkey, file.clipboard_hotkey)
            } else {
                file.screenshot_hotkey
            },
        };
        shortcuts.validate()?;
        let (update_proxy, update_checks) = if let Ok(address) =
            crate::updates::proxy_address(&file.update_proxy)
        {
            (address, file.update_checks)
        } else {
            crate::diagnostics::warn("update proxy", "invalid address; automatic checks disabled");
            (String::new(), UpdatePolicy::Manual)
        };
        Ok(Self {
            path,
            language: file.language,
            theme: file.theme,
            shortcuts,
            shell_executable: file.shell_executable,
            shell_timeout_seconds: file.shell_timeout_seconds,
            clipboard_clear: file.clipboard_clear,
            clipboard_history: file.clipboard_history,
            clipboard_policy: ClipboardPolicy {
                persistent: file.clipboard_history && file.clipboard_policy.persistent,
                ..file.clipboard_policy
            },
            clipboard_privacy: file.clipboard_privacy,
            clipboard_cleanup: file.clipboard_cleanup,
            file_search_enabled: file.file_search_enabled,
            file_search_roots: file.file_search_roots,
            usage_ranking: file.usage_ranking,
            update_checks,
            update_proxy,
        })
    }

    fn defaults(path: PathBuf) -> Self {
        Self {
            path,
            language: LanguagePreference::System,
            theme: ThemePreference::System,
            shortcuts: ShortcutPreferences::default(),
            shell_executable: None,
            shell_timeout_seconds: default_shell_timeout_seconds(),
            clipboard_clear: ClipboardClearPreference::After30Seconds,
            clipboard_history: false,
            clipboard_policy: ClipboardPolicy::default(),
            clipboard_privacy: ClipboardPrivacy::default(),
            clipboard_cleanup: ClipboardCleanup::default(),
            file_search_enabled: false,
            file_search_roots: Vec::new(),
            usage_ranking: true,
            update_checks: UpdatePolicy::default(),
            update_proxy: String::new(),
        }
    }

    #[cfg(test)]
    pub(crate) fn test_defaults(path: PathBuf) -> Self {
        Self::defaults(path)
    }

    #[must_use]
    pub const fn language(&self) -> LanguagePreference {
        self.language
    }

    #[must_use]
    pub const fn theme(&self) -> ThemePreference {
        self.theme
    }

    #[must_use]
    pub const fn hotkey(&self) -> HotkeyPreference {
        self.shortcuts.launcher
    }

    #[must_use]
    pub const fn shortcuts(&self) -> ShortcutPreferences {
        self.shortcuts
    }

    #[must_use]
    pub fn shell_executable(&self) -> Option<&Path> {
        self.shell_executable.as_deref()
    }

    #[must_use]
    pub const fn shell_timeout_seconds(&self) -> u32 {
        self.shell_timeout_seconds
    }

    #[must_use]
    pub const fn clipboard_clear(&self) -> ClipboardClearPreference {
        self.clipboard_clear
    }

    #[must_use]
    pub const fn clipboard_history(&self) -> bool {
        self.clipboard_history
    }

    pub(crate) const fn clipboard_policy(&self) -> ClipboardPolicy {
        self.clipboard_policy
    }

    pub(crate) const fn clipboard_privacy(&self) -> ClipboardPrivacy {
        self.clipboard_privacy
    }

    pub(crate) const fn clipboard_erase_pending(&self) -> bool {
        matches!(self.clipboard_cleanup, ClipboardCleanup::ErasePending)
    }

    pub(crate) const fn clipboard_pending_clear(&self) -> Option<ClipboardClear> {
        match self.clipboard_cleanup {
            ClipboardCleanup::Recent(clear) => Some(clear),
            ClipboardCleanup::Clean | ClipboardCleanup::ErasePending => None,
        }
    }

    #[must_use]
    pub const fn file_search_enabled(&self) -> bool {
        self.file_search_enabled
    }

    #[must_use]
    pub fn file_search_roots(&self) -> &[PathBuf] {
        &self.file_search_roots
    }

    #[must_use]
    pub const fn usage_ranking(&self) -> bool {
        self.usage_ranking
    }

    pub(crate) const fn update_checks(&self) -> bool {
        matches!(self.update_checks, UpdatePolicy::Automatic)
    }

    pub(crate) fn update_proxy(&self) -> &str {
        &self.update_proxy
    }

    #[must_use]
    pub(crate) fn portable(&self) -> PortablePreferences {
        PortablePreferences {
            language: self.language,
            theme: self.theme,
            hotkey: self.shortcuts.launcher,
            clipboard_hotkey: self.shortcuts.clipboard,
            screenshot_hotkey: self.shortcuts.screenshot,
            shell_executable: self.shell_executable.clone(),
            shell_timeout_seconds: self.shell_timeout_seconds,
            clipboard_clear: self.clipboard_clear,
            clipboard_history: self.clipboard_history,
            file_search_enabled: self.file_search_enabled,
            file_search_roots: self.file_search_roots.clone(),
            usage_ranking: self.usage_ranking,
        }
    }

    pub(crate) fn replace_portable(&mut self, portable: PortablePreferences) -> Result<()> {
        Self::validate_portable(&portable)?;
        let candidate = Self {
            path: self.path.clone(),
            language: portable.language,
            theme: portable.theme,
            shortcuts: portable.shortcuts(),
            shell_executable: portable.shell_executable,
            shell_timeout_seconds: portable.shell_timeout_seconds,
            clipboard_clear: portable.clipboard_clear,
            // Importing settings must neither start recording nor erase local history.
            clipboard_history: self.clipboard_history,
            clipboard_policy: self.clipboard_policy,
            clipboard_privacy: self.clipboard_privacy,
            clipboard_cleanup: self.clipboard_cleanup,
            file_search_enabled: portable.file_search_enabled,
            file_search_roots: portable.file_search_roots,
            usage_ranking: portable.usage_ranking,
            // Importing another device's settings must not re-enable network access.
            update_checks: self.update_checks,
            update_proxy: self.update_proxy.clone(),
        };
        candidate.persist()?;
        *self = candidate;
        Ok(())
    }

    pub(crate) fn validate_portable(portable: &PortablePreferences) -> Result<()> {
        portable.shortcuts().validate()?;
        validate_shell(
            portable.shell_executable.as_deref(),
            portable.shell_timeout_seconds,
        )?;
        validate_file_roots(&portable.file_search_roots)?;
        Ok(())
    }

    /// Atomically persists the language preference.
    ///
    /// # Errors
    ///
    /// Returns an error when the preferences file cannot be written.
    pub fn save_language(&mut self, language: LanguagePreference) -> Result<()> {
        self.save_candidate(|candidate| candidate.language = language)
    }

    /// Atomically persists the theme preference.
    ///
    /// # Errors
    ///
    /// Returns an error when the preferences file cannot be written.
    pub fn save_theme(&mut self, theme: ThemePreference) -> Result<()> {
        self.save_candidate(|candidate| candidate.theme = theme)
    }

    /// Atomically persists the global shortcut preference.
    ///
    /// # Errors
    ///
    /// Returns an error when the preferences file cannot be written.
    pub fn save_hotkey(&mut self, hotkey: HotkeyPreference) -> Result<()> {
        self.save_shortcuts(ShortcutPreferences {
            launcher: hotkey,
            ..self.shortcuts
        })
    }

    pub(crate) fn save_shortcuts(&mut self, shortcuts: ShortcutPreferences) -> Result<()> {
        shortcuts.validate()?;
        self.save_candidate(|candidate| candidate.shortcuts = shortcuts)
    }

    /// Validates and atomically persists the shell configuration.
    ///
    /// # Errors
    ///
    /// Returns an error for an invalid shell or timeout, or when persistence
    /// fails.
    pub fn save_shell(&mut self, executable: Option<PathBuf>, timeout_seconds: u32) -> Result<()> {
        validate_shell(executable.as_deref(), timeout_seconds)?;
        validate_shell_executable(executable.as_deref())?;
        self.save_candidate(|candidate| {
            candidate.shell_executable = executable;
            candidate.shell_timeout_seconds = timeout_seconds;
        })
    }

    /// Atomically persists the clipboard cleanup preference.
    ///
    /// # Errors
    ///
    /// Returns an error when the preferences file cannot be written.
    pub fn save_clipboard_clear(&mut self, preference: ClipboardClearPreference) -> Result<()> {
        self.save_candidate(|candidate| candidate.clipboard_clear = preference)
    }

    /// Disabling history also revokes permission to store it on disk.
    ///
    /// # Errors
    ///
    /// Returns an error when the preferences file cannot be written.
    pub fn save_clipboard_history(&mut self, enabled: bool) -> Result<()> {
        let mut policy = self.clipboard_policy;
        policy.persistent &= enabled;
        self.save_clipboard_settings(enabled, policy)
    }

    pub(crate) fn save_clipboard_policy(&mut self, policy: ClipboardPolicy) -> Result<()> {
        self.save_clipboard_settings(self.clipboard_history, policy)
    }

    pub(crate) fn save_clipboard_privacy(&mut self, choices: ClipboardPrivacy) -> Result<()> {
        let result = self.save_candidate(|candidate| candidate.clipboard_privacy = choices);
        if result.is_err() {
            // Keep stronger protections in memory and include them in the
            // next successful preferences write. Never silently relax one.
            self.clipboard_privacy.mode |= choices.mode;
            self.clipboard_privacy.hidden |= choices.hidden;
            self.clipboard_privacy.pause = self.clipboard_privacy.pause.max(choices.pause);
        }
        result
    }

    fn save_clipboard_settings(&mut self, enabled: bool, policy: ClipboardPolicy) -> Result<()> {
        if policy.persistent && !enabled {
            bail!("cannot persist clipboard history while it is disabled");
        }
        self.save_candidate(|candidate| {
            // Do not let re-enabling storage revive an archive awaiting deletion.
            if candidate.clipboard_policy.persistent && !policy.persistent {
                candidate.clipboard_cleanup = ClipboardCleanup::ErasePending;
            }
            candidate.clipboard_history = enabled;
            candidate.clipboard_policy = policy;
        })
    }

    pub(crate) fn save_clipboard_erase_pending(&mut self, pending: bool) -> Result<()> {
        self.save_candidate(|candidate| {
            candidate.clipboard_cleanup = if pending {
                ClipboardCleanup::ErasePending
            } else {
                ClipboardCleanup::Clean
            };
        })
    }

    pub(crate) fn save_clipboard_clear_pending(
        &mut self,
        seconds: Option<u64>,
        include_pinned: bool,
        requested_at: u64,
    ) -> Result<Option<ClipboardClear>> {
        if !self.clipboard_policy.persistent || self.clipboard_erase_pending() {
            return Ok(None);
        }
        let mut clear = self.clipboard_pending_clear().unwrap_or_default();
        clear.id = *crate::persistence::random_uuid()?.as_bytes();
        clear.requested_at = requested_at;
        let since = seconds.map_or(0, |duration| clear.requested_at.saturating_sub(duration));
        clear.add(since, include_pinned);
        self.save_candidate(|candidate| {
            candidate.clipboard_cleanup = ClipboardCleanup::Recent(clear);
        })?;
        Ok(Some(clear))
    }

    pub(crate) fn acknowledge_clipboard_cleanup(&mut self, id: Option<[u8; 16]>) -> Result<()> {
        let matches = match self.clipboard_cleanup {
            ClipboardCleanup::Clean => false,
            ClipboardCleanup::ErasePending => id.is_none(),
            ClipboardCleanup::Recent(clear) => id == Some(clear.id),
        };
        if matches {
            self.save_clipboard_erase_pending(false)?;
        }
        Ok(())
    }

    /// Atomically persists the opt-in file search configuration.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid roots or when the file cannot be written.
    pub fn save_file_search(&mut self, enabled: bool, roots: Vec<PathBuf>) -> Result<()> {
        validate_file_roots(&roots)?;
        self.save_candidate(|candidate| {
            candidate.file_search_enabled = enabled;
            candidate.file_search_roots = roots;
        })
    }

    /// Atomically persists whether local usage affects ranking.
    ///
    /// # Errors
    ///
    /// Returns an error when the preferences file cannot be written.
    pub fn save_usage_ranking(&mut self, enabled: bool) -> Result<()> {
        self.save_candidate(|candidate| candidate.usage_ranking = enabled)
    }

    pub(crate) fn save_update_checks(&mut self, enabled: bool) -> Result<()> {
        self.save_candidate(|candidate| {
            candidate.update_checks = if enabled {
                UpdatePolicy::Automatic
            } else {
                UpdatePolicy::Manual
            };
        })
    }

    pub(crate) fn save_update_proxy(&mut self, address: &str) -> Result<()> {
        let proxy = crate::updates::proxy_address(address)?;
        self.save_candidate(|candidate| candidate.update_proxy = proxy)
    }

    fn save_candidate(&mut self, update: impl FnOnce(&mut Self)) -> Result<()> {
        let mut candidate = self.clone();
        update(&mut candidate);
        candidate.persist()?;
        *self = candidate;
        Ok(())
    }

    fn persist(&self) -> Result<()> {
        let file = PreferencesFile {
            version: PREFERENCES_VERSION,
            language: self.language,
            theme: self.theme,
            hotkey: self.shortcuts.launcher,
            clipboard_hotkey: self.shortcuts.clipboard,
            screenshot_hotkey: self.shortcuts.screenshot,
            shell_executable: self.shell_executable.clone(),
            shell_timeout_seconds: self.shell_timeout_seconds,
            clipboard_clear: self.clipboard_clear,
            clipboard_history: self.clipboard_history,
            clipboard_policy: self.clipboard_policy,
            clipboard_privacy: self.clipboard_privacy,
            clipboard_cleanup: self.clipboard_cleanup,
            file_search_enabled: self.file_search_enabled,
            file_search_roots: self.file_search_roots.clone(),
            usage_ranking: self.usage_ranking,
            update_checks: self.update_checks,
            update_proxy: self.update_proxy.clone(),
        };
        crate::persistence::write_state(&self.path, &file)
    }
}

fn validate_shell_executable(executable: Option<&Path>) -> Result<()> {
    let Some(executable) = executable else {
        return Ok(());
    };
    let metadata = fs::metadata(executable).with_context(|| {
        format!(
            "the shell executable {} is unavailable",
            executable.display()
        )
    })?;
    if !metadata.is_file() {
        bail!("the configured shell path is not a file");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;

        if metadata.permissions().mode() & 0o111 == 0 {
            bail!("the configured shell file is not executable");
        }
    }
    Ok(())
}

fn validate_shell(executable: Option<&Path>, timeout_seconds: u32) -> Result<()> {
    if let Some(executable) = executable
        && !executable.is_absolute()
    {
        bail!("the shell executable must use an absolute path");
    }
    if !(5..=600).contains(&timeout_seconds) {
        bail!("the shell timeout must be between 5 and 600 seconds");
    }
    Ok(())
}

fn validate_file_roots(roots: &[PathBuf]) -> Result<()> {
    if roots.len() > 8 {
        bail!("at most eight file search roots can be configured");
    }
    for root in roots {
        if !root.is_absolute() || root.parent().is_none() {
            bail!("file search roots must be absolute non-root paths");
        }
        if root
            .as_os_str()
            .to_string_lossy()
            .contains(['\n', '\r', '\0'])
        {
            bail!("a file search root contains invalid characters");
        }
    }
    Ok(())
}

fn default_preferences_path() -> Result<PathBuf> {
    let project = ProjectDirs::from("io", "oksyd", "oksyd")
        .context("failed to determine the user configuration directory")?;
    Ok(project.config_dir().join("preferences.json"))
}
