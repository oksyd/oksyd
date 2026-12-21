use std::{
    cell::RefCell,
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
};

use anyhow::{Context, anyhow};
use slint::ComponentHandle;

use crate::{
    application_preferences::ApplicationPreferencesRepository,
    config_backup::{self, PendingConfigBackup},
    favorites::FavoritesRepository,
    i18n::{
        self, ClipboardClearPreference, ClipboardPolicy, HotkeyPreference, LanguagePreference,
        Preferences, ShortcutPreferences, ThemePreference,
    },
    platform::{
        file_dialog::{FileDialogKind, FileDialogOptions, choose_file},
        hotkey::HotkeyService,
    },
    providers::{
        files::{FileIndexWatcher, validate_roots},
        totp::TotpRepository,
    },
    ui::{I18n, LauncherWindow, MainWindow, OksydTheme, ShortcutTarget},
    worker::{self, RecoverLock},
};

use super::{HotkeyChangeHook, LanguageChangeHook, State, UiHandles, refresh_all, set_main_status};

#[derive(Clone, Copy)]
pub(super) struct Dependencies<'a> {
    pub windows: &'a UiHandles,
    pub state: &'a Arc<Mutex<State>>,
    pub totp_repository: &'a Arc<TotpRepository>,
    pub preferences: &'a Arc<Mutex<Preferences>>,
    pub favorites_repository: &'a Arc<FavoritesRepository>,
    pub application_preferences_repository: &'a Arc<ApplicationPreferencesRepository>,
    pub file_index_watcher: &'a Arc<FileIndexWatcher>,
    pub language_change_hook: &'a LanguageChangeHook,
    pub hotkey_change_hook: &'a HotkeyChangeHook,
}

#[derive(Clone, Copy)]
struct ConfigBackupDependencies<'a> {
    windows: &'a UiHandles,
    state: &'a Arc<Mutex<State>>,
    totp_repository: &'a Arc<TotpRepository>,
    preferences: &'a Arc<Mutex<Preferences>>,
    favorites_repository: &'a Arc<FavoritesRepository>,
    application_preferences_repository: &'a Arc<ApplicationPreferencesRepository>,
    file_index_watcher: &'a Arc<FileIndexWatcher>,
    language_change_hook: &'a LanguageChangeHook,
    hotkey_change_hook: &'a HotkeyChangeHook,
}

struct ImportedConfiguration {
    preferences: Preferences,
    language_changed: bool,
    kept_shortcuts: bool,
}

fn try_begin_main_operation(main: &MainWindow) -> bool {
    if main.get_close_blocked() {
        return false;
    }
    main.set_busy(true);
    main.invoke_present_status(main.global::<I18n>().invoke_operation_in_progress(), false);
    true
}

fn wire_config_backup(main: &MainWindow, dependencies: ConfigBackupDependencies<'_>) {
    let pending = Arc::new(Mutex::new(None::<PendingConfigBackup>));
    wire_config_backup_cancel(main, &pending);
    wire_config_backup_export(main, dependencies);
    wire_config_backup_selection(main, &pending);
    wire_config_backup_import(main, &pending, dependencies);
}

fn wire_config_backup_cancel(main: &MainWindow, pending: &Arc<Mutex<Option<PendingConfigBackup>>>) {
    let pending_for_cancel = Arc::clone(pending);
    main.on_cancel_configuration_import(move || {
        pending_for_cancel
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
    });
}

fn wire_config_backup_export(main: &MainWindow, dependencies: ConfigBackupDependencies<'_>) {
    let weak = main.as_weak();
    let preferences_for_export = Arc::clone(dependencies.preferences);
    let favorites_for_export = Arc::clone(dependencies.favorites_repository);
    let applications_for_export = Arc::clone(dependencies.application_preferences_repository);
    main.on_export_configuration(move || {
        let Some(main) = weak.upgrade() else {
            return;
        };
        if !try_begin_main_operation(&main) {
            return;
        }
        let messages = main.global::<I18n>();
        let title = messages.invoke_config_backup_export_title().to_string();
        let accept = messages.invoke_config_backup_export_accept().to_string();
        let filter = messages.invoke_config_backup_filter().to_string();
        let weak = weak.clone();
        let preferences = Arc::clone(&preferences_for_export);
        let favorites = Arc::clone(&favorites_for_export);
        let applications = Arc::clone(&applications_for_export);
        worker::run(
            "oksyd-config-export",
            move || {
                let options = FileDialogOptions {
                    kind: FileDialogKind::Save,
                    title: &title,
                    accept_label: &accept,
                    filter_label: &filter,
                    mime_types: &["application/json"],
                    globs: &["*.oksyd-config"],
                    suggested_name: Some("oksyd-configuration.oksyd-config"),
                };
                pollster::block_on(choose_file(&options)).and_then(|path| {
                    path.map(|path| {
                        let snapshot = preferences.lock_recover().clone();
                        config_backup::export(&path, &snapshot, &favorites, &applications)
                    })
                    .transpose()
                })
            },
            move |result| {
                let Some(main) = weak.upgrade() else {
                    return;
                };
                main.set_busy(false);
                match result {
                    Ok(Some(())) => set_main_status(
                        &main,
                        main.global::<I18n>().invoke_config_backup_exported(),
                        false,
                    ),
                    Ok(None) => main.invoke_present_status("".into(), false),
                    Err(error) => {
                        crate::diagnostics::error("configuration export", &format!("{error:#}"));
                        set_main_status(
                            &main,
                            main.global::<I18n>().invoke_config_backup_failed(),
                            true,
                        );
                    }
                }
            },
        );
    });
}

fn wire_config_backup_selection(
    main: &MainWindow,
    pending: &Arc<Mutex<Option<PendingConfigBackup>>>,
) {
    let weak = main.as_weak();
    let pending_for_selection = Arc::clone(pending);
    main.on_select_configuration_import(move || {
        let Some(main) = weak.upgrade() else {
            return;
        };
        if !try_begin_main_operation(&main) {
            return;
        }
        let messages = main.global::<I18n>();
        let title = messages.invoke_config_backup_import_title().to_string();
        let accept = messages.invoke_config_backup_import_accept().to_string();
        let filter = messages.invoke_config_backup_filter().to_string();
        let weak = weak.clone();
        let pending = Arc::clone(&pending_for_selection);
        worker::run(
            "oksyd-config-preview",
            move || {
                let options = FileDialogOptions {
                    kind: FileDialogKind::Open,
                    title: &title,
                    accept_label: &accept,
                    filter_label: &filter,
                    mime_types: &["application/json"],
                    globs: &["*.oksyd-config"],
                    suggested_name: None,
                };
                pollster::block_on(choose_file(&options))
                    .and_then(|path| path.map(|path| config_backup::open(&path)).transpose())
            },
            move |result| {
                let Some(main) = weak.upgrade() else {
                    return;
                };
                main.set_busy(false);
                match result {
                    Ok(Some(backup)) => {
                        let preview = backup.preview();
                        pending
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .replace(backup);
                        main.set_config_import_favorites(
                            i32::try_from(preview.favorites).unwrap_or(i32::MAX),
                        );
                        main.set_config_import_application_preferences(
                            i32::try_from(preview.application_preferences).unwrap_or(i32::MAX),
                        );
                        main.set_config_import_local_paths(
                            i32::try_from(preview.local_paths).unwrap_or(i32::MAX),
                        );
                        main.set_config_import_unavailable_paths(
                            i32::try_from(preview.unavailable_paths).unwrap_or(i32::MAX),
                        );
                        main.set_config_import_error("".into());
                        main.set_show_config_import(true);
                    }
                    Ok(None) => main.invoke_present_status("".into(), false),
                    Err(error) => {
                        crate::diagnostics::warn(
                            "configuration import preview",
                            &format!("{error:#}"),
                        );
                        let messages = main.global::<I18n>();
                        let message = if error.is::<worker::WorkerFailure>() {
                            messages.invoke_config_backup_failed()
                        } else {
                            messages.invoke_config_backup_invalid()
                        };
                        set_main_status(&main, message, true);
                    }
                }
            },
        );
    });
}

fn wire_config_backup_import(
    main: &MainWindow,
    pending: &Arc<Mutex<Option<PendingConfigBackup>>>,
    dependencies: ConfigBackupDependencies<'_>,
) {
    let weak = main.as_weak();
    let pending = Arc::clone(pending);
    let windows = dependencies.windows.clone();
    let state = Arc::clone(dependencies.state);
    let totp = Arc::clone(dependencies.totp_repository);
    let preferences = Arc::clone(dependencies.preferences);
    let favorites = Arc::clone(dependencies.favorites_repository);
    let applications = Arc::clone(dependencies.application_preferences_repository);
    let file_index_watcher = Arc::clone(dependencies.file_index_watcher);
    let language_hook = Rc::clone(dependencies.language_change_hook);
    let hotkey_hook = Rc::clone(dependencies.hotkey_change_hook);
    main.on_confirm_configuration_import(move || {
        let Some(main) = weak.upgrade() else {
            return;
        };
        main.set_config_import_busy(true);
        main.set_config_import_error("".into());
        let result = try_apply_pending_configuration(
            &pending,
            &preferences,
            &favorites,
            &applications,
            (!main.get_system_shortcuts()).then_some(hotkey_hook.as_ref()),
            &i18n::activate,
            &|roots| file_index_watcher.configure(roots),
        );
        let ImportedConfiguration {
            preferences: imported,
            language_changed,
            kept_shortcuts,
        } = match result {
            Ok(imported) => imported,
            Err(error) => {
                crate::diagnostics::error("configuration import", &format!("{error:#}"));
                main.set_config_import_busy(false);
                main.set_config_import_error(main.global::<I18n>().invoke_config_backup_failed());
                return;
            }
        };

        let application_snapshot = applications.snapshot();
        {
            let mut state = state.lock_recover();
            state.favorites = favorites.snapshot();
            state.usage.set_enabled(imported.usage_ranking());
            state.apply_application_preferences(application_snapshot, None);
            state
                .clipboard
                .configure(imported.clipboard_history(), imported.clipboard_policy());
        }
        if let Some(panel) = windows.clipboard.upgrade() {
            panel.invoke_dismiss();
        }
        initialize_preferences(&main, &preferences);
        let theme = imported.theme().ui_index();
        main.global::<OksydTheme>().set_mode(theme);
        if let Some(launcher) = windows.launcher.upgrade() {
            launcher.global::<OksydTheme>().set_mode(theme);
        }
        if let Some(editor) = windows.screenshot_editor.upgrade() {
            editor.global::<OksydTheme>().set_mode(theme);
        }
        if language_changed {
            notify_language_change(&language_hook);
        }
        refresh_all(&windows, &state, &totp);
        main.set_config_import_busy(false);
        main.invoke_close_config_import();
        let messages = main.global::<I18n>();
        let status = if kept_shortcuts {
            messages.invoke_config_backup_kept_shortcuts()
        } else {
            messages.invoke_config_backup_imported()
        };
        set_main_status(&main, status, false);
    });
}

fn try_apply_pending_configuration(
    pending: &Mutex<Option<PendingConfigBackup>>,
    preferences: &Mutex<Preferences>,
    favorites: &FavoritesRepository,
    applications: &ApplicationPreferencesRepository,
    replace_hotkey: Option<&dyn Fn(ShortcutPreferences) -> anyhow::Result<()>>,
    activate_language: &dyn Fn(LanguagePreference) -> anyhow::Result<()>,
    configure_file_search: &dyn Fn(Vec<PathBuf>) -> anyhow::Result<()>,
) -> anyhow::Result<ImportedConfiguration> {
    let mut pending = pending
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let backup = pending
        .as_ref()
        .context("the configuration import confirmation expired")?;
    let previous = preferences
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    // A system-managed shortcut cannot be replaced by importing an app backup.
    let imported_hotkey = replace_hotkey.map_or(previous.shortcuts(), |_| backup.shortcuts());
    let kept_shortcuts = imported_hotkey != backup.shortcuts();
    let imported_language = backup.language_preference();
    let imported_file_roots = backup.active_file_search_roots();
    let previous_file_roots =
        active_file_search_roots(previous.file_search_enabled(), previous.file_search_roots());
    let hotkey_changed = imported_hotkey != previous.shortcuts();
    let language_changed = imported_language != previous.language();
    let file_search_changed = imported_file_roots != previous_file_roots;

    if hotkey_changed {
        replace_hotkey.context("the global shortcut service is unavailable")?(imported_hotkey)
            .context("failed to activate the imported global shortcut")?;
    }

    if language_changed && let Err(error) = activate_language(imported_language) {
        let rollback_errors = rollback_staged_runtime(
            &previous,
            language_changed,
            hotkey_changed,
            false,
            replace_hotkey,
            activate_language,
            configure_file_search,
        );
        return Err(import_failure(
            error.context("failed to activate the imported language"),
            &rollback_errors,
        ));
    }

    if file_search_changed && let Err(error) = configure_file_search(imported_file_roots) {
        let rollback_errors = rollback_staged_runtime(
            &previous,
            language_changed,
            hotkey_changed,
            false,
            replace_hotkey,
            activate_language,
            configure_file_search,
        );
        return Err(import_failure(
            error.context("the file index worker rejected the imported configuration"),
            &rollback_errors,
        ));
    }

    let persistence_result = backup.apply(
        &mut preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner),
        favorites,
        applications,
        imported_hotkey,
    );
    if let Err(error) = persistence_result {
        let rollback_errors = rollback_staged_runtime(
            &previous,
            language_changed,
            hotkey_changed,
            file_search_changed,
            replace_hotkey,
            activate_language,
            configure_file_search,
        );
        return Err(import_failure(
            error.context("failed to persist the imported configuration"),
            &rollback_errors,
        ));
    }

    let imported = preferences
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    pending.take();
    Ok(ImportedConfiguration {
        preferences: imported,
        language_changed,
        kept_shortcuts,
    })
}

fn rollback_staged_runtime(
    previous: &Preferences,
    language_changed: bool,
    hotkey_changed: bool,
    file_search_changed: bool,
    replace_hotkey: Option<&dyn Fn(ShortcutPreferences) -> anyhow::Result<()>>,
    activate_language: &dyn Fn(LanguagePreference) -> anyhow::Result<()>,
    configure_file_search: &dyn Fn(Vec<PathBuf>) -> anyhow::Result<()>,
) -> Vec<String> {
    let mut errors = Vec::new();
    if file_search_changed
        && let Err(error) = configure_file_search(active_file_search_roots(
            previous.file_search_enabled(),
            previous.file_search_roots(),
        ))
    {
        errors.push(format!("file index rollback failed: {error:#}"));
    }
    if language_changed && let Err(error) = activate_language(previous.language()) {
        errors.push(format!("language rollback failed: {error:#}"));
    }
    if hotkey_changed {
        match replace_hotkey {
            Some(replace_hotkey) => {
                if let Err(error) = replace_hotkey(previous.shortcuts()) {
                    errors.push(format!("global shortcut rollback failed: {error:#}"));
                }
            }
            None => errors.push("global shortcut rollback service is unavailable".to_owned()),
        }
    }
    errors
}

fn import_failure(error: anyhow::Error, rollback_errors: &[String]) -> anyhow::Error {
    if rollback_errors.is_empty() {
        error
    } else {
        anyhow!(
            "{error:#}; runtime rollback was incomplete: {}",
            rollback_errors.join("; ")
        )
    }
}

pub(super) fn wire(main: &MainWindow, dependencies: Dependencies<'_>) {
    let Dependencies {
        windows,
        state,
        totp_repository,
        preferences,
        favorites_repository,
        application_preferences_repository,
        file_index_watcher,
        language_change_hook,
        hotkey_change_hook,
    } = dependencies;
    initialize_preferences(main, preferences);
    wire_language(
        main,
        windows,
        state,
        totp_repository,
        preferences,
        language_change_hook,
    );
    wire_theme(main, windows, preferences);
    if !main.get_system_shortcuts() {
        wire_native_hotkey(main, preferences, hotkey_change_hook);
    }
    wire_shell(main, preferences);
    wire_clipboard(main, windows, state, totp_repository, preferences);
    wire_file_search(main, preferences, file_index_watcher);
    wire_usage(main, windows, state, totp_repository, preferences);
    wire_config_backup(
        main,
        ConfigBackupDependencies {
            windows,
            state,
            totp_repository,
            preferences,
            favorites_repository,
            application_preferences_repository,
            file_index_watcher,
            language_change_hook,
            hotkey_change_hook,
        },
    );
    wire_diagnostics(main);
    wire_autostart(main);
    wire_firefox(main);
}

fn wire_diagnostics(main: &MainWindow) {
    let weak = main.as_weak();
    main.on_copy_diagnostics(move || {
        let result = (|| -> anyhow::Result<()> {
            let mut clipboard =
                arboard::Clipboard::new().context("failed to access the system clipboard")?;
            clipboard
                .set_text(crate::diagnostics::summary())
                .context("failed to copy the diagnostic summary")
        })();
        if let Some(main) = weak.upgrade() {
            match result {
                Ok(()) => set_main_status(
                    &main,
                    main.global::<I18n>().invoke_diagnostics_copied(),
                    false,
                ),
                Err(error) => {
                    crate::diagnostics::error("diagnostics copy", &format!("{error:#}"));
                    set_main_status(
                        &main,
                        main.global::<I18n>().invoke_diagnostics_action_failed(),
                        true,
                    );
                }
            }
        }
    });

    let weak = main.as_weak();
    main.on_open_diagnostics(move || {
        let result = crate::diagnostics::open_directory();
        if let Some(main) = weak.upgrade() {
            match result {
                Ok(()) => set_main_status(
                    &main,
                    main.global::<I18n>().invoke_diagnostics_opened(),
                    false,
                ),
                Err(error) => {
                    crate::diagnostics::error("diagnostics directory", &format!("{error:#}"));
                    set_main_status(
                        &main,
                        main.global::<I18n>().invoke_diagnostics_action_failed(),
                        true,
                    );
                }
            }
        }
    });

    let weak = main.as_weak();
    main.on_clear_diagnostics(move || {
        let result = crate::diagnostics::clear();
        if let Some(main) = weak.upgrade() {
            match result {
                Ok(()) => set_main_status(
                    &main,
                    main.global::<I18n>().invoke_diagnostics_cleared(),
                    false,
                ),
                Err(error) => {
                    crate::diagnostics::error("diagnostics clear", &format!("{error:#}"));
                    set_main_status(
                        &main,
                        main.global::<I18n>().invoke_diagnostics_action_failed(),
                        true,
                    );
                }
            }
        }
    });
}

fn initialize_preferences(main: &MainWindow, preferences: &Mutex<Preferences>) {
    let preferences = preferences
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    main.set_language_preference(preferences.language().ui_index());
    main.set_theme_preference(preferences.theme().ui_index());
    let shell_executable = preferences
        .shell_executable()
        .map_or_else(String::new, |path| path.to_string_lossy().into_owned());
    main.set_shell_executable(shell_executable.clone().into());
    main.set_shell_saved_executable(shell_executable.into());
    main.set_shell_timeout_seconds(
        i32::try_from(preferences.shell_timeout_seconds()).unwrap_or(30),
    );
    main.set_clipboard_clear_preference(preferences.clipboard_clear().ui_index());
    main.set_clipboard_history_enabled(preferences.clipboard_history());
    display_clipboard_policy(main, preferences.clipboard_policy());
    main.set_file_search_enabled(preferences.file_search_enabled());
    main.set_file_search_root_count(
        i32::try_from(preferences.file_search_roots().len()).unwrap_or(i32::MAX),
    );
    main.set_usage_ranking(preferences.usage_ranking());
}

fn wire_theme(main: &MainWindow, windows: &UiHandles, preferences: &Arc<Mutex<Preferences>>) {
    let weak = main.as_weak();
    let windows = windows.clone();
    let preferences = Arc::clone(preferences);
    main.on_set_theme(move |index| {
        let Some(theme) = ThemePreference::from_ui_index(index) else {
            return;
        };
        let previous = preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .theme();
        if theme == previous {
            return;
        }
        let result = preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .save_theme(theme);
        let Some(main) = weak.upgrade() else {
            return;
        };
        if let Err(error) = result {
            crate::diagnostics::error("theme preference save", &format!("{error:#}"));
            main.set_theme_preference(previous.ui_index());
            set_main_status(
                &main,
                main.global::<I18n>().invoke_setting_save_failed(),
                true,
            );
            return;
        }
        main.set_theme_preference(index);
        main.global::<OksydTheme>().set_mode(index);
        if let Some(launcher) = windows.launcher.upgrade() {
            launcher.global::<OksydTheme>().set_mode(index);
        }
        if let Some(editor) = windows.screenshot_editor.upgrade() {
            editor.global::<OksydTheme>().set_mode(index);
        }
        set_main_status(&main, main.global::<I18n>().invoke_setting_saved(), false);
    });
}

pub(super) fn install_hotkeys(
    main: &MainWindow,
    launcher: &LauncherWindow,
    preferences: &Arc<Mutex<Preferences>>,
) -> HotkeyChangeHook {
    let service = HotkeyService::install(main, launcher, preferences).unwrap_or_else(|error| {
        crate::diagnostics::error("global shortcut setup", &format!("{error:#}"));
        main.set_hotkey_error(true);
        main.set_clipboard_shortcut_error(true);
        main.set_screenshot_shortcut_error(
            preferences.lock_recover().shortcuts().screenshot.is_some(),
        );
        main.set_hotkey_status(main.global::<I18n>().invoke_hotkey_unavailable());
        launcher.invoke_present_status(launcher.global::<I18n>().invoke_hotkey_unavailable(), true);
        HotkeyService::default()
    });
    let service = RefCell::new(service);
    let main = main.as_weak();
    let launcher = launcher.as_weak();
    Rc::new(move |next| {
        let main = main.upgrade().context("the main window is unavailable")?;
        let launcher = launcher
            .upgrade()
            .context("the quick launcher is unavailable")?;
        service
            .try_borrow_mut()
            .context("a shortcut change is already in progress")?
            .replace(&main, &launcher, next)
    })
}

fn wire_native_hotkey(
    main: &MainWindow,
    preferences: &Arc<Mutex<Preferences>>,
    hotkey_change_hook: &HotkeyChangeHook,
) {
    let weak = main.as_weak();
    let prefs = Arc::clone(preferences);
    let hook = Rc::clone(hotkey_change_hook);
    main.on_disable_screenshot_shortcut(move || {
        let Some(main) = weak.upgrade() else { return };
        save_native_shortcut(&main, &prefs, &hook, ShortcutTarget::Screenshot, None);
    });

    let weak = main.as_weak();
    let preferences = Arc::clone(preferences);
    let hook = Rc::clone(hotkey_change_hook);
    main.on_set_hotkey(move |target, key, control, alt, shift, super_key| {
        let Some(main) = weak.upgrade() else { return };
        let Some(hotkey) =
            HotkeyPreference::from_ui_event(key.as_str(), [control, alt, shift, super_key])
        else {
            set_main_status(&main, main.global::<I18n>().invoke_shortcut_invalid(), true);
            return;
        };
        save_native_shortcut(&main, &preferences, &hook, target, Some(hotkey));
    });
}

fn save_native_shortcut(
    main: &MainWindow,
    preferences: &Mutex<Preferences>,
    hook: &HotkeyChangeHook,
    target: ShortcutTarget,
    hotkey: Option<HotkeyPreference>,
) {
    let previous = preferences.lock_recover().shortcuts();
    let mut next = previous;
    match (target, hotkey) {
        (ShortcutTarget::Launcher, Some(key)) => next.launcher = key,
        (ShortcutTarget::Clipboard, Some(key)) => next.clipboard = key,
        (ShortcutTarget::Screenshot, key) => next.screenshot = key,
        (_, None) => return,
    }
    let status = || match target {
        ShortcutTarget::Launcher => (main.get_hotkey_error(), main.get_hotkey_display()),
        ShortcutTarget::Clipboard => (
            main.get_clipboard_shortcut_error(),
            main.get_clipboard_shortcut(),
        ),
        ShortcutTarget::Screenshot => (
            main.get_screenshot_shortcut_error(),
            main.get_screenshot_shortcut(),
        ),
    };
    if next == previous {
        let (unavailable, displayed) = status();
        if !unavailable
            && displayed.as_str() == hotkey.map_or_default(HotkeyPreference::display_name)
        {
            return;
        }
    }
    let messages = main.global::<I18n>();
    if next.validate().is_err() {
        set_main_status(main, messages.invoke_shortcut_conflict(), true);
        return;
    }
    if let Err(error) = hook(next) {
        crate::diagnostics::error("global shortcut change", &format!("{error:#}"));
        set_main_status(main, messages.invoke_shortcut_change_failed(), true);
        return;
    }

    // Retrying a failed binding does not change preferences. Other actions may
    // have recovered even if this one is still held by the desktop.
    if next == previous {
        let (unavailable, _) = status();
        if unavailable {
            set_main_status(main, messages.invoke_shortcut_change_failed(), true);
        } else {
            set_main_status(main, messages.invoke_setting_saved(), false);
        }
        return;
    }

    let save_result = preferences.lock_recover().save_shortcuts(next);
    if let Err(error) = save_result {
        crate::diagnostics::error("global shortcut preference save", &format!("{error:#}"));
        if let Err(rollback_error) = hook(previous) {
            crate::diagnostics::error("global shortcut rollback", &format!("{rollback_error:#}"));
        }
        set_main_status(main, messages.invoke_setting_save_failed(), true);
        return;
    }
    set_main_status(main, messages.invoke_setting_saved(), false);
}

fn stored_shell_timeout(preferences: &Mutex<Preferences>) -> u32 {
    preferences
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .shell_timeout_seconds()
}

fn persist_shell_executable(
    preferences: &Mutex<Preferences>,
    executable: &str,
) -> anyhow::Result<String> {
    let executable = executable.trim();
    let path = (!executable.is_empty()).then(|| PathBuf::from(executable));
    let mut preferences = preferences
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let timeout = preferences.shell_timeout_seconds();
    preferences.save_shell(path, timeout)?;
    Ok(executable.to_owned())
}

fn persist_shell_timeout(
    preferences: &Mutex<Preferences>,
    timeout_seconds: i32,
) -> anyhow::Result<u32> {
    let timeout_seconds = u32::try_from(timeout_seconds).context("invalid shell timeout")?;
    let mut preferences = preferences
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let executable = preferences.shell_executable().map(ToOwned::to_owned);
    preferences.save_shell(executable, timeout_seconds)?;
    Ok(timeout_seconds)
}

fn wire_shell(main: &MainWindow, preferences: &Arc<Mutex<Preferences>>) {
    let weak = main.as_weak();
    let executable_preferences = Arc::clone(preferences);
    main.on_save_shell_executable(move |executable| {
        let result = persist_shell_executable(&executable_preferences, executable.as_str());
        let Some(main) = weak.upgrade() else {
            return;
        };
        match result {
            Ok(executable) => {
                main.set_shell_executable(executable.clone().into());
                main.set_shell_saved_executable(executable.into());
                set_main_status(&main, main.global::<I18n>().invoke_setting_saved(), false);
            }
            Err(error) => {
                crate::diagnostics::error("shell executable save", &format!("{error:#}"));
                set_main_status(
                    &main,
                    main.global::<I18n>().invoke_setting_save_failed(),
                    true,
                );
            }
        }
    });

    let weak = main.as_weak();
    let timeout_preferences = Arc::clone(preferences);
    main.on_set_shell_timeout(move |timeout_seconds| {
        let previous_timeout = stored_shell_timeout(&timeout_preferences);
        if u32::try_from(timeout_seconds).is_ok_and(|timeout| timeout == previous_timeout) {
            return;
        }
        let result = persist_shell_timeout(&timeout_preferences, timeout_seconds);
        let Some(main) = weak.upgrade() else {
            return;
        };
        match result {
            Ok(timeout_seconds) => {
                main.set_shell_timeout_seconds(i32::try_from(timeout_seconds).unwrap_or(30));
                set_main_status(&main, main.global::<I18n>().invoke_setting_saved(), false);
            }
            Err(error) => {
                crate::diagnostics::error("shell timeout save", &format!("{error:#}"));
                main.set_shell_timeout_seconds(i32::try_from(previous_timeout).unwrap_or(30));
                set_main_status(
                    &main,
                    main.global::<I18n>().invoke_setting_save_failed(),
                    true,
                );
            }
        }
    });
}

fn wire_clipboard_clear_time(main: &MainWindow, preferences: &Arc<Mutex<Preferences>>) {
    let weak = main.as_weak();
    let clear_preferences = Arc::clone(preferences);
    main.on_set_clipboard_clear(move |index| {
        let Some(clear) = ClipboardClearPreference::from_ui_index(index) else {
            return;
        };
        let previous = clear_preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clipboard_clear();
        let result = clear_preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .save_clipboard_clear(clear);
        let Some(main) = weak.upgrade() else {
            return;
        };
        match result {
            Ok(()) => {
                main.set_clipboard_clear_preference(index);
                set_main_status(&main, main.global::<I18n>().invoke_setting_saved(), false);
            }
            Err(error) => {
                crate::diagnostics::error("clipboard preference save", &format!("{error:#}"));
                main.set_clipboard_clear_preference(previous.ui_index());
                set_main_status(
                    &main,
                    main.global::<I18n>().invoke_setting_save_failed(),
                    true,
                );
            }
        }
    });
}

fn display_clipboard_policy(main: &MainWindow, policy: ClipboardPolicy) {
    main.set_clipboard_persistent(policy.persistent);
    main.set_clipboard_retention(policy.retention_index());
    main.set_clipboard_limit(policy.limit_index());
}

enum ClipboardChange {
    Enabled(bool),
    Persistent(bool),
    Retention(i32),
    Limit(i32),
}

impl ClipboardChange {
    fn save(self, preferences: &mut Preferences) -> anyhow::Result<()> {
        let mut policy = preferences.clipboard_policy();
        match self {
            Self::Enabled(enabled) => return preferences.save_clipboard_history(enabled),
            Self::Persistent(enabled) => policy.persistent = enabled,
            Self::Retention(index) => {
                policy = policy
                    .with_retention(index)
                    .context("invalid clipboard retention")?;
            }
            Self::Limit(index) => {
                policy = policy
                    .with_limit(index)
                    .context("invalid clipboard limit")?;
            }
        }
        preferences.save_clipboard_policy(policy)
    }
}

fn wire_clipboard(
    main: &MainWindow,
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
    preferences: &Arc<Mutex<Preferences>>,
) {
    wire_clipboard_clear_time(main, preferences);
    let weak = main.as_weak();
    let state = Arc::clone(state);
    let history = Arc::clone(&state.lock_recover().clipboard);
    let launcher = windows.launcher.clone();
    let panel = windows.clipboard.clone();
    let totp = Arc::clone(totp_repository);
    let refresh_history = move || {
        if let Some(panel) = panel.upgrade()
            && panel.window().is_visible()
        {
            panel.invoke_refresh();
        }
        let query = state.lock_recover().query.clone();
        if matches!(
            crate::search::Query::parse(&query),
            crate::search::Query::Clipboard(_)
        ) && let Some(launcher) = launcher.upgrade()
        {
            super::launcher::refresh(&launcher, &state, &totp, &query);
        }
    };
    let refresh = refresh_history.clone();
    let target = Arc::clone(&history);
    let clear_preferences = Arc::clone(preferences);
    let preferences = Arc::clone(preferences);
    let apply = move |change: ClipboardChange| {
        let Some(main) = weak.upgrade() else { return };
        let mut prefs = preferences.lock_recover();
        let result = change.save(&mut prefs);
        let enabled = prefs.clipboard_history();
        let policy = prefs.clipboard_policy();
        drop(prefs);
        main.set_clipboard_history_enabled(enabled);
        display_clipboard_policy(&main, policy);
        if let Err(error) = result {
            crate::diagnostics::error("clipboard preference save", &format!("{error:#}"));
            set_main_status(
                &main,
                main.global::<I18n>().invoke_setting_save_failed(),
                true,
            );
            return;
        }
        target.configure(enabled, policy);
        refresh();
        set_main_status(&main, main.global::<I18n>().invoke_setting_saved(), false);
    };
    let update = apply.clone();
    main.on_set_clipboard_history(move |enabled| update(ClipboardChange::Enabled(enabled)));
    let update = apply.clone();
    main.on_set_clipboard_persistent(move |enabled| update(ClipboardChange::Persistent(enabled)));
    let update = apply.clone();
    main.on_set_clipboard_retention(move |index| update(ClipboardChange::Retention(index)));
    main.on_set_clipboard_limit(move |index| apply(ClipboardChange::Limit(index)));
    let retry = Arc::clone(&history);
    main.on_retry_clipboard_storage(move || retry.retry_storage());

    let weak = main.as_weak();
    main.on_clear_clipboard_history(move || {
        let Some(main) = weak.upgrade() else { return };
        let mut prefs = clear_preferences.lock_recover();
        let persistent = prefs.clipboard_policy().persistent;
        if persistent && let Err(error) = prefs.save_clipboard_erase_pending(true) {
            drop(prefs);
            crate::diagnostics::error("clipboard clear request", &format!("{error:#}"));
            set_main_status(
                &main,
                main.global::<I18n>().invoke_setting_save_failed(),
                true,
            );
            return;
        }
        drop(prefs);
        history.clear();
        refresh_history();
        if !persistent {
            set_main_status(
                &main,
                main.global::<I18n>().invoke_clipboard_history_cleared(),
                false,
            );
        }
    });
}

fn wire_file_search(
    main: &MainWindow,
    preferences: &Arc<Mutex<Preferences>>,
    watcher: &Arc<FileIndexWatcher>,
) {
    wire_file_search_toggle(main, preferences, watcher);
    wire_file_search_root_chooser(main, preferences, watcher);
    wire_file_search_root_clear(main, preferences, watcher);
}

fn try_save_file_search_configuration(
    preferences: &Mutex<Preferences>,
    enabled: bool,
    roots: Vec<PathBuf>,
    configure: &dyn Fn(Vec<PathBuf>) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let previous = preferences
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    configure(active_file_search_roots(enabled, &roots))
        .context("the file index worker rejected the configuration")?;
    let persistence_result = preferences
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .save_file_search(enabled, roots);
    if let Err(error) = persistence_result {
        let rollback = configure(active_file_search_roots(
            previous.file_search_enabled(),
            previous.file_search_roots(),
        ));
        return match rollback {
            Ok(()) => Err(error).context("failed to persist the file search configuration"),
            Err(rollback) => Err(anyhow!(
                "failed to persist the file search configuration: {error:#}; \
                 file index rollback failed: {rollback:#}"
            )),
        };
    }
    Ok(())
}

fn active_file_search_roots(enabled: bool, roots: &[PathBuf]) -> Vec<PathBuf> {
    if enabled { roots.to_vec() } else { Vec::new() }
}

fn wire_file_search_toggle(
    main: &MainWindow,
    preferences: &Arc<Mutex<Preferences>>,
    watcher: &Arc<FileIndexWatcher>,
) {
    let weak = main.as_weak();
    let preferences_for_toggle = Arc::clone(preferences);
    let watcher_for_toggle = Arc::clone(watcher);
    main.on_set_file_search(move |enabled| {
        let (previous, roots) = {
            let preferences = preferences_for_toggle
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            (
                preferences.file_search_enabled(),
                preferences.file_search_roots().to_vec(),
            )
        };
        if enabled == previous {
            return;
        }
        if enabled && roots.is_empty() {
            if let Some(main) = weak.upgrade() {
                main.set_file_search_enabled(false);
            }
            choose_file_search_roots(
                weak.clone(),
                Arc::clone(&preferences_for_toggle),
                Arc::clone(&watcher_for_toggle),
            );
            return;
        }
        let result = try_save_file_search_configuration(
            &preferences_for_toggle,
            enabled,
            roots.clone(),
            &|roots| watcher_for_toggle.configure(roots),
        );
        let Some(main) = weak.upgrade() else {
            return;
        };
        if result.is_ok() {
            main.set_file_search_enabled(enabled);
            set_main_status(&main, main.global::<I18n>().invoke_setting_saved(), false);
        } else {
            crate::diagnostics::error(
                "file search configuration",
                "failed to commit file search settings",
            );
            main.set_file_search_enabled(previous);
            set_main_status(
                &main,
                main.global::<I18n>().invoke_setting_save_failed(),
                true,
            );
        }
    });
}

fn wire_file_search_root_chooser(
    main: &MainWindow,
    preferences: &Arc<Mutex<Preferences>>,
    watcher: &Arc<FileIndexWatcher>,
) {
    let weak = main.as_weak();
    let preferences_for_choose = Arc::clone(preferences);
    let watcher_for_choose = Arc::clone(watcher);
    main.on_choose_file_search_roots(move || {
        choose_file_search_roots(
            weak.clone(),
            Arc::clone(&preferences_for_choose),
            Arc::clone(&watcher_for_choose),
        );
    });
}

fn wire_file_search_root_clear(
    main: &MainWindow,
    preferences: &Arc<Mutex<Preferences>>,
    watcher: &Arc<FileIndexWatcher>,
) {
    let weak = main.as_weak();
    let preferences = Arc::clone(preferences);
    let watcher = Arc::clone(watcher);
    main.on_clear_file_search_roots(move || {
        let result =
            try_save_file_search_configuration(&preferences, false, Vec::new(), &|roots| {
                watcher.configure(roots)
            });
        let Some(main) = weak.upgrade() else {
            return;
        };
        if result.is_ok() {
            main.set_file_search_enabled(false);
            main.set_file_search_root_count(0);
            set_main_status(&main, main.global::<I18n>().invoke_setting_saved(), false);
        } else {
            crate::diagnostics::error(
                "file search configuration",
                "failed to clear file search settings",
            );
            set_main_status(
                &main,
                main.global::<I18n>().invoke_setting_save_failed(),
                true,
            );
        }
    });
}

fn choose_file_search_roots(
    weak: slint::Weak<MainWindow>,
    preferences: Arc<Mutex<Preferences>>,
    watcher: Arc<FileIndexWatcher>,
) {
    let Some(main) = weak.upgrade() else {
        return;
    };
    if !try_begin_main_operation(&main) {
        return;
    }
    let title = main.global::<I18n>().invoke_file_search_dialog_title();
    let accept = main.global::<I18n>().invoke_file_search_dialog_accept();
    worker::run(
        "oksyd-file-roots",
        move || pollster::block_on(select_file_search_roots(&title, &accept)),
        move |selected| {
            let Some(main) = weak.upgrade() else { return };
            main.set_busy(false);
            match selected {
                Ok(Some(roots)) => {
                    if let Ok(roots) = validate_roots(roots) {
                        let result = try_save_file_search_configuration(
                            &preferences,
                            true,
                            roots.clone(),
                            &|roots| watcher.configure(roots),
                        );
                        if result.is_ok() {
                            main.set_file_search_enabled(true);
                            main.set_file_search_root_count(
                                i32::try_from(roots.len()).unwrap_or(i32::MAX),
                            );
                            set_main_status(
                                &main,
                                main.global::<I18n>().invoke_setting_saved(),
                                false,
                            );
                        } else {
                            crate::diagnostics::error(
                                "file search configuration",
                                "failed to commit selected file search roots",
                            );
                            set_main_status(
                                &main,
                                main.global::<I18n>().invoke_setting_save_failed(),
                                true,
                            );
                        }
                    } else {
                        crate::diagnostics::error(
                            "file search roots validation",
                            "the selected file search roots are invalid",
                        );
                        set_main_status(
                            &main,
                            main.global::<I18n>().invoke_file_search_invalid_roots(),
                            true,
                        );
                    }
                }
                Ok(None) => main.invoke_present_status("".into(), false),
                Err(error) => {
                    crate::diagnostics::error("file search folder chooser", &format!("{error:#}"));
                    set_main_status(
                        &main,
                        main.global::<I18n>().invoke_file_search_dialog_failed(),
                        true,
                    );
                }
            }
        },
    );
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn select_file_search_roots(
    title: &str,
    accept: &str,
) -> anyhow::Result<Option<Vec<PathBuf>>> {
    use ashpd::{
        Error as PortalError,
        desktop::{ResponseError, file_chooser::SelectedFiles},
    };

    let request = SelectedFiles::open_file()
        .title(title)
        .accept_label(accept)
        .modal(false)
        .multiple(true)
        .directory(true)
        .send()
        .await
        .context("failed to open the desktop folder chooser")?;
    let response = match request.response() {
        Ok(response) => response,
        Err(PortalError::Response(ResponseError::Cancelled)) => return Ok(None),
        Err(error) => return Err(error).context("the desktop folder chooser failed"),
    };
    response
        .uris()
        .iter()
        .map(|uri| {
            url::Url::parse(uri.as_str())
                .context("the folder chooser returned an invalid URI")?
                .to_file_path()
                .map_err(|()| anyhow::anyhow!("the folder chooser returned a non-file URI"))
        })
        .collect::<anyhow::Result<Vec<_>>>()
        .map(Some)
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
async fn select_file_search_roots(
    _title: &str,
    _accept: &str,
) -> anyhow::Result<Option<Vec<PathBuf>>> {
    anyhow::bail!("folder selection is not supported on this platform")
}

fn wire_usage(
    main: &MainWindow,
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
    preferences: &Arc<Mutex<Preferences>>,
) {
    let weak = main.as_weak();
    let windows_for_toggle = windows.clone();
    let state_for_toggle = Arc::clone(state);
    let totp_for_toggle = Arc::clone(totp_repository);
    let preferences = Arc::clone(preferences);
    main.on_set_usage_ranking(move |enabled| {
        let previous = preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .usage_ranking();
        let result = preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .save_usage_ranking(enabled);
        let Some(main) = weak.upgrade() else {
            return;
        };
        match result {
            Ok(()) => {
                state_for_toggle
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .usage
                    .set_enabled(enabled);
                main.set_usage_ranking(enabled);
                refresh_all(&windows_for_toggle, &state_for_toggle, &totp_for_toggle);
                set_main_status(&main, main.global::<I18n>().invoke_setting_saved(), false);
            }
            Err(error) => {
                crate::diagnostics::error("usage ranking preference save", &format!("{error:#}"));
                main.set_usage_ranking(previous);
                set_main_status(
                    &main,
                    main.global::<I18n>().invoke_setting_save_failed(),
                    true,
                );
            }
        }
    });

    let weak = main.as_weak();
    let windows = windows.clone();
    let state = Arc::clone(state);
    let totp_repository = Arc::clone(totp_repository);
    let usage_repository = state.lock_recover().usage.clone();
    main.on_clear_usage(move || {
        let result = usage_repository.clear();
        let Some(main) = weak.upgrade() else {
            return;
        };
        match result {
            Ok(()) => {
                refresh_all(&windows, &state, &totp_repository);
                set_main_status(
                    &main,
                    main.global::<I18n>().invoke_usage_history_cleared(),
                    false,
                );
            }
            Err(error) => {
                crate::diagnostics::error("usage history clear", &format!("{error:#}"));
                set_main_status(
                    &main,
                    main.global::<I18n>().invoke_usage_history_clear_failed(),
                    true,
                );
            }
        }
    });
}

fn notify_language_change(hook: &LanguageChangeHook) {
    // A native surface may replace its own handler during a refresh.
    let refresh = hook.borrow().clone();
    if let Some(refresh) = refresh {
        refresh();
    }
}

fn wire_language(
    main: &MainWindow,
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
    preferences: &Arc<Mutex<Preferences>>,
    language_change_hook: &LanguageChangeHook,
) {
    let current = preferences
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .language();
    main.set_language_preference(current.ui_index());

    let weak = main.as_weak();
    let windows = windows.clone();
    let state = Arc::clone(state);
    let totp_repository = Arc::clone(totp_repository);
    let preferences = Arc::clone(preferences);
    let language_change_hook = Rc::clone(language_change_hook);
    main.on_set_language(move |index| {
        let Some(language) = LanguagePreference::from_ui_index(index) else {
            return;
        };
        let previous = preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .language();
        if language == previous {
            return;
        }
        if let Err(error) = i18n::activate(language) {
            crate::diagnostics::error("language selection", &format!("{error:#}"));
            if let Some(main) = weak.upgrade() {
                let message = main.global::<I18n>().invoke_language_change_failed();
                set_main_status(&main, message, true);
            }
            return;
        }

        let save_result = preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .save_language(language);
        if let Err(error) = save_result {
            let _ = i18n::activate(previous);
            crate::diagnostics::error("language preference save", &format!("{error:#}"));
            if let Some(main) = weak.upgrade() {
                main.set_language_preference(previous.ui_index());
                let message = main.global::<I18n>().invoke_language_change_failed();
                set_main_status(&main, message, true);
            }
            return;
        }

        if let Some(main) = weak.upgrade() {
            main.set_language_preference(language.ui_index());
            let messages = main.global::<I18n>();
            main.set_hotkey_status(if main.get_hotkey_error() {
                messages.invoke_hotkey_unavailable()
            } else {
                messages.invoke_hotkey_ready()
            });
            main.set_tray_status(if main.get_tray_connected() {
                messages.invoke_tray_connected()
            } else {
                messages.invoke_tray_unavailable()
            });
            refresh_firefox(&main);
            set_main_status(&main, messages.invoke_language_changed(), false);
        }
        notify_language_change(&language_change_hook);
        refresh_all(&windows, &state, &totp_repository);
    });
}

fn wire_autostart(main: &MainWindow) {
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let weak = main.as_weak();
        main.on_set_autostart(move |enabled| {
            let result = crate::platform::autostart::set_enabled(enabled);
            if let Some(main) = weak.upgrade() {
                match result {
                    Ok(()) => {
                        main.set_autostart_enabled(enabled);
                        let message = main.global::<I18n>().invoke_autostart_enabled(enabled);
                        set_main_status(&main, message, false);
                    }
                    Err(error) => {
                        crate::diagnostics::error("autostart update", &format!("{error:#}"));
                        let actual = crate::platform::autostart::is_enabled().unwrap_or(!enabled);
                        main.set_autostart_enabled(actual);
                        let message = main.global::<I18n>().invoke_autostart_update_failed();
                        set_main_status(&main, message, true);
                    }
                }
            }
        });
    }

    #[cfg(not(all(unix, not(target_os = "macos"))))]
    {
        let weak = main.as_weak();
        main.on_set_autostart(move |_| {
            if let Some(main) = weak.upgrade() {
                let message = main.global::<I18n>().invoke_autostart_unsupported();
                set_main_status(&main, message, true);
            }
        });
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    match crate::platform::autostart::is_enabled() {
        Ok(enabled) => main.set_autostart_enabled(enabled),
        Err(error) => set_main_status(
            main,
            {
                crate::diagnostics::warn("autostart state read", &format!("{error:#}"));
                main.global::<I18n>().invoke_autostart_read_failed()
            },
            true,
        ),
    }
}

fn wire_firefox(main: &MainWindow) {
    refresh_firefox(main);
    let weak = main.as_weak();
    main.on_configure_firefox(move || {
        let result = crate::passkeys::firefox::install_for_current_build();
        if let Some(main) = weak.upgrade() {
            match result {
                Ok(_) => {
                    refresh_firefox(&main);
                    let message = main.global::<I18n>().invoke_firefox_configured();
                    set_main_status(&main, message, false);
                }
                Err(error) => {
                    crate::diagnostics::error("Firefox integration setup", &format!("{error:#}"));
                    main.set_firefox_integration_ready(false);
                    let messages = main.global::<I18n>();
                    main.set_firefox_integration_status(
                        messages.invoke_firefox_configuration_failed(),
                    );
                    set_main_status(&main, messages.invoke_firefox_configuration_failed(), true);
                }
            }
        }
    });
}

fn refresh_firefox(main: &MainWindow) {
    match crate::passkeys::firefox::status() {
        Ok(status) => {
            let ready = status.native_host_available && status.manifest_installed;
            main.set_firefox_integration_ready(ready);
            let messages = main.global::<I18n>();
            main.set_firefox_integration_status(if ready {
                messages.invoke_firefox_ready()
            } else if !status.native_host_available {
                messages.invoke_firefox_native_host_missing()
            } else {
                messages.invoke_firefox_not_configured()
            });
        }
        Err(error) => {
            crate::diagnostics::warn("Firefox integration check", &format!("{error:#}"));
            main.set_firefox_integration_ready(false);
            main.set_firefox_integration_status(
                main.global::<I18n>().invoke_firefox_check_failed(),
            );
        }
    }
    main.set_passkey_vault_created(
        crate::passkeys::vault::default_vault_path().is_ok_and(|path| path.is_file()),
    );
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        fs,
        path::PathBuf,
        rc::Rc,
        sync::{Arc, Mutex},
    };

    use crate::{
        application_preferences::ApplicationPreferencesRepository,
        config_backup::{self, PendingConfigBackup},
        favorites::FavoritesRepository,
        i18n::{
            HotkeyPreference, LanguagePreference, Preferences, ShortcutPreferences, ThemePreference,
        },
        ui::{MainWindow, ShortcutTarget},
    };

    use super::{
        HotkeyChangeHook, LanguageChangeHook, notify_language_change, persist_shell_executable,
        persist_shell_timeout, try_apply_pending_configuration, try_save_file_search_configuration,
        wire_native_hotkey,
    };

    #[test]
    fn screenshot_recording_and_disable_share_validation_and_rollback() {
        let _runtime = slint_snapshot::SnapshotRuntime::new().unwrap();
        let main = MainWindow::new().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prefs.json");
        let prefs = Arc::new(Mutex::new(Preferences::test_defaults(path.clone())));
        let changes = Rc::new(RefCell::new(Vec::new()));
        let calls = Rc::clone(&changes);
        let hook: HotkeyChangeHook = Rc::new(move |shortcuts| {
            calls.borrow_mut().push(shortcuts);
            Ok(())
        });
        wire_native_hotkey(&main, &prefs, &hook);
        let target = ShortcutTarget::Screenshot;
        main.invoke_set_hotkey(target, " ".into(), false, true, false, false);
        assert!(changes.borrow().is_empty());

        main.set_screenshot_shortcut_error(true);
        main.invoke_set_hotkey(target, "S".into(), false, false, true, true);
        assert!(main.get_status_error());
        assert!(!path.exists());
        assert_eq!(changes.take(), [ShortcutPreferences::default()]);
        main.set_screenshot_shortcut_error(false);

        main.invoke_disable_screenshot_shortcut();
        let disabled = ShortcutPreferences {
            screenshot: None,
            ..ShortcutPreferences::default()
        };
        assert_eq!(prefs.lock().unwrap().shortcuts(), disabled);
        main.invoke_set_hotkey(target, " ".into(), true, false, false, false);
        let rebound = ShortcutPreferences {
            screenshot: Some(HotkeyPreference::ControlSpace),
            ..disabled
        };
        assert_eq!(prefs.lock().unwrap().shortcuts(), rebound);

        // Make persistence fail after the runtime successfully unbinds the key.
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        main.invoke_disable_screenshot_shortcut();
        assert_eq!(prefs.lock().unwrap().shortcuts(), rebound);
        assert_eq!(*changes.borrow(), [disabled, rebound, disabled, rebound]);
    }

    #[test]
    fn language_refresh_can_replace_its_own_handler() {
        let hook = LanguageChangeHook::default();
        let next = Rc::clone(&hook);
        let refreshed = Rc::new(Cell::new(false));
        let marker = Rc::clone(&refreshed);
        hook.replace(Some(Rc::new(move || {
            let marker = Rc::clone(&marker);
            next.replace(Some(Rc::new(move || marker.set(true))));
        })));

        notify_language_change(&hook);
        assert!(!refreshed.get());
        notify_language_change(&hook);
        assert!(refreshed.get());
    }

    struct ImportFixture {
        directory: PathBuf,
        preferences_path: PathBuf,
        preferences: std::sync::Mutex<Preferences>,
        favorites: FavoritesRepository,
        applications: ApplicationPreferencesRepository,
        pending: std::sync::Mutex<Option<PendingConfigBackup>>,
    }

    impl ImportFixture {
        fn new() -> Self {
            let directory = std::env::temp_dir().join(format!(
                "oksyd-settings-import-test-{}",
                uuid::Uuid::new_v4()
            ));
            fs::create_dir_all(&directory).unwrap();

            let preferences_path = directory.join("current-preferences.json");
            let mut preferences = Preferences::test_defaults(preferences_path.clone());
            preferences
                .save_language(LanguagePreference::English)
                .unwrap();
            preferences.save_theme(ThemePreference::Light).unwrap();
            preferences.save_hotkey(HotkeyPreference::AltSpace).unwrap();
            let favorites =
                FavoritesRepository::test_repository(directory.join("current-favorites.json"));
            favorites.toggle("desktop:current.desktop").unwrap();
            let applications = ApplicationPreferencesRepository::test_repository(
                directory.join("current-applications.json"),
            );
            applications
                .set("desktop:current.desktop", "Current", "", false, &[], None)
                .unwrap();

            let mut imported_preferences =
                Preferences::test_defaults(directory.join("imported-preferences.json"));
            imported_preferences
                .save_language(LanguagePreference::German)
                .unwrap();
            imported_preferences
                .save_theme(ThemePreference::Dark)
                .unwrap();
            imported_preferences
                .save_shortcuts(ShortcutPreferences {
                    launcher: HotkeyPreference::ControlSpace,
                    clipboard: HotkeyPreference::SuperSpace,
                    screenshot: None,
                })
                .unwrap();
            let imported_file_root = directory.join("imported-files");
            fs::create_dir_all(&imported_file_root).unwrap();
            imported_preferences
                .save_file_search(true, vec![imported_file_root])
                .unwrap();
            let imported_favorites =
                FavoritesRepository::test_repository(directory.join("imported-favorites.json"));
            imported_favorites
                .toggle("desktop:imported.desktop")
                .unwrap();
            let imported_applications = ApplicationPreferencesRepository::test_repository(
                directory.join("imported-applications.json"),
            );
            imported_applications
                .set(
                    "desktop:imported.desktop",
                    "Imported",
                    "backup",
                    false,
                    &[],
                    None,
                )
                .unwrap();
            let backup_path = directory.join("configuration.oksyd-config");
            config_backup::export(
                &backup_path,
                &imported_preferences,
                &imported_favorites,
                &imported_applications,
            )
            .unwrap();

            Self {
                directory,
                preferences_path,
                preferences: std::sync::Mutex::new(preferences),
                favorites,
                applications,
                pending: std::sync::Mutex::new(Some(config_backup::open(&backup_path).unwrap())),
            }
        }
    }

    impl Drop for ImportFixture {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.directory).unwrap();
        }
    }

    #[test]
    fn shell_path_and_timeout_commit_independently() {
        let directory = std::env::temp_dir().join(format!(
            "oksyd-shell-settings-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&directory).unwrap();
        let shell_path = directory.join("shell");
        fs::write(&shell_path, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            fs::set_permissions(&shell_path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        let preferences = std::sync::Mutex::new(Preferences::test_defaults(
            directory.join("preferences.json"),
        ));

        let committed = persist_shell_executable(
            &preferences,
            &format!("  {}  ", shell_path.to_string_lossy()),
        )
        .unwrap();
        assert_eq!(committed, shell_path.to_string_lossy());
        assert_eq!(
            preferences
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .shell_timeout_seconds(),
            30
        );

        assert_eq!(persist_shell_timeout(&preferences, 60).unwrap(), 60);
        let snapshot = preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(snapshot.shell_executable(), Some(shell_path.as_path()));
        assert_eq!(snapshot.shell_timeout_seconds(), 60);

        assert!(
            persist_shell_executable(
                &preferences,
                directory.join("missing").to_string_lossy().as_ref()
            )
            .is_err()
        );
        let snapshot = preferences
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(snapshot.shell_executable(), Some(shell_path.as_path()));
        assert_eq!(snapshot.shell_timeout_seconds(), 60);
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn rejected_worker_does_not_persist_file_search_settings() {
        let directory =
            std::env::temp_dir().join(format!("oksyd-file-settings-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&directory).unwrap();
        let preferences_path = directory.join("preferences.json");
        let mut preferences = Preferences::test_defaults(preferences_path.clone());
        preferences.save_file_search(false, Vec::new()).unwrap();
        let before = fs::read(&preferences_path).unwrap();
        let preferences = std::sync::Mutex::new(preferences);

        let result = try_save_file_search_configuration(
            &preferences,
            true,
            vec![directory.join("documents")],
            &|_| anyhow::bail!("the worker is unavailable"),
        );

        assert!(result.is_err());
        assert_eq!(fs::read(&preferences_path).unwrap(), before);
        assert!(
            !preferences
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .file_search_enabled()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn failed_imported_hotkey_keeps_runtime_persistence_and_confirmation() {
        let fixture = ImportFixture::new();
        let preferences_before = fs::read(&fixture.preferences_path).unwrap();
        let favorites_before = fixture.favorites.snapshot();
        let applications_before = fixture
            .applications
            .snapshot()
            .get("desktop:current.desktop");
        let runtime_hotkey = Cell::new(HotkeyPreference::AltSpace);
        let hotkey_attempts = RefCell::new(Vec::new());
        let replace_hotkey = |shortcuts: ShortcutPreferences| -> anyhow::Result<()> {
            let hotkey = shortcuts.launcher;
            hotkey_attempts.borrow_mut().push(hotkey);
            if hotkey == HotkeyPreference::ControlSpace {
                anyhow::bail!("shortcut is already owned");
            }
            runtime_hotkey.set(hotkey);
            Ok(())
        };
        let language_attempts = RefCell::new(Vec::new());
        let activate_language = |language| -> anyhow::Result<()> {
            language_attempts.borrow_mut().push(language);
            Ok(())
        };

        let error = try_apply_pending_configuration(
            &fixture.pending,
            &fixture.preferences,
            &fixture.favorites,
            &fixture.applications,
            Some(&replace_hotkey),
            &activate_language,
            &|_| Ok(()),
        )
        .err()
        .expect("the occupied shortcut must reject the import");

        assert!(format!("{error:#}").contains("failed to activate the imported global shortcut"));
        assert_eq!(
            hotkey_attempts.into_inner(),
            [HotkeyPreference::ControlSpace]
        );
        assert_eq!(language_attempts.into_inner().len(), 0);
        assert_eq!(runtime_hotkey.get(), HotkeyPreference::AltSpace);
        assert_eq!(
            fixture
                .preferences
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .hotkey(),
            HotkeyPreference::AltSpace
        );
        assert_eq!(
            fs::read(&fixture.preferences_path).unwrap(),
            preferences_before
        );
        assert_eq!(fixture.favorites.snapshot(), favorites_before);
        assert_eq!(
            fixture
                .applications
                .snapshot()
                .get("desktop:current.desktop"),
            applications_before
        );
        assert!(
            fixture
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some(),
            "a failed import must remain available for retry"
        );
    }

    #[test]
    fn rejected_file_index_configuration_rolls_back_staged_runtime() {
        let fixture = ImportFixture::new();
        let preferences_before = fs::read(&fixture.preferences_path).unwrap();
        let runtime_hotkey = Cell::new(HotkeyPreference::AltSpace);
        let replace_hotkey = |shortcuts: ShortcutPreferences| -> anyhow::Result<()> {
            let hotkey = shortcuts.launcher;
            runtime_hotkey.set(hotkey);
            Ok(())
        };
        let runtime_language = Cell::new(LanguagePreference::English);
        let activate_language = |language| -> anyhow::Result<()> {
            runtime_language.set(language);
            Ok(())
        };
        let file_index_attempts = RefCell::new(Vec::new());
        let configure_file_search = |roots| -> anyhow::Result<()> {
            file_index_attempts.borrow_mut().push(roots);
            anyhow::bail!("the worker is unavailable");
        };

        let error = try_apply_pending_configuration(
            &fixture.pending,
            &fixture.preferences,
            &fixture.favorites,
            &fixture.applications,
            Some(&replace_hotkey),
            &activate_language,
            &configure_file_search,
        )
        .err()
        .expect("an unavailable file index worker must reject the import");

        assert!(
            format!("{error:#}")
                .contains("the file index worker rejected the imported configuration")
        );
        assert_eq!(file_index_attempts.borrow().len(), 1);
        assert_eq!(
            file_index_attempts.borrow()[0],
            [fixture.directory.join("imported-files")]
        );
        assert_eq!(runtime_hotkey.get(), HotkeyPreference::AltSpace);
        assert_eq!(runtime_language.get(), LanguagePreference::English);
        assert_eq!(
            fs::read(&fixture.preferences_path).unwrap(),
            preferences_before
        );
        assert!(
            fixture
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        );
    }

    #[test]
    fn persistence_failure_rolls_back_staged_runtime_changes() {
        let fixture = ImportFixture::new();
        fs::remove_file(&fixture.preferences_path).unwrap();
        fs::create_dir(&fixture.preferences_path).unwrap();
        let hotkey_attempts = RefCell::new(Vec::new());
        let replace_hotkey = |shortcuts: ShortcutPreferences| -> anyhow::Result<()> {
            let hotkey = shortcuts.launcher;
            hotkey_attempts.borrow_mut().push(hotkey);
            Ok(())
        };
        let language_attempts = RefCell::new(Vec::new());
        let activate_language = |language| -> anyhow::Result<()> {
            language_attempts.borrow_mut().push(language);
            Ok(())
        };

        let error = try_apply_pending_configuration(
            &fixture.pending,
            &fixture.preferences,
            &fixture.favorites,
            &fixture.applications,
            Some(&replace_hotkey),
            &activate_language,
            &|_| Ok(()),
        )
        .err()
        .expect("the unwritable preferences target must reject the import");

        assert!(format!("{error:#}").contains("failed to persist the imported configuration"));
        assert_eq!(
            hotkey_attempts.into_inner(),
            [HotkeyPreference::ControlSpace, HotkeyPreference::AltSpace]
        );
        assert_eq!(
            language_attempts.into_inner(),
            [LanguagePreference::German, LanguagePreference::English]
        );
        assert_eq!(
            fixture
                .preferences
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .hotkey(),
            HotkeyPreference::AltSpace
        );
        assert!(
            fixture
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_some()
        );
    }

    #[test]
    fn system_managed_shortcuts_survive_configuration_import() {
        let fixture = ImportFixture::new();
        let failed = try_apply_pending_configuration(
            &fixture.pending,
            &fixture.preferences,
            &fixture.favorites,
            &fixture.applications,
            None,
            &|_| anyhow::bail!("language activation failed"),
            &|_| Ok(()),
        );
        assert!(failed.is_err());
        let imported = try_apply_pending_configuration(
            &fixture.pending,
            &fixture.preferences,
            &fixture.favorites,
            &fixture.applications,
            None,
            &|_| Ok(()),
            &|_| Ok(()),
        )
        .unwrap();
        assert!(imported.kept_shortcuts);
        assert_eq!(
            imported.preferences.shortcuts(),
            ShortcutPreferences::default()
        );
        assert_eq!(imported.preferences.language(), LanguagePreference::German);
    }

    #[test]
    fn successful_import_commits_runtime_and_consumes_confirmation() {
        let fixture = ImportFixture::new();
        let runtime_hotkey = Cell::new(ShortcutPreferences::default());
        let replace_hotkey = |shortcuts: ShortcutPreferences| -> anyhow::Result<()> {
            runtime_hotkey.set(shortcuts);
            Ok(())
        };
        let runtime_language = Cell::new(LanguagePreference::English);
        let activate_language = |language| -> anyhow::Result<()> {
            runtime_language.set(language);
            Ok(())
        };

        let imported = try_apply_pending_configuration(
            &fixture.pending,
            &fixture.preferences,
            &fixture.favorites,
            &fixture.applications,
            Some(&replace_hotkey),
            &activate_language,
            &|_| Ok(()),
        )
        .unwrap();

        assert_eq!(
            imported.preferences.hotkey(),
            HotkeyPreference::ControlSpace
        );
        assert_eq!(imported.preferences.language(), LanguagePreference::German);
        assert!(imported.language_changed);
        assert_eq!(
            imported.preferences.shortcuts().clipboard,
            HotkeyPreference::SuperSpace
        );
        assert_eq!(imported.preferences.shortcuts().screenshot, None);
        assert_eq!(runtime_hotkey.get(), imported.preferences.shortcuts());
        assert_eq!(runtime_language.get(), LanguagePreference::German);
        assert!(
            fixture
                .favorites
                .snapshot()
                .contains("desktop:imported.desktop")
        );
        assert_eq!(
            fixture
                .applications
                .snapshot()
                .get("desktop:imported.desktop")
                .alias(),
            Some("Imported")
        );
        assert!(
            fixture
                .pending
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_none()
        );
    }
}
