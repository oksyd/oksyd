use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::Context;
use slint::{ComponentHandle, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString, VecModel};

use crate::{
    i18n::Preferences,
    providers::{
        clipboard::{ClipboardHistory, ClipboardImageData, ClipboardPreview},
        files::{FileIndexEvent, FileIndexHealth, FileIndexWatcher},
        shell,
        totp::TotpRepository,
    },
    search::{self, Action, WorkspacePage},
    ui::{I18n, LauncherActionItem, LauncherWindow, ResultItem, ResultKind},
    worker::{self, RecoverLock},
};

use super::{
    CopyTarget, LaunchOrigin, State, UiHandles, applications, icons, screenshots,
    set_launcher_status, totp,
};

mod jobs;
pub(super) use jobs::SearchJobs;

#[derive(Clone, Copy)]
pub(super) struct Dependencies<'a> {
    pub windows: &'a UiHandles,
    pub state: &'a Arc<Mutex<State>>,
    pub totp_repository: &'a Arc<TotpRepository>,
    pub clipboard_history: &'a Arc<ClipboardHistory>,
    pub file_index_watcher: &'a Arc<FileIndexWatcher>,
    pub preferences: &'a Arc<Mutex<Preferences>>,
    pub screenshot_session: &'a Arc<screenshots::Session>,
}

pub(super) fn wire(launcher: &LauncherWindow, dependencies: Dependencies<'_>) {
    let Dependencies {
        windows,
        state,
        totp_repository,
        clipboard_history,
        file_index_watcher,
        preferences,
        screenshot_session,
    } = dependencies;
    let shell_session = Arc::new(ShellSession::default());
    wire_query(launcher, state, totp_repository, &shell_session);
    wire_file_index_updates(windows, state, totp_repository, file_index_watcher);
    wire_shell_cancellation(launcher, &shell_session);
    wire_shell_output_copy(launcher);
    wire_activation(
        launcher,
        ActivationContext {
            windows: windows.clone(),
            state: Arc::clone(state),
            totp_repository: Arc::clone(totp_repository),
            clipboard_history: Arc::clone(clipboard_history),
            preferences: Arc::clone(preferences),
            screenshot_session: Arc::clone(screenshot_session),
            shell_session,
        },
    );
    wire_secondary_actions(
        launcher,
        windows,
        state,
        totp_repository,
        clipboard_history,
        screenshot_session,
    );
    wire_action_palette(launcher, state);
}

#[derive(Default)]
struct ShellSession {
    next_id: AtomicU64,
    active: Mutex<Option<Execution>>,
}

struct Execution {
    id: u64,
    token: shell::CancellationToken,
    progress_pending: bool,
}

impl ShellSession {
    fn begin(&self) -> (u64, shell::CancellationToken) {
        let token = shell::CancellationToken::new();
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let mut active = self.active.lock_recover();
        if let Some(previous) = active.replace(Execution {
            id,
            token: token.clone(),
            progress_pending: false,
        }) {
            previous.token.cancel();
        }
        (id, token)
    }

    fn cancel(&self) {
        if let Some(active) = self.active.lock_recover().as_ref() {
            active.token.cancel();
        }
    }

    fn dismiss(&self) -> bool {
        if let Some(active) = self.active.lock_recover().take() {
            active.token.cancel();
            return true;
        }
        false
    }

    fn finish(&self, id: u64) -> bool {
        self.active
            .lock_recover()
            .take_if(|active| active.id == id)
            .is_some()
    }

    fn claim_progress(&self, id: u64) -> bool {
        self.active.lock_recover().as_mut().is_some_and(|active| {
            active.id == id && !std::mem::replace(&mut active.progress_pending, true)
        })
    }

    fn finish_progress(&self, id: u64) -> bool {
        self.active
            .lock_recover()
            .as_mut()
            .is_some_and(|active| active.id == id && std::mem::take(&mut active.progress_pending))
    }
}

fn wire_shell_cancellation(launcher: &LauncherWindow, session: &Arc<ShellSession>) {
    let session = Arc::clone(session);
    launcher.on_cancel_shell(move || session.cancel());
}

fn wire_shell_output_copy(launcher: &LauncherWindow) {
    let weak = launcher.as_weak();
    launcher.on_copy_shell_output(move |output| {
        let result = (|| -> anyhow::Result<()> {
            let mut clipboard =
                arboard::Clipboard::new().context("failed to access the system clipboard")?;
            clipboard
                .set_text(output.to_string())
                .context("failed to copy the shell output")
        })();
        if let Some(launcher) = weak.upgrade() {
            let messages = launcher.global::<I18n>();
            match result {
                Ok(()) => {
                    set_launcher_status(&launcher, messages.invoke_shell_output_copied(), false);
                }
                Err(error) => {
                    crate::diagnostics::error("shell output copy", &format!("{error:#}"));
                    set_launcher_status(
                        &launcher,
                        messages.invoke_shell_output_copy_failed(),
                        true,
                    );
                }
            }
        }
    });
}

fn wire_query(
    launcher: &LauncherWindow,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
    shell_session: &Arc<ShellSession>,
) {
    let cancel = state.clone();
    let shell = Arc::clone(shell_session);
    let weak = launcher.as_weak();
    launcher.on_cancel_search(move || {
        // Dismissal, unlike pressing Stop, discards the result entirely.
        let dismissed_shell = shell.dismiss();
        let mut state = cancel.lock_recover();
        state.search_jobs.cancel();
        state.query.clear();
        state.current_results.clear();
        state.file_results_generation = None;
        drop(state);
        if let Some(launcher) = weak.upgrade() {
            if dismissed_shell {
                launcher.set_busy(false);
                launcher.set_show_shell_output(false);
                launcher.set_shell_output("".into());
            }
            launcher.set_search_pending(false);
            launcher.set_results(ModelRc::default());
            launcher.set_result_actions(ModelRc::default());
        }
    });
    let accept = state.clone();
    launcher.on_accept_search(move || {
        accept.lock_recover().search_jobs.accept_current();
    });
    let weak = launcher.as_weak();
    let state = Arc::clone(state);
    let totp_repository = Arc::clone(totp_repository);
    launcher.on_query_edited(move |query| {
        if let Some(launcher) = weak.upgrade() {
            refresh_query(&launcher, &state, &totp_repository, query.as_str());
        }
    });
}

fn wire_file_index_updates(
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
    watcher: &Arc<FileIndexWatcher>,
) {
    let windows = windows.clone();
    let state = Arc::clone(state);
    let totp_repository = Arc::clone(totp_repository);
    let latest_generation = AtomicU64::new(0);
    let last_diagnostic = Mutex::new(None);
    watcher.observe(move |event| {
        if latest_generation.fetch_max(event.status.generation, Ordering::AcqRel)
            >= event.status.generation
        {
            return;
        }
        let diagnostic = FileIndexDiagnostic::from(event);
        let diagnostic_changed = {
            let mut last = last_diagnostic.lock_recover();
            let changed = last.as_ref() != Some(&diagnostic);
            *last = Some(diagnostic);
            changed
        };
        if diagnostic_changed {
            log_file_index_event(event);
        }
        let launcher = windows.launcher.clone();
        let main = windows.main.clone();
        let state = Arc::clone(&state);
        let totp_repository = Arc::clone(&totp_repository);
        let _ = launcher.upgrade_in_event_loop(move |launcher| {
            if let Some(main) = main.upgrade() {
                update_main_file_index_status(&main, event);
            }
            let active_query = {
                let state = state.lock_recover();
                is_file_query(&state.query).then(|| state.query.clone())
            };
            let Some(query) = active_query else {
                return;
            };
            update_launcher_file_index_status(&launcher, event);
            refresh(&launcher, &state, &totp_repository, &query);
        });
    });
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FileIndexDiagnostic {
    health: FileIndexHealth,
    truncated: bool,
    watch_failure_count: usize,
    scan_failure_count: usize,
}

impl From<FileIndexEvent> for FileIndexDiagnostic {
    fn from(event: FileIndexEvent) -> Self {
        Self {
            health: event.status.health,
            truncated: event.status.truncated,
            watch_failure_count: event.status.watch_failure_count,
            scan_failure_count: event.status.scan_failure_count,
        }
    }
}

fn log_file_index_event(event: FileIndexEvent) {
    if event.status.health == FileIndexHealth::Ready {
        return;
    }
    let message = format!(
        "reason={:?} generation={} entries={} truncated={} roots={}/{} watch_failures={} scan_failures={}",
        event.reason,
        event.status.generation,
        event.status.entry_count,
        event.status.truncated,
        event.status.watched_root_count,
        event.status.requested_root_count,
        event.status.watch_failure_count,
        event.status.scan_failure_count,
    );
    match event.status.health {
        FileIndexHealth::Ready => {}
        FileIndexHealth::Degraded => crate::diagnostics::warn("file index rebuild", &message),
        FileIndexHealth::Error => crate::diagnostics::error("file index rebuild", &message),
    }
}

fn update_main_file_index_status(main: &crate::ui::MainWindow, event: FileIndexEvent) {
    let messages = main.global::<I18n>();
    if let Some((message, error)) = file_index_feedback(&messages, event) {
        super::set_main_status(main, message, error);
    } else if owns_file_index_feedback(&messages, &main.get_status_text()) {
        super::set_main_status(main, "".into(), false);
    }
}

fn update_launcher_file_index_status(launcher: &LauncherWindow, event: FileIndexEvent) {
    let messages = launcher.global::<I18n>();
    if let Some((message, error)) = file_index_feedback(&messages, event) {
        set_launcher_status(launcher, message, error);
    } else if owns_file_index_feedback(&messages, &launcher.get_status_text()) {
        set_launcher_status(launcher, "".into(), false);
    }
}

fn file_index_feedback(messages: &I18n<'_>, event: FileIndexEvent) -> Option<(SharedString, bool)> {
    if file_index_io_failed(event) {
        Some((
            messages.invoke_file_search_index_degraded(),
            file_index_feedback_is_error(event),
        ))
    } else if event.status.truncated {
        Some((messages.invoke_file_search_index_truncated(), false))
    } else {
        None
    }
}

fn owns_file_index_feedback(messages: &I18n<'_>, current: &SharedString) -> bool {
    current == &messages.invoke_file_search_index_degraded()
        || current == &messages.invoke_file_search_index_truncated()
}

const fn file_index_io_failed(event: FileIndexEvent) -> bool {
    event.status.watch_failure_count > 0 || event.status.scan_failure_count > 0
}

const fn file_index_feedback_is_error(event: FileIndexEvent) -> bool {
    file_index_io_failed(event) && matches!(event.status.health, FileIndexHealth::Error)
}

fn is_file_query(query: &str) -> bool {
    matches!(search::Query::parse(query), search::Query::Files(_))
}

struct ActivationContext {
    windows: UiHandles,
    state: Arc<Mutex<State>>,
    totp_repository: Arc<TotpRepository>,
    clipboard_history: Arc<ClipboardHistory>,
    preferences: Arc<Mutex<Preferences>>,
    screenshot_session: Arc<screenshots::Session>,
    shell_session: Arc<ShellSession>,
}

fn wire_activation(launcher: &LauncherWindow, context: ActivationContext) {
    launcher.on_activate_result(move |index| {
        let action = usize::try_from(index).ok().and_then(|index| {
            context
                .state
                .lock_recover()
                .result(index)
                .map(|row| row.action.clone())
        });
        if let Some(action) = action {
            execute_action(action, &context);
        }
    });
}

fn execute_action(action: Action, context: &ActivationContext) {
    match action {
        Action::Launch { id, action_id } => applications::launch(
            &context.windows,
            &context.state,
            &id,
            LaunchOrigin::Launcher,
            action_id,
        ),
        Action::OpenPath(path) => {
            open_desktop_path(&context.windows.launcher, &context.state, path, false);
        }
        Action::RevealPath(path) => {
            open_desktop_path(&context.windows.launcher, &context.state, path, true);
        }
        Action::CopyText(text) => copy_plain_text(&context.windows.launcher, text),
        Action::CopyClipboard(id) => {
            copy_clipboard_item(&context.windows.launcher, &context.clipboard_history, id);
        }
        Action::ToggleClipboardPin(_) | Action::RemoveClipboard(_) => {}
        Action::EditClipboardImage(id) => {
            if let Some(ClipboardPreview::Image(image)) = context.clipboard_history.preview(id) {
                screenshots::start_clipboard_image(
                    &context.windows,
                    &context.screenshot_session,
                    image,
                );
            }
        }
        Action::EditCurrentClipboardImage => screenshots::start_current_clipboard_image(
            &context.windows,
            &context.screenshot_session,
        ),
        Action::OpenImageFile => {
            screenshots::choose_image_file(&context.windows, &context.screenshot_session);
        }
        Action::CopyTotp(id) => totp::copy(
            &context.windows,
            &context.state,
            &context.totp_repository,
            &context.preferences,
            id,
            CopyTarget::Launcher,
        ),
        Action::AddTotp => open_add_totp(&context.windows.launcher),
        Action::OpenWorkspace(page) => open_workspace(&context.windows, page),
        Action::Reindex => {
            applications::start_scan(&context.windows, &context.state, &context.totp_repository);
        }
        Action::RunShell(command) => run_shell(
            &context.windows.launcher,
            &context.preferences,
            &context.shell_session,
            command,
        ),
        Action::CaptureScreenshot(target, delay) => {
            screenshots::start_capture(
                &context.windows,
                &context.screenshot_session,
                screenshots::CaptureOrigin::Launcher,
                target,
                delay,
            );
        }
        Action::Quit => {
            if let Some(launcher) = context.windows.launcher.upgrade() {
                launcher.invoke_quit();
            }
        }
    }
}

fn open_add_totp(launcher: &slint::Weak<LauncherWindow>) {
    let Some(launcher) = launcher.upgrade() else {
        return;
    };
    launcher.invoke_open_totp_form("".into());
}

fn open_workspace(windows: &UiHandles, page: WorkspacePage) {
    if let Some(launcher) = windows.launcher.upgrade() {
        crate::ui::runtime::hide_launcher(&launcher);
    }
    if let Some(main) = windows.main.upgrade() {
        main.invoke_navigate_to(match page {
            WorkspacePage::Totp => 1,
            WorkspacePage::Settings => 2,
        });
        crate::ui::runtime::show_main(&main);
    }
}

fn wire_secondary_actions(
    launcher: &LauncherWindow,
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
    clipboard_history: &Arc<ClipboardHistory>,
    screenshot_session: &Arc<screenshots::Session>,
) {
    let weak = launcher.as_weak();
    let windows = windows.clone();
    let state = Arc::clone(state);
    let totp_repository = Arc::clone(totp_repository);
    let clipboard_history = Arc::clone(clipboard_history);
    let screenshot_session = Arc::clone(screenshot_session);
    launcher.on_activate_secondary(move |index, action_index| {
        let action = usize::try_from(index).ok().and_then(|index| {
            let action_index = usize::try_from(action_index).ok()?;
            state
                .lock_recover()
                .result(index)
                .and_then(|result| result.secondary_actions.get(action_index))
                .map(|secondary| secondary.action.clone())
        });
        match action {
            Some(Action::Launch { id, action_id }) => {
                applications::launch(&windows, &state, &id, LaunchOrigin::Launcher, action_id);
            }
            Some(Action::OpenPath(path)) => open_desktop_path(&weak, &state, path, false),
            Some(Action::RevealPath(path)) => open_desktop_path(&weak, &state, path, true),
            Some(Action::OpenWorkspace(page)) => {
                if let Some(launcher) = weak.upgrade() {
                    launcher.set_status_text(match page {
                        WorkspacePage::Totp => {
                            launcher.global::<I18n>().invoke_search_manage_totp()
                        }
                        WorkspacePage::Settings => {
                            launcher.global::<I18n>().invoke_search_open_settings()
                        }
                    });
                    launcher.invoke_open_main();
                }
            }
            Some(Action::CopyText(text)) => copy_plain_text(&weak, text),
            Some(Action::CopyClipboard(id)) => copy_clipboard_item(&weak, &clipboard_history, id),
            Some(Action::ToggleClipboardPin(id)) => {
                let Some(_) = clipboard_history.toggle_pin(id) else {
                    return;
                };
                if let Some(ui) = windows.clipboard.upgrade() {
                    ui.invoke_refresh();
                }
                if let Some(launcher) = weak.upgrade() {
                    let query = state.lock_recover().query.clone();
                    refresh(&launcher, &state, &totp_repository, &query);
                }
            }
            Some(Action::RemoveClipboard(id)) => {
                if !clipboard_history.remove(id) {
                    return;
                }
                if let Some(ui) = windows.clipboard.upgrade() {
                    ui.invoke_refresh();
                }
                if let Some(launcher) = weak.upgrade() {
                    let query = state.lock_recover().query.clone();
                    refresh(&launcher, &state, &totp_repository, &query);
                    set_launcher_status(
                        &launcher,
                        launcher.global::<I18n>().invoke_clipboard_item_removed(),
                        false,
                    );
                }
            }
            Some(Action::EditClipboardImage(id)) => {
                if let Some(ClipboardPreview::Image(image)) = clipboard_history.preview(id) {
                    screenshots::start_clipboard_image(&windows, &screenshot_session, image);
                }
            }
            Some(Action::CaptureScreenshot(target, delay)) => {
                screenshots::start_capture(
                    &windows,
                    &screenshot_session,
                    screenshots::CaptureOrigin::Launcher,
                    target,
                    delay,
                );
            }
            _ => {}
        }
    });
}

fn wire_action_palette(launcher: &LauncherWindow, state: &Arc<Mutex<State>>) {
    let weak = launcher.as_weak();
    let state = Arc::clone(state);
    launcher.on_selected_result_changed(move |index| {
        if let Some(launcher) = weak.upgrade() {
            update_result_actions(&launcher, &state, index);
        }
    });
}

fn update_result_actions(launcher: &LauncherWindow, state: &Arc<Mutex<State>>, index: i32) {
    let actions = usize::try_from(index)
        .ok()
        .and_then(|index| {
            state
                .lock_recover()
                .result(index)
                .map(|result| result.secondary_actions.clone())
        })
        .unwrap_or_default()
        .into_iter()
        .map(|action| LauncherActionItem {
            label: action.label.into(),
            glyph: action.glyph.into(),
        })
        .collect::<Vec<_>>();
    launcher.set_result_actions(ModelRc::new(VecModel::from(actions)));
    launcher.set_selected_action_index(0);
}

fn copy_plain_text(weak: &slint::Weak<LauncherWindow>, text: String) {
    let result = (|| -> anyhow::Result<()> {
        let mut clipboard =
            arboard::Clipboard::new().context("failed to access the system clipboard")?;
        clipboard
            .set_text(text)
            .context("failed to copy the launcher result")
    })();
    if let Some(launcher) = weak.upgrade() {
        let messages = launcher.global::<I18n>();
        match result {
            Ok(()) => {
                set_launcher_status(&launcher, messages.invoke_result_copied(), false);
                crate::ui::runtime::hide_launcher(&launcher);
            }
            Err(error) => {
                crate::diagnostics::error("launcher result copy", &format!("{error:#}"));
                set_launcher_status(&launcher, messages.invoke_result_copy_failed(), true);
            }
        }
    }
}

fn copy_clipboard_item(weak: &slint::Weak<LauncherWindow>, history: &ClipboardHistory, id: u64) {
    let result = history.copy(id);
    if let Some(launcher) = weak.upgrade() {
        let messages = launcher.global::<I18n>();
        match result {
            Ok(()) => {
                set_launcher_status(&launcher, messages.invoke_result_copied(), false);
                crate::ui::runtime::hide_launcher(&launcher);
            }
            Err(error) => {
                crate::diagnostics::error("clipboard history restore", &format!("{error:#}"));
                set_launcher_status(&launcher, messages.invoke_result_copy_failed(), true);
            }
        }
    }
}

fn open_desktop_path(
    weak: &slint::Weak<LauncherWindow>,
    state: &Arc<Mutex<State>>,
    path: std::path::PathBuf,
    reveal: bool,
) {
    let weak = weak.clone();
    let state = Arc::clone(state);
    let epoch = state.lock_recover().search_jobs.epoch();
    worker::run(
        "oksyd-open-path",
        move || {
            if reveal {
                crate::platform::open::reveal(&path)
            } else {
                crate::platform::open::open(&path)
            }
        },
        move |result| {
            let Some(launcher) = weak.upgrade() else {
                return;
            };
            if state.lock_recover().search_jobs.epoch() != epoch {
                return;
            }
            let messages = launcher.global::<I18n>();
            match result {
                Ok(()) => {
                    set_launcher_status(&launcher, messages.invoke_result_location_opened(), false);
                    crate::ui::runtime::hide_launcher(&launcher);
                }
                Err(error) => {
                    crate::diagnostics::error("launcher path open", &format!("{error:#}"));
                    set_launcher_status(
                        &launcher,
                        messages.invoke_result_location_open_failed(),
                        true,
                    );
                }
            }
        },
    );
}

pub(super) fn refresh(
    launcher: &LauncherWindow,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
    query_text: &str,
) {
    refresh_impl(launcher, state, totp_repository, query_text, true);
}

fn refresh_query(
    launcher: &LauncherWindow,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
    query_text: &str,
) {
    refresh_impl(launcher, state, totp_repository, query_text, false);
}

fn refresh_impl(
    launcher: &LauncherWindow,
    state: &Arc<Mutex<State>>,
    totp_repository: &Arc<TotpRepository>,
    query_text: &str,
    preserve_selection: bool,
) {
    let labels = search_labels(&launcher.global::<I18n>());
    if launcher.get_status_error()
        && launcher.get_status_text() == launcher.global::<I18n>().invoke_search_failed()
    {
        set_launcher_status(launcher, "".into(), false);
    }
    let previous_index = launcher.get_selected_index();
    let mut guard = state.lock_recover();
    let selected_id = preserve_selection
        .then_some(previous_index)
        .and_then(|index| usize::try_from(index).ok())
        .and_then(|index| guard.current_results.get(index))
        .map(|result| result.id.clone());
    query_text.clone_into(&mut guard.query);
    let work = match search::Query::parse(query_text) {
        search::Query::Files(input) => Some(jobs::Work::Files {
            input: input.to_owned(),
            files: guard.files.read(),
            favorites: guard.favorites.clone(),
        }),
        search::Query::Calculator(input) => Some(jobs::Work::Calculator(input.into())),
        _ => None,
    };
    if let Some(work) = work {
        let start = guard.search_jobs.submit(jobs::Request {
            work,
            labels,
            selected_id,
        });
        guard.current_results.clear();
        drop(guard);
        launcher.set_search_pending(true);
        launcher.set_action_mode(false);
        launcher.set_result_actions(ModelRc::default());
        launcher.set_results(ModelRc::default());
        if start {
            jobs::start(launcher, state);
        }
        return;
    }

    guard.search_jobs.cancel();
    let applications = guard.applications.clone();
    let clipboard = guard.clipboard.clone();
    let files = guard.files.clone();
    let favorites = guard.favorites.clone();
    let usage = guard.usage.active_snapshot();
    drop(guard);
    let accounts = totp_repository.snapshot();
    let results = search::query(
        query_text,
        &labels,
        search::SearchSources {
            applications: &applications,
            accounts: &accounts,
            usage: usage.as_ref(),
            favorites: &favorites,
            clipboard: &clipboard,
            files: &files,
        },
    );
    present_results(launcher, state, results, selected_id.as_deref(), None);
}

fn present_results(
    launcher: &LauncherWindow,
    state: &Arc<Mutex<State>>,
    results: Vec<search::LauncherResult>,
    selected_id: Option<&str>,
    file_generation: Option<u64>,
) {
    let retained_index =
        retained_result_index(selected_id, results.iter().map(|result| result.id.as_str()));
    let selected_index = retained_index.unwrap_or(0);
    let selection_preserved = retained_index.is_some();
    let (scanning, clipboard) = {
        let state = state.lock_recover();
        (state.scanning, state.clipboard.clone())
    };
    let ui_results = results
        .iter()
        .map(|result| {
            let (icon, preview_kind, preview_text, preview_image) =
                result_visuals(result, &clipboard);
            ResultItem {
                kind: result_kind(&result.action),
                id: SharedString::from(&result.id),
                title: SharedString::from(&result.title),
                subtitle: SharedString::from(&result.subtitle),
                badge: SharedString::from(&result.badge),
                glyph: SharedString::from(&result.glyph),
                icon,
                preview_kind,
                preview_text: preview_text.into(),
                preview_image,
                secondary_action: result
                    .secondary_actions
                    .first()
                    .map_or_else(SharedString::new, |action| {
                        SharedString::from(&action.label)
                    }),
                secondary_glyph: result
                    .secondary_actions
                    .first()
                    .map_or_else(SharedString::new, |action| {
                        SharedString::from(&action.glyph)
                    }),
                pinnable: result.pinnable,
                pinned: result.pinned,
            }
        })
        .collect::<Vec<_>>();
    {
        let mut state = state.lock_recover();
        state.current_results = results;
        state.file_results_generation = file_generation;
    }
    launcher.set_search_pending(false);
    launcher.set_results(ModelRc::new(VecModel::from(ui_results)));
    launcher.set_selected_index(selected_index);
    if selection_preserved {
        launcher.invoke_reveal_selected_result();
    } else {
        launcher.invoke_reset_result_scroll();
    }
    launcher.set_action_mode(false);
    update_result_actions(launcher, state, selected_index);
    launcher.set_indexing(scanning);
}

fn result_kind(action: &Action) -> ResultKind {
    match action {
        Action::Launch { .. } => ResultKind::Application,
        Action::OpenPath(_) | Action::RevealPath(_) => ResultKind::Path,
        Action::CopyTotp(_) => ResultKind::Code,
        Action::RunShell(_) => ResultKind::Shell,
        Action::CopyClipboard(_) | Action::ToggleClipboardPin(_) | Action::RemoveClipboard(_) => {
            ResultKind::Clipboard
        }
        Action::CopyText(_) => ResultKind::CopyText,
        Action::AddTotp => ResultKind::AddAccount,
        Action::OpenWorkspace(_) => ResultKind::Workspace,
        Action::Reindex => ResultKind::Refresh,
        Action::CaptureScreenshot(_, _) => ResultKind::Capture,
        Action::EditClipboardImage(_)
        | Action::EditCurrentClipboardImage
        | Action::OpenImageFile => ResultKind::EditImage,
        Action::Quit => ResultKind::Quit,
    }
}

fn result_visuals(
    result: &search::LauncherResult,
    clipboard: &ClipboardHistory,
) -> (slint::Image, i32, String, slint::Image) {
    let Action::CopyClipboard(id) = &result.action else {
        return (
            icons::load(result.icon_path.as_deref()),
            0,
            String::new(),
            slint::Image::default(),
        );
    };
    match clipboard.preview(*id) {
        Some(ClipboardPreview::Text(text)) => {
            (slint::Image::default(), 1, text, slint::Image::default())
        }
        Some(ClipboardPreview::Image(_)) => {
            let image = clipboard
                .thumbnail(*id)
                .as_ref()
                .and_then(clipboard_image)
                .unwrap_or_default();
            (image.clone(), 2, String::new(), image)
        }
        None => (
            slint::Image::default(),
            0,
            String::new(),
            slint::Image::default(),
        ),
    }
}

pub(super) fn clipboard_image(image: &ClipboardImageData) -> Option<slint::Image> {
    let width = u32::try_from(image.width).ok()?;
    let height = u32::try_from(image.height).ok()?;
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&image.bytes, width, height);
    Some(slint::Image::from_rgba8(buffer))
}

fn retained_result_index<'a>(
    selected_id: Option<&str>,
    mut result_ids: impl Iterator<Item = &'a str>,
) -> Option<i32> {
    let selected_id = selected_id?;
    result_ids
        .position(|result_id| result_id == selected_id)
        .and_then(|index| i32::try_from(index).ok())
}

fn search_labels(messages: &I18n<'_>) -> search::SearchLabels {
    search::SearchLabels {
        shell_command: messages.invoke_search_shell_command().to_string(),
        shell_description: messages.invoke_search_shell_description().to_string(),
        calculator_badge: messages.invoke_search_calculator_badge().to_string(),
        calculator_description: messages.invoke_search_calculator_description().to_string(),
        clipboard_badge: messages.invoke_search_clipboard_badge().to_string(),
        clipboard_text: messages.invoke_search_clipboard_text().to_string(),
        clipboard_image: messages.invoke_search_clipboard_image().to_string(),
        clipboard_pin: messages.invoke_search_clipboard_pin().to_string(),
        clipboard_unpin: messages.invoke_search_clipboard_unpin().to_string(),
        clipboard_edit: messages.invoke_search_clipboard_edit().to_string(),
        clipboard_remove: messages.invoke_search_clipboard_remove().to_string(),
        captured_just_now: messages.invoke_search_captured_just_now().to_string(),
        captured_today: messages.invoke_search_captured_today().to_string(),
        captured_older: messages.invoke_search_captured_older().to_string(),
        file: messages.invoke_search_file().to_string(),
        folder: messages.invoke_search_folder().to_string(),
        modified_today: messages.invoke_search_modified_today().to_string(),
        modified_yesterday: messages.invoke_search_modified_yesterday().to_string(),
        modified_older: messages.invoke_search_modified_older().to_string(),
        show_file_location: messages.invoke_search_show_file_location().to_string(),
        copy_file_path: messages.invoke_search_copy_file_path().to_string(),
        configure_file_search: messages.invoke_search_configure_file_search().to_string(),
        file_search_limited: messages.invoke_search_file_search_limited().to_string(),
        application_badge: messages.invoke_search_application_badge().to_string(),
        show_application_location: messages
            .invoke_search_show_application_location()
            .to_string(),
        copy_totp: messages.invoke_search_copy_totp().to_string(),
        add_totp: messages.invoke_search_add_totp().to_string(),
        add_totp_description: messages.invoke_search_add_totp_description().to_string(),
        manage_totp: messages.invoke_search_manage_totp().to_string(),
        manage_totp_description: messages.invoke_search_manage_totp_description().to_string(),
        open_settings: messages.invoke_search_open_settings().to_string(),
        open_settings_description: messages
            .invoke_search_open_settings_description()
            .to_string(),
        rebuild_index: messages.invoke_search_rebuild_index().to_string(),
        rebuild_index_description: messages
            .invoke_search_rebuild_index_description()
            .to_string(),
        system_badge: messages.invoke_search_system_badge().to_string(),
        capture_area: messages.invoke_search_capture_area().to_string(),
        capture_area_description: messages
            .invoke_search_capture_area_description()
            .to_string(),
        capture_screen: messages.invoke_search_capture_screen().to_string(),
        capture_screen_description: messages
            .invoke_search_capture_screen_description()
            .to_string(),
        capture_window: messages.invoke_search_capture_window().to_string(),
        capture_window_description: messages
            .invoke_search_capture_window_description()
            .to_string(),
        capture_delayed: messages.invoke_search_capture_delayed().to_string(),
        edit_clipboard_image: messages.invoke_search_edit_clipboard_image().to_string(),
        edit_clipboard_image_description: messages
            .invoke_search_edit_clipboard_image_description()
            .to_string(),
        open_image_editor: messages.invoke_search_open_image_editor().to_string(),
        open_image_editor_description: messages
            .invoke_search_open_image_editor_description()
            .to_string(),
        quit: messages.invoke_search_quit().to_string(),
        quit_description: messages.invoke_search_quit_description().to_string(),
    }
}

fn run_shell(
    weak: &slint::Weak<LauncherWindow>,
    preferences: &Arc<Mutex<Preferences>>,
    session: &Arc<ShellSession>,
    command: String,
) {
    if command.trim().is_empty() {
        if let Some(launcher) = weak.upgrade() {
            let message = launcher.global::<I18n>().invoke_shell_command_required();
            set_launcher_status(&launcher, message, true);
        }
        return;
    }
    show_shell_running(weak, &command);
    let preferences = preferences.lock_recover();
    let options = shell::ExecutionOptions {
        executable: preferences.shell_executable().map(ToOwned::to_owned),
        timeout: Duration::from_secs(u64::from(preferences.shell_timeout_seconds())),
    };
    drop(preferences);
    let (execution_id, cancellation) = session.begin();
    start_shell_task(
        weak.clone(),
        Arc::clone(session),
        execution_id,
        cancellation,
        options,
        command,
    );
}

fn show_shell_running(weak: &slint::Weak<LauncherWindow>, command: &str) {
    if let Some(launcher) = weak.upgrade() {
        launcher.set_busy(true);
        launcher.set_show_shell_output(true);
        launcher.invoke_reset_shell_output_scroll();
        let messages = launcher.global::<I18n>();
        launcher.set_shell_output(messages.invoke_shell_running_output(command.into()));
        set_launcher_status(&launcher, messages.invoke_shell_running(), false);
    }
}

fn start_shell_task(
    weak: slint::Weak<LauncherWindow>,
    session: Arc<ShellSession>,
    execution_id: u64,
    cancellation: shell::CancellationToken,
    options: shell::ExecutionOptions,
    command: String,
) {
    let timeout_seconds = options.timeout.as_secs();
    let progress_window = weak.clone();
    let progress_session = Arc::clone(&session);
    let task_command = command.clone();
    worker::run(
        "oksyd-shell",
        move || {
            shell::execute_with_options(&task_command, &options, &cancellation, |stdout, stderr| {
                queue_shell_progress(
                    &progress_window,
                    &progress_session,
                    execution_id,
                    &task_command,
                    stdout,
                    stderr,
                );
            })
        },
        move |result| {
            // Check on the UI thread: another command may have started while
            // completion was waiting in the event queue.
            if !session.finish(execution_id) {
                return;
            }
            let Some(launcher) = weak.upgrade() else {
                return;
            };
            launcher.set_busy(false);
            if !launcher.get_show_shell_output() {
                return;
            }
            match result {
                Ok(output) => show_shell_result(&launcher, &command, timeout_seconds, output),
                Err(error) => {
                    crate::diagnostics::error("shell execution", &format!("{error:#}"));
                    let messages = launcher.global::<I18n>();
                    launcher.set_shell_output(messages.invoke_shell_error_output(command.into()));
                    set_launcher_status(&launcher, messages.invoke_shell_execution_failed(), true);
                }
            }
        },
    );
}

fn queue_shell_progress(
    weak: &slint::Weak<LauncherWindow>,
    session: &Arc<ShellSession>,
    execution_id: u64,
    command: &str,
    stdout: shell::CapturedStream,
    stderr: shell::CapturedStream,
) {
    if !session.claim_progress(execution_id) {
        return;
    }
    let command = command.to_owned();
    let completion_session = Arc::clone(session);
    if weak
        .upgrade_in_event_loop(move |launcher| {
            if completion_session.finish_progress(execution_id)
                && launcher.window().is_visible()
                && launcher.get_show_shell_output()
            {
                let messages = launcher.global::<I18n>();
                let body = shell_streams(&messages, stdout, stderr, "".into());
                launcher
                    .set_shell_output(messages.invoke_shell_progress_output(command.into(), body));
            }
        })
        .is_err()
    {
        session.finish_progress(execution_id);
    }
}

fn show_shell_result(
    launcher: &LauncherWindow,
    command: &str,
    timeout_seconds: u64,
    output: shell::ShellOutput,
) {
    let messages = launcher.global::<I18n>();
    let exit = output.exit_code.map_or_else(
        || messages.invoke_process_terminated_by_signal(),
        |code| messages.invoke_exit_code(code),
    );
    let body = shell_streams(
        &messages,
        output.stdout,
        output.stderr,
        messages.invoke_shell_no_output(),
    );
    launcher.set_shell_output(messages.invoke_shell_result_output(command.into(), body, exit));
    let (status, error) = match output.termination {
        shell::Termination::Exited if output.success => (messages.invoke_shell_completed(), false),
        shell::Termination::Exited => (messages.invoke_shell_failed(), true),
        shell::Termination::Cancelled => (messages.invoke_shell_cancelled(), false),
        shell::Termination::TimedOut => (
            messages.invoke_shell_timed_out(i32::try_from(timeout_seconds).unwrap_or(i32::MAX)),
            true,
        ),
    };
    set_launcher_status(launcher, status, error);
}

fn shell_streams(
    messages: &I18n<'_>,
    stdout: shell::CapturedStream,
    stderr: shell::CapturedStream,
    empty: SharedString,
) -> SharedString {
    let format_stream = |stream: shell::CapturedStream| {
        if stream.truncated {
            messages.invoke_shell_truncated_output(stream.text.into())
        } else {
            stream.text.into()
        }
    };
    let stdout = format_stream(stdout);
    let stderr = format_stream(stderr);
    match (stdout.is_empty(), stderr.is_empty()) {
        (true, true) => empty,
        (false, true) => stdout,
        (true, false) => messages.invoke_shell_stderr_output(stderr),
        (false, false) => {
            format!("{stdout}\n{}", messages.invoke_shell_stderr_output(stderr)).into()
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::providers::files::{
        FileIndexEvent, FileIndexHealth, FileIndexRebuildReason, FileIndexStatus,
    };

    #[test]
    fn stale_shell_completion_or_progress_cannot_finish_a_new_command() {
        let session = super::ShellSession::default();
        let (old_id, old_token) = session.begin();
        assert!(session.claim_progress(old_id));
        let (id, token) = session.begin();
        assert!(old_token.is_cancelled());
        assert!(!token.is_cancelled());
        assert!(session.claim_progress(id));
        assert!(!session.finish_progress(old_id));
        assert!(!session.finish(old_id));
        assert!(!session.claim_progress(id));
        assert!(session.finish_progress(id));
        assert!(session.finish(id));
        assert!(!session.finish(id));
        assert!(!session.claim_progress(id));
    }

    #[test]
    fn stop_preserves_the_result_but_dismissal_invalidates_it() {
        let session = super::ShellSession::default();
        let (stopped, token) = session.begin();
        session.cancel();
        assert!(token.is_cancelled());
        assert!(session.finish(stopped));

        let (dismissed, token) = session.begin();
        assert!(session.dismiss());
        assert!(token.is_cancelled());
        assert!(!session.finish(dismissed));
    }

    #[test]
    fn file_index_refresh_scope_matches_the_file_provider_prefix() {
        assert!(super::is_file_query("/"));
        assert!(super::is_file_query("/report"));
        assert!(super::is_file_query("   /report"));
        assert!(!super::is_file_query(""));
        assert!(!super::is_file_query("report"));
    }

    #[test]
    fn background_refresh_retains_the_selected_stable_result() {
        let result_ids = ["file:/one", "file:/two", "file:/three"];

        assert_eq!(
            super::retained_result_index(Some("file:/two"), result_ids.into_iter()),
            Some(1)
        );
        assert_eq!(
            super::retained_result_index(Some("file:/missing"), result_ids.into_iter()),
            None
        );
        assert_eq!(
            super::retained_result_index(None, result_ids.into_iter()),
            None
        );
    }

    #[test]
    fn only_unavailable_file_index_feedback_is_an_error() {
        let event = |health| FileIndexEvent {
            reason: FileIndexRebuildReason::Configuration,
            status: FileIndexStatus {
                health,
                watch_failure_count: 1,
                ..FileIndexStatus::default()
            },
        };

        assert!(!super::file_index_feedback_is_error(event(
            FileIndexHealth::Degraded
        )));
        assert!(super::file_index_feedback_is_error(event(
            FileIndexHealth::Error
        )));
    }
}
