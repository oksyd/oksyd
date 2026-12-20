//! Application orchestration between Slint windows and feature services.

use std::{
    cell::RefCell,
    collections::BTreeSet,
    rc::Rc,
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result};
use slint::{ComponentHandle, SharedString};

use crate::{
    application_preferences::{ApplicationPreferencesRepository, ApplicationPreferencesSnapshot},
    favorites::FavoritesRepository,
    i18n::{Preferences, ShortcutPreferences},
    providers::{
        apps,
        clipboard::ClipboardHistory,
        files::{FileIndex, FileIndexWatcher},
        totp::TotpRepository,
    },
    search::LauncherResult,
    ui::{ClipboardWindow, I18n, LauncherWindow, MainWindow, ScreenshotEditorWindow},
    usage::UsageRepository,
};

mod applications;
mod clipboard;
mod icons;
mod launcher;
mod passkeys;
mod screenshots;
mod settings;
mod totp;
mod updates;
mod windows;

struct State {
    applications: Arc<[apps::Application]>,
    current_results: Vec<LauncherResult>,
    search_jobs: launcher::SearchJobs,
    file_results_generation: Option<u64>,
    query: String,
    scanning: bool,
    rescan_requested: bool,
    usage: Arc<UsageRepository>,
    favorites: BTreeSet<String>,
    application_preferences: ApplicationPreferencesSnapshot,
    selected_totp: BTreeSet<String>,
    clipboard: Arc<ClipboardHistory>,
    files: Arc<FileIndex>,
    totp_copy: totp::CopyRequests,
}

impl State {
    /// Publish the customized catalog and its source snapshot together.
    /// An import replaces the whole set; a preference edit touches one app.
    fn apply_application_preferences(
        &mut self,
        preferences: ApplicationPreferencesSnapshot,
        changed_id: Option<&str>,
    ) {
        for app in Arc::make_mut(&mut self.applications) {
            if changed_id.is_none_or(|id| app.id == id) {
                preferences.apply(app);
            }
        }
        self.application_preferences = preferences;
    }

    fn result(&self, index: usize) -> Option<&LauncherResult> {
        if self
            .file_results_generation
            .is_some_and(|generation| self.files.status().generation != generation)
        {
            return None;
        }
        self.current_results.get(index)
    }
}

#[derive(Clone)]
struct UiHandles {
    main: slint::Weak<MainWindow>,
    launcher: slint::Weak<LauncherWindow>,
    clipboard: slint::Weak<ClipboardWindow>,
    screenshot_editor: slint::Weak<ScreenshotEditorWindow>,
}

#[derive(Clone, Copy)]
enum FormOrigin {
    Main,
    Launcher,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CopyTarget {
    Main,
    Launcher,
}

#[derive(Clone, Copy)]
enum LaunchOrigin {
    Main,
    Launcher,
}

type LanguageChangeHook = Rc<RefCell<Option<Box<dyn Fn()>>>>;
// Implementations must install a replacement before releasing the active
// binding. Returning an error therefore leaves the previous shortcut running,
// which lets settings changes and configuration imports remain transactional.
type HotkeyChangeHook = Rc<RefCell<Option<Box<dyn Fn(ShortcutPreferences) -> anyhow::Result<()>>>>>;

pub struct Controller {
    state: Arc<Mutex<State>>,
    totp: Arc<TotpRepository>,
    windows: UiHandles,
    language_change_hook: LanguageChangeHook,
    hotkey_change_hook: HotkeyChangeHook,
    _favorites: Arc<FavoritesRepository>,
    _application_preferences: Arc<ApplicationPreferencesRepository>,
    _clipboard_window: ClipboardWindow,
    _file_index_watcher: Arc<FileIndexWatcher>,
    #[cfg(all(unix, not(target_os = "macos")))]
    _application_watcher: Option<applications::ApplicationWatcher>,
}

struct Services {
    state: Arc<Mutex<State>>,
    totp: Arc<TotpRepository>,
    favorites: Arc<FavoritesRepository>,
    application_preferences: Arc<ApplicationPreferencesRepository>,
    clipboard: Arc<ClipboardHistory>,
    file_index_watcher: Arc<FileIndexWatcher>,
    preferences: Arc<Mutex<Preferences>>,
    totp_warning: Option<anyhow::Error>,
}

impl Controller {
    /// Connects the application windows to feature services.
    ///
    /// # Errors
    ///
    /// Returns an error when local TOTP metadata cannot be loaded.
    pub fn install(
        main: &MainWindow,
        launcher: &LauncherWindow,
        screenshot_editor: &ScreenshotEditorWindow,
        preferences: Preferences,
    ) -> Result<Self> {
        let Services {
            state,
            totp,
            favorites,
            application_preferences,
            clipboard,
            file_index_watcher,
            preferences,
            totp_warning,
        } = initialize_services(preferences)?;
        let language_change_hook = LanguageChangeHook::default();
        let hotkey_change_hook = HotkeyChangeHook::default();
        let clipboard_window =
            ClipboardWindow::new().context("failed to create clipboard history")?;
        launcher.set_opaque_surface(main.get_opaque_surface());
        clipboard_window.set_opaque_surface(main.get_opaque_surface());
        let windows = UiHandles {
            main: main.as_weak(),
            launcher: launcher.as_weak(),
            clipboard: clipboard_window.as_weak(),
            screenshot_editor: screenshot_editor.as_weak(),
        };
        let screenshot_session = Arc::new(screenshots::Session::default());
        main.set_app_version(env!("CARGO_PKG_VERSION").into());

        windows::wire(main, launcher);
        wire_favorites(main, launcher, &windows, &state, &totp, &favorites);
        clipboard::wire(
            main,
            &clipboard_window,
            &windows,
            &clipboard,
            &screenshot_session,
        )?;
        screenshots::wire(screenshot_editor, &windows, &screenshot_session);
        launcher::wire(
            launcher,
            launcher::Dependencies {
                windows: &windows,
                state: &state,
                totp_repository: &totp,
                clipboard_history: &clipboard,
                file_index_watcher: &file_index_watcher,
                preferences: &preferences,
                screenshot_session: &screenshot_session,
            },
        );
        applications::wire(main, &windows, &state, &totp, &application_preferences);
        totp::wire(
            main,
            launcher,
            totp::Dependencies {
                windows: &windows,
                state: &state,
                repository: &totp,
                preferences: &preferences,
            },
        );
        settings::wire(
            main,
            settings::Dependencies {
                windows: &windows,
                state: &state,
                totp_repository: &totp,
                preferences: &preferences,
                favorites_repository: &favorites,
                application_preferences_repository: &application_preferences,
                file_index_watcher: &file_index_watcher,
                language_change_hook: &language_change_hook,
                hotkey_change_hook: &hotkey_change_hook,
            },
        );
        passkeys::wire(main);
        updates::wire(main, &preferences);

        launcher::refresh(launcher, &state, &totp, "");
        refresh_dashboard(main, &state, &totp);
        applications::start_scan(&windows, &state, &totp);
        show_totp_warning(main, totp_warning);
        #[cfg(all(unix, not(target_os = "macos")))]
        let application_watcher = start_application_watcher(&windows, &state, &totp);

        Ok(Self {
            state,
            totp,
            windows,
            language_change_hook,
            hotkey_change_hook,
            _favorites: favorites,
            _application_preferences: application_preferences,
            _clipboard_window: clipboard_window,
            _file_index_watcher: file_index_watcher,
            #[cfg(all(unix, not(target_os = "macos")))]
            _application_watcher: application_watcher,
        })
    }

    pub fn reindex(&self) {
        applications::start_scan(&self.windows, &self.state, &self.totp);
    }

    /// Installs a callback for native surfaces whose cached labels must be
    /// invalidated after the language changes.
    pub fn set_language_change_hook(&self, hook: Box<dyn Fn()>) {
        self.language_change_hook.replace(Some(hook));
    }

    /// Installs the platform-owned hotkey replacement callback after the
    /// initial shortcut service has been created.
    ///
    /// The callback must leave the currently active shortcut untouched when it
    /// returns an error.
    pub fn set_hotkey_change_hook(
        &self,
        hook: Box<dyn Fn(ShortcutPreferences) -> anyhow::Result<()>>,
    ) {
        self.hotkey_change_hook.replace(Some(hook));
    }
}

fn show_totp_warning(main: &MainWindow, warning: Option<anyhow::Error>) {
    let Some(warning) = warning else {
        return;
    };
    crate::diagnostics::warn("TOTP metadata", &format!("{warning:#}"));
    main.invoke_present_status(
        main.global::<crate::ui::I18n>()
            .invoke_totp_metadata_recovered(),
        true,
    );
}

#[cfg(all(unix, not(target_os = "macos")))]
fn start_application_watcher(
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    totp: &Arc<TotpRepository>,
) -> Option<applications::ApplicationWatcher> {
    applications::watch(windows, state, totp).map_or_else(
        |error| {
            crate::diagnostics::warn("application index watcher", &format!("{error:#}"));
            None
        },
        Some,
    )
}

fn initialize_services(preferences: Preferences) -> Result<Services> {
    let (usage, usage_warning) =
        UsageRepository::load_resilient().context("failed to initialize usage ranking")?;
    if let Some(warning) = usage_warning {
        crate::diagnostics::warn("usage data", &format!("{warning:#}"));
    }
    usage.set_enabled(preferences.usage_ranking());
    let usage = Arc::new(usage);

    let (favorites, favorites_warning) =
        FavoritesRepository::load_resilient().context("failed to initialize launcher favorites")?;
    if let Some(warning) = favorites_warning {
        crate::diagnostics::warn("favorites data", &format!("{warning:#}"));
    }
    let favorites = Arc::new(favorites);

    let (application_preferences, application_preferences_warning) =
        ApplicationPreferencesRepository::load_resilient()
            .context("failed to initialize application preferences")?;
    if let Some(warning) = application_preferences_warning {
        crate::diagnostics::warn("application preferences", &format!("{warning:#}"));
    }
    let application_preferences = Arc::new(application_preferences);

    let clipboard = Arc::new(ClipboardHistory::default());
    clipboard.set_enabled(preferences.clipboard_history());

    let files = Arc::new(FileIndex::default());
    let file_roots = if preferences.file_search_enabled() {
        preferences.file_search_roots().to_vec()
    } else {
        Vec::new()
    };
    let file_index_watcher = Arc::new(
        FileIndexWatcher::start(Arc::clone(&files), file_roots)
            .context("failed to initialize file search")?,
    );

    let state = Arc::new(Mutex::new(State {
        applications: Arc::default(),
        current_results: Vec::new(),
        search_jobs: launcher::SearchJobs::default(),
        file_results_generation: None,
        query: String::new(),
        scanning: false,
        rescan_requested: false,
        usage,
        favorites: favorites.snapshot(),
        application_preferences: application_preferences.snapshot(),
        clipboard: Arc::clone(&clipboard),
        files,
        selected_totp: BTreeSet::new(),
        totp_copy: totp::CopyRequests::default(),
    }));
    let (totp, totp_warning) =
        TotpRepository::load_resilient().context("failed to initialize TOTP account metadata")?;

    Ok(Services {
        state,
        totp: Arc::new(totp),
        favorites,
        application_preferences,
        clipboard,
        file_index_watcher,
        preferences: Arc::new(Mutex::new(preferences)),
        totp_warning,
    })
}

fn wire_favorites(
    main: &MainWindow,
    launcher: &LauncherWindow,
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    totp: &Arc<TotpRepository>,
    repository: &Arc<FavoritesRepository>,
) {
    let windows = windows.clone();
    let results = Arc::clone(state);
    let state = Arc::clone(state);
    let totp = Arc::clone(totp);
    let repository = Arc::clone(repository);
    let update = move |id: &str, from_launcher: bool| {
        let result = repository.toggle(id);
        if let Ok(favorite) = &result {
            let favorites = repository.snapshot();
            state.lock().expect("launcher state lock").favorites = favorites;
            if let Some(main) = windows.main.upgrade()
                && main.get_show_application_details()
                && main.get_selected_application().id == id
            {
                let mut selected = main.get_selected_application();
                selected.favorite = *favorite;
                main.set_selected_application(selected);
            }
            refresh_all(&windows, &state, &totp);
        } else if let Err(error) = &result {
            crate::diagnostics::error("favorite update", &format!("{error:#}"));
        }
        let feedback = |messages: I18n<'_>| {
            if result.is_ok() {
                messages.invoke_favorite_updated()
            } else {
                messages.invoke_favorite_update_failed()
            }
        };
        if from_launcher {
            if let Some(launcher) = windows.launcher.upgrade() {
                set_launcher_status(&launcher, feedback(launcher.global()), result.is_err());
            }
        } else if let Some(main) = windows.main.upgrade() {
            set_main_status(&main, feedback(main.global()), result.is_err());
        }
    };
    let on_main = update.clone();
    main.on_toggle_favorite(move |id| on_main(&id, false));
    launcher.on_toggle_pin(move |index| {
        let id = usize::try_from(index).ok().and_then(|index| {
            results
                .lock()
                .expect("launcher state lock")
                .result(index)
                .filter(|result| result.pinnable)
                .map(|result| result.id.clone())
        });
        if let Some(id) = id {
            update(&id, true);
        }
    });
}

fn refresh_all(windows: &UiHandles, state: &Arc<Mutex<State>>, totp: &Arc<TotpRepository>) {
    if let Some(main) = windows.main.upgrade() {
        refresh_dashboard(&main, state, totp);
    }
    if let Some(launcher) = windows.launcher.upgrade() {
        let query = state.lock().expect("launcher state lock").query.clone();
        launcher::refresh(&launcher, state, totp, &query);
    }
}

fn refresh_dashboard(main: &MainWindow, state: &Arc<Mutex<State>>, totp: &TotpRepository) {
    applications::refresh(main, state, main.get_application_query().as_str());
    totp::refresh(main, state, totp, main.get_totp_query().as_str());
}

fn set_main_status(main: &MainWindow, status: SharedString, error: bool) {
    main.invoke_present_status(status, error);
}

fn set_launcher_status(launcher: &LauncherWindow, status: SharedString, error: bool) {
    launcher.invoke_present_status(status, error);
}
