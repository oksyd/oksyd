use std::{
    sync::{Arc, Mutex},
    thread,
    time::Duration,
};

use anyhow::Context;
use slint::{ComponentHandle, Model, ModelRc, SharedString, VecModel};

use crate::{
    application_preferences::ApplicationPreferencesRepository,
    matching::SearchText,
    providers::{apps, totp::TotpRepository},
    ui::{ApplicationActionItem, ApplicationItem, I18n, IconSampler, MainWindow},
};

use super::{
    LaunchOrigin, State, UiHandles, icons, refresh_all, set_launcher_status, set_main_status,
};

pub(super) fn wire(
    main: &MainWindow,
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
    preferences_repository: &Arc<ApplicationPreferencesRepository>,
) {
    main.global::<IconSampler>().on_fit(icons::fit_bitmap);
    let windows_reindex = windows.clone();
    let state_reindex = Arc::clone(state);
    let totp_reindex = Arc::clone(totp_repository);
    main.on_reindex(move || {
        start_scan(&windows_reindex, &state_reindex, &totp_reindex);
    });

    let weak = main.as_weak();
    let state_filter = Arc::clone(state);
    main.on_application_query_edited(move |query| {
        if let Some(main) = weak.upgrade() {
            refresh(&main, &state_filter, query.as_str());
        }
    });

    let windows_launch = windows.clone();
    let state_launch = Arc::clone(state);
    main.on_launch_application(move |id| {
        launch(
            &windows_launch,
            &state_launch,
            id.as_str(),
            LaunchOrigin::Main,
            None,
        );
    });

    let windows_action = windows.clone();
    let state_action = Arc::clone(state);
    main.on_launch_application_action(move |id, action| {
        launch(
            &windows_action,
            &state_action,
            id.as_str(),
            LaunchOrigin::Main,
            Some(action.to_string()),
        );
    });

    wire_preferences(
        main,
        windows,
        state,
        totp_repository,
        preferences_repository,
    );
}

fn wire_preferences(
    main: &MainWindow,
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
    repository: &Arc<ApplicationPreferencesRepository>,
) {
    wire_preference_editor(main, state);

    let weak = main.as_weak();
    let windows_for_save = windows.clone();
    let state_for_save = Arc::clone(state);
    let totp_for_save = Arc::clone(totp_repository);
    let repository_for_save = Arc::clone(repository);
    main.on_save_application_preference(move |id, alias, keywords, hidden| {
        let id = id.to_string();
        let alias = alias.to_string();
        let keywords = keywords.to_string();
        let Some(main) = weak.upgrade() else {
            return;
        };
        if main.get_busy()
            || !main.get_show_application_details()
            || !main.get_application_details_dirty()
        {
            return;
        }
        let actions = main.get_application_actions();
        let configured_actions = (0..actions.row_count())
            .filter_map(|index| actions.row_data(index))
            .collect::<Vec<_>>();
        let hidden_actions = configured_actions
            .iter()
            .filter(|action| !action.visible)
            .map(|action| action.id.to_string())
            .collect::<Vec<_>>();
        let preferred_action = configured_actions
            .iter()
            .find(|action| action.preferred && action.visible)
            .map(|action| action.id.to_string());
        main.set_application_details_error("".into());
        main.set_busy(true);
        let weak = weak.clone();
        let windows = windows_for_save.clone();
        let state = Arc::clone(&state_for_save);
        let totp = Arc::clone(&totp_for_save);
        let repository = Arc::clone(&repository_for_save);
        thread::spawn(move || {
            let result = repository
                .set(
                    &id,
                    &alias,
                    &keywords,
                    hidden,
                    &hidden_actions,
                    preferred_action.as_deref(),
                )
                .map(|()| repository.snapshot());
            let _ = weak.upgrade_in_event_loop(move |main| {
                main.set_busy(false);
                match result {
                    Ok(snapshot) => {
                        state
                            .lock()
                            .expect("launcher state lock")
                            .apply_application_preferences(snapshot, Some(&id));
                        main.invoke_close_application_details();
                        set_main_status(
                            &main,
                            main.global::<I18n>().invoke_application_preference_saved(),
                            false,
                        );
                        refresh_all(&windows, &state, &totp);
                    }
                    Err(error) => {
                        crate::diagnostics::error(
                            "application preference save",
                            &format!("{error:#}"),
                        );
                        main.set_application_details_error(
                            main.global::<I18n>()
                                .invoke_application_preference_save_failed(),
                        );
                    }
                }
            });
        });
    });

    let weak = main.as_weak();
    main.on_reveal_application_entry(move |path| {
        let path = std::path::PathBuf::from(path.as_str());
        let weak = weak.clone();
        thread::spawn(move || {
            let result = crate::platform::open::reveal(&path);
            let _ = weak.upgrade_in_event_loop(move |main| {
                if let Err(error) = result {
                    crate::diagnostics::error("application entry reveal", &format!("{error:#}"));
                    main.set_application_details_error(
                        main.global::<I18n>().invoke_result_location_open_failed(),
                    );
                }
            });
        });
    });
}

fn wire_preference_editor(main: &MainWindow, state: &Arc<Mutex<State>>) {
    let weak = main.as_weak();
    let state_for_open = Arc::clone(state);
    main.on_inspect_application(move |id| {
        let Some(main) = weak.upgrade() else {
            return;
        };
        if main.get_busy()
            || (main.get_show_application_details() && main.get_application_details_dirty())
        {
            return;
        }
        let (application, favorite) = {
            let state = state_for_open.lock().expect("launcher state lock");
            let selected = state.applications.iter().find(|app| app.id == id.as_str());
            (selected.cloned(), state.favorites.contains(id.as_str()))
        };
        let Some(application) = application else {
            return;
        };
        let messages = main.global::<I18n>();
        main.set_selected_application(application_item(&messages, &application, favorite));
        let alias = SharedString::from(application.alias().unwrap_or_default());
        main.set_application_alias(alias.clone());
        main.set_application_saved_alias(alias);
        let keywords = SharedString::from(application.custom_keywords().join(", "));
        main.set_application_keywords(keywords.clone());
        main.set_application_saved_keywords(keywords);
        let hidden = application.is_hidden();
        main.set_application_hidden(hidden);
        main.set_application_saved_hidden(hidden);
        main.set_application_details_error("".into());
        let actions = ModelRc::new(VecModel::from(
            application
                .actions()
                .iter()
                .map(action_item)
                .collect::<Vec<_>>(),
        ));
        main.set_application_actions_baseline(application_action_signature(&actions).into());
        main.set_application_actions_dirty(false);
        main.set_application_actions(actions);
        main.set_show_application_details(true);
    });

    let weak = main.as_weak();
    main.on_toggle_application_action(move |id, visible| {
        let Some(main) = weak.upgrade() else {
            return;
        };
        let actions = main.get_application_actions();
        for index in 0..actions.row_count() {
            let Some(mut action) = actions.row_data(index) else {
                continue;
            };
            if action.id == id {
                action.visible = visible;
                if !visible {
                    action.preferred = false;
                }
                actions.set_row_data(index, action);
                break;
            }
        }
        refresh_application_actions_dirty(&main, &actions);
    });

    let weak = main.as_weak();
    main.on_prefer_application_action(move |id| {
        let Some(main) = weak.upgrade() else {
            return;
        };
        let actions = main.get_application_actions();
        let clear = (0..actions.row_count()).any(|index| {
            actions
                .row_data(index)
                .is_some_and(|action| action.id == id && action.preferred)
        });
        for index in 0..actions.row_count() {
            let Some(mut action) = actions.row_data(index) else {
                continue;
            };
            action.preferred = !clear && action.visible && action.id == id;
            actions.set_row_data(index, action);
        }
        refresh_application_actions_dirty(&main, &actions);
    });
}

fn application_action_signature(actions: &ModelRc<ApplicationActionItem>) -> String {
    let mut signature = String::new();
    for index in 0..actions.row_count() {
        let Some(action) = actions.row_data(index) else {
            continue;
        };
        let id = action.id.as_str();
        signature.push_str(&id.len().to_string());
        signature.push(':');
        signature.push_str(id);
        signature.push(if action.visible { '1' } else { '0' });
        signature.push(if action.preferred { '1' } else { '0' });
        signature.push(';');
    }
    signature
}

fn refresh_application_actions_dirty(main: &MainWindow, actions: &ModelRc<ApplicationActionItem>) {
    main.set_application_actions_dirty(
        application_action_signature(actions) != main.get_application_actions_baseline().as_str(),
    );
}

pub(super) fn start_scan(
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
) {
    {
        let mut state = state.lock().expect("launcher state lock");
        if state.scanning {
            state.rescan_requested = true;
            return;
        }
        state.scanning = true;
        state.rescan_requested = false;
    }
    if let Some(main) = windows.main.upgrade() {
        main.set_indexing(true);
        let message = main.global::<I18n>().invoke_scanning_ubuntu_applications();
        set_main_status(&main, message, false);
    }
    if let Some(launcher) = windows.launcher.upgrade() {
        launcher.set_indexing(true);
        let message = launcher
            .global::<I18n>()
            .invoke_scanning_system_applications();
        set_launcher_status(&launcher, message, false);
    }

    let windows = windows.clone();
    let state = Arc::clone(state);
    let totp_repository = Arc::clone(totp_repository);
    thread::spawn(move || {
        let result = apps::discover();
        let _ = slint::invoke_from_event_loop(move || {
            let (count, status_error, rescan_requested) = match result {
                Ok(mut applications) => {
                    let preferences = state
                        .lock()
                        .expect("launcher state lock")
                        .application_preferences
                        .clone();
                    for application in &mut applications {
                        preferences.apply(application);
                    }
                    let count = applications.len();
                    let mut state_guard = state.lock().expect("launcher state lock");
                    state_guard.applications = applications.into();
                    state_guard.scanning = false;
                    let rescan_requested = std::mem::take(&mut state_guard.rescan_requested);
                    (Some(count), false, rescan_requested)
                }
                Err(error) => {
                    crate::diagnostics::error("application indexing", &format!("{error:#}"));
                    let mut state_guard = state.lock().expect("launcher state lock");
                    state_guard.scanning = false;
                    let rescan_requested = std::mem::take(&mut state_guard.rescan_requested);
                    (None, true, rescan_requested)
                }
            };
            if let Some(main) = windows.main.upgrade() {
                main.set_indexing(false);
                let messages = main.global::<I18n>();
                let status = count.map_or_else(
                    || messages.invoke_application_index_failed(),
                    |count| {
                        messages.invoke_indexed_ubuntu_applications(
                            i32::try_from(count).unwrap_or(i32::MAX),
                        )
                    },
                );
                set_main_status(&main, status, status_error);
            }
            if let Some(launcher) = windows.launcher.upgrade() {
                launcher.set_indexing(false);
                let messages = launcher.global::<I18n>();
                let status = count.map_or_else(
                    || messages.invoke_application_index_failed(),
                    |count| {
                        messages.invoke_indexed_ubuntu_applications(
                            i32::try_from(count).unwrap_or(i32::MAX),
                        )
                    },
                );
                let status = messages.invoke_launcher_ready_status(status);
                set_launcher_status(&launcher, status, status_error);
            }
            refresh_all(&windows, &state, &totp_repository);
            if rescan_requested {
                start_scan(&windows, &state, &totp_repository);
            }
        });
    });
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) struct ApplicationWatcher {
    watcher: Option<notify::RecommendedWatcher>,
    worker: Option<std::thread::JoinHandle<()>>,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl Drop for ApplicationWatcher {
    fn drop(&mut self) {
        drop(self.watcher.take());
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn watch(
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
) -> anyhow::Result<ApplicationWatcher> {
    use notify::{Config, RecursiveMode, Watcher};

    let (sender, receiver) = std::sync::mpsc::channel::<()>();
    let mut watcher = notify::RecommendedWatcher::new(
        move |event: notify::Result<notify::Event>| match event {
            Ok(event) if application_catalog_changed(&event) => {
                let _ = sender.send(());
            }
            Ok(_) => {}
            Err(error) => {
                crate::diagnostics::warn("application index watcher", &error.to_string());
            }
        },
        Config::default(),
    )
    .context("failed to initialize the desktop application watcher")?;

    let mut watched_directory_count = 0_usize;
    for directory in apps::application_directories()
        .into_iter()
        .filter(|directory| directory.is_dir())
    {
        match watcher.watch(&directory, RecursiveMode::Recursive) {
            Ok(()) => watched_directory_count += 1,
            Err(error) => crate::diagnostics::warn(
                "application index watcher",
                &format!("could not watch {}: {error}", directory.display()),
            ),
        }
    }
    if watched_directory_count == 0 {
        anyhow::bail!("no desktop application directory is available to watch");
    }

    let windows = windows.clone();
    let state = Arc::clone(state);
    let totp_repository = Arc::clone(totp_repository);
    let worker = thread::Builder::new()
        .name("oksyd-app-index-watch".into())
        .spawn(move || {
            while receiver.recv().is_ok() {
                while receiver.recv_timeout(Duration::from_millis(650)).is_ok() {}
                let windows = windows.clone();
                let state = Arc::clone(&state);
                let totp_repository = Arc::clone(&totp_repository);
                let event_windows = windows.clone();
                let _ = windows.main.upgrade_in_event_loop(move |_| {
                    start_scan(&event_windows, &state, &totp_repository);
                });
            }
        })
        .context("failed to start the desktop application watcher")?;

    Ok(ApplicationWatcher {
        watcher: Some(watcher),
        worker: Some(worker),
    })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn application_catalog_changed(event: &notify::Event) -> bool {
    use notify::event::{EventKind, MetadataKind, ModifyKind};

    if event.need_rescan() {
        return true;
    }
    // Reading the catalog emits Access(Open/Read/Close) events on Linux, and
    // may update atime. Treating those as mutations makes every scan schedule
    // the next one.
    match event.kind {
        EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime))
        | EventKind::Access(_)
        | EventKind::Any
        | EventKind::Other => false,
        EventKind::Create(_) | EventKind::Remove(_) | EventKind::Modify(_) => true,
    }
}

pub(super) fn refresh(main: &MainWindow, state: &Arc<Mutex<State>>, query: &str) {
    let messages = main.global::<I18n>();
    let (snapshot, favorites) = {
        let state = state.lock().expect("launcher state lock");
        (Arc::clone(&state.applications), state.favorites.clone())
    };
    let query = SearchText::new(query.trim());
    let filter = main.get_application_filter();
    let (mut pinned, others): (Vec<_>, Vec<_>) = snapshot
        .iter()
        .filter(|app| match filter {
            1 => favorites.contains(&app.id),
            2 => app.is_hidden(),
            _ => true,
        })
        .filter(|app| query.score(app.search_key()).is_some())
        .map(|app| application_item(&messages, app, favorites.contains(&app.id)))
        .partition(|item| item.favorite);
    main.set_application_favorite_count(i32::try_from(pinned.len()).unwrap_or(i32::MAX));
    main.set_application_count(i32::try_from(snapshot.len()).unwrap_or(i32::MAX));
    pinned.extend(others);
    main.set_applications(ModelRc::new(VecModel::from(pinned)));
}

fn action_item(action: &apps::ApplicationAction) -> ApplicationActionItem {
    ApplicationActionItem {
        id: action.id.as_str().into(),
        label: action.name.as_str().into(),
        visible: apps::Application::action_visible(action),
        preferred: apps::Application::action_preferred(action),
    }
}

fn application_item(
    messages: &I18n<'_>,
    application: &apps::Application,
    favorite: bool,
) -> ApplicationItem {
    ApplicationItem {
        id: SharedString::from(&application.id),
        title: SharedString::from(application.display_name()),
        subtitle: SharedString::from(if application.alias().is_some() {
            format!("{} · {}", application.name, application.description)
                .trim_end_matches(" · ")
                .to_owned()
        } else {
            application.description.clone()
        }),
        glyph: SharedString::from(
            application
                .display_name()
                .chars()
                .next()
                .unwrap_or('A')
                .to_string(),
        ),
        icon: icons::load(application.icon_path.as_deref()),
        bitmap_icon: application
            .icon_path
            .as_deref()
            .is_some_and(icons::is_bitmap),
        source: application_source(messages, application.source()),
        source_path: application
            .source_path()
            .map_or_else(SharedString::new, |path| {
                SharedString::from(path.to_string_lossy().as_ref())
            }),
        icon_status: if application.icon_path.is_some() {
            messages.invoke_application_icon_found()
        } else if application.icon_name().is_some() {
            messages.invoke_application_icon_missing()
        } else {
            messages.invoke_application_icon_not_configured()
        },
        alias: SharedString::from(application.alias().unwrap_or_default()),
        keywords: SharedString::from(application.custom_keywords().join(", ")),
        hidden: application.is_hidden(),
        favorite,
        launch_actions: ModelRc::new(
            application
                .available_actions()
                .map(action_item)
                .collect::<VecModel<_>>(),
        ),
    }
}

fn application_source(messages: &I18n<'_>, source: apps::ApplicationSource) -> SharedString {
    match source {
        apps::ApplicationSource::User => messages.invoke_application_source_user(),
        apps::ApplicationSource::System => messages.invoke_application_source_system(),
        apps::ApplicationSource::Flatpak => messages.invoke_application_source_flatpak(),
        apps::ApplicationSource::Snap => messages.invoke_application_source_snap(),
        apps::ApplicationSource::Other => messages.invoke_application_source_other(),
    }
}

#[cfg(all(test, unix, not(target_os = "macos")))]
mod watcher_tests {
    use notify::{
        Event,
        event::{
            AccessKind, CreateKind, DataChange, EventKind, MetadataKind, ModifyKind, RemoveKind,
            RenameMode,
        },
    };

    use super::application_catalog_changed;

    #[test]
    fn ignores_events_caused_by_reading_the_application_catalog() {
        for kind in [
            EventKind::Access(AccessKind::Read),
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::AccessTime)),
            EventKind::Any,
            EventKind::Other,
        ] {
            assert!(!application_catalog_changed(&Event::new(kind)));
        }
    }

    #[test]
    fn accepts_events_that_can_change_launchable_applications() {
        for kind in [
            EventKind::Create(CreateKind::File),
            EventKind::Remove(RemoveKind::File),
            EventKind::Modify(ModifyKind::Data(DataChange::Content)),
            EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
            EventKind::Modify(ModifyKind::Metadata(MetadataKind::WriteTime)),
        ] {
            assert!(application_catalog_changed(&Event::new(kind)));
        }
    }
}

pub(super) fn launch(
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    id: &str,
    origin: LaunchOrigin,
    action_id: Option<String>,
) {
    let (catalog, ticket) = {
        let state = state.lock().expect("launcher state lock");
        let query = matches!(origin, LaunchOrigin::Launcher).then_some(state.query.as_str());
        (
            Arc::clone(&state.applications),
            state.usage.begin(id, query),
        )
    };
    let Some(index) = catalog.iter().position(|app| {
        app.id == id && !(matches!(origin, LaunchOrigin::Launcher) && app.is_hidden())
    }) else {
        report_launch_task_failure(windows, origin);
        return;
    };
    let name = catalog[index].display_name().to_owned();
    report_launch_started(windows, origin, &name);

    let background_windows = windows.clone();
    let background_name = name.clone();
    let spawn_result = thread::Builder::new()
        .name("oksyd-app-launch".into())
        .spawn(move || {
            let application = &catalog[index];
            let result = match action_id {
                Some(id) => application.launch_action(&id),
                None => application.launch(),
            };
            if result.is_ok()
                && let Some(ticket) = ticket
            {
                ticket.complete();
            }
            let _ = slint::invoke_from_event_loop(move || {
                report_launch_result(&background_windows, origin, &background_name, &result);
            });
        });

    if let Err(error) = spawn_result {
        crate::diagnostics::error("application launch task", &error.to_string());
        report_launch_task_failure(windows, origin);
    }
}

fn report_launch_started(windows: &UiHandles, origin: LaunchOrigin, name: &str) {
    match origin {
        LaunchOrigin::Main => {
            if let Some(main) = windows.main.upgrade() {
                let message = main
                    .global::<I18n>()
                    .invoke_starting_application(name.into());
                set_main_status(&main, message, false);
            }
        }
        LaunchOrigin::Launcher => {
            if let Some(launcher) = windows.launcher.upgrade() {
                let message = launcher
                    .global::<I18n>()
                    .invoke_starting_application(name.into());
                set_launcher_status(&launcher, message, false);
            }
        }
    }
}

fn report_launch_result(
    windows: &UiHandles,
    origin: LaunchOrigin,
    name: &str,
    result: &anyhow::Result<()>,
) {
    if let Err(error) = &result {
        crate::diagnostics::error("application launch", &format!("{error:#}"));
    }
    match origin {
        LaunchOrigin::Main => {
            if let Some(main) = windows.main.upgrade() {
                let messages = main.global::<I18n>();
                let (message, error) = if result.is_ok() {
                    (messages.invoke_application_started(name.into()), false)
                } else {
                    (messages.invoke_application_start_failed(name.into()), true)
                };
                set_main_status(&main, message, error);
            }
        }
        LaunchOrigin::Launcher => {
            if let Some(launcher) = windows.launcher.upgrade() {
                let messages = launcher.global::<I18n>();
                let (message, error) = if result.is_ok() {
                    (messages.invoke_application_started(name.into()), false)
                } else {
                    (messages.invoke_application_start_failed(name.into()), true)
                };
                set_launcher_status(&launcher, message, error);
                if !error {
                    crate::ui::runtime::hide_launcher(&launcher);
                }
            }
        }
    }
}

fn report_launch_task_failure(windows: &UiHandles, origin: LaunchOrigin) {
    match origin {
        LaunchOrigin::Main => {
            if let Some(main) = windows.main.upgrade() {
                let message = main.global::<I18n>().invoke_application_task_failed();
                set_main_status(&main, message, true);
            }
        }
        LaunchOrigin::Launcher => {
            if let Some(launcher) = windows.launcher.upgrade() {
                let message = launcher.global::<I18n>().invoke_application_task_failed();
                set_launcher_status(&launcher, message, true);
            }
        }
    }
}

#[cfg(test)]
mod preference_editor_tests {
    use slint::{Model, ModelRc, VecModel};

    use crate::ui::ApplicationActionItem;

    use super::application_action_signature;

    #[test]
    fn action_drafts_are_clean_again_after_exactly_reverting_configuration() {
        let actions = ModelRc::new(VecModel::from(vec![ApplicationActionItem {
            id: "new-window".into(),
            label: "Open a new window".into(),
            visible: true,
            preferred: true,
        }]));
        let baseline = application_action_signature(&actions);

        let mut action = actions.row_data(0).unwrap();
        action.label = "Localized label".into();
        actions.set_row_data(0, action.clone());
        assert_eq!(application_action_signature(&actions), baseline);

        action.visible = false;
        action.preferred = false;
        actions.set_row_data(0, action.clone());
        assert_ne!(application_action_signature(&actions), baseline);

        action.visible = true;
        action.preferred = true;
        actions.set_row_data(0, action);
        assert_eq!(application_action_signature(&actions), baseline);
    }
}
