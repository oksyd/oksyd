use std::{
    cell::Cell,
    collections::BTreeSet,
    rc::Rc,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};
use zeroize::Zeroizing;

use crate::{
    i18n::Preferences,
    platform::file_dialog::{FileDialogKind, FileDialogOptions, choose_file},
    process::CancellationToken,
    providers::clipboard,
    providers::totp::{
        AccountEdit, Algorithm, CodeSettings, CurrentCode, PreparedImport, TotpRepository,
        parse_provisioning_uri,
    },
    screenshots::{ScreenshotDocument, ScreenshotEditorDocument, Selection},
    ui::{I18n, LauncherWindow, MainWindow, TotpItem},
    worker::{self, RecoverLock},
};

use super::{
    CopyTarget, FormOrigin, State, UiHandles, refresh_all, set_launcher_status, set_main_status,
};

#[derive(Clone, Copy)]
pub(super) struct Dependencies<'a> {
    pub windows: &'a UiHandles,
    pub state: &'a Arc<Mutex<State>>,
    pub repository: &'a Arc<TotpRepository>,
    pub preferences: &'a Arc<Mutex<Preferences>>,
}

pub(super) fn wire(main: &MainWindow, launcher: &LauncherWindow, dependencies: Dependencies<'_>) {
    let Dependencies {
        windows,
        state,
        repository,
        preferences,
    } = dependencies;
    wire_reveal(main, repository);
    wire_copy_cancellation(main, launcher, state, windows);
    wire_import_preview(main, launcher);
    let history = Arc::clone(&state.lock_recover().clipboard);
    wire_qr_import(main, launcher, windows, &history);
    wire_backup(main, state, repository);
    wire_management(main, windows, state, repository);
    let windows_main = windows.clone();
    let state_main = Arc::clone(state);
    let repository_main = Arc::clone(repository);
    let preferences_main = Arc::clone(preferences);
    main.on_save_totp(
        move |id, name, issuer, secret, algorithm, digits, period, copy_after| {
            save(
                &windows_main,
                &state_main,
                &repository_main,
                &preferences_main,
                SaveRequest {
                    id: id.to_string(),
                    name: name.to_string(),
                    issuer: issuer.to_string(),
                    secret: Zeroizing::new(secret.to_string()),
                    algorithm,
                    digits,
                    period,
                    origin: FormOrigin::Main,
                    copy_after,
                },
            );
        },
    );

    let windows_launcher = windows.clone();
    let state_launcher = Arc::clone(state);
    let repository_launcher = Arc::clone(repository);
    let preferences_launcher = Arc::clone(preferences);
    launcher.on_save_totp(
        move |_, name, issuer, secret, algorithm, digits, period, copy_after| {
            save(
                &windows_launcher,
                &state_launcher,
                &repository_launcher,
                &preferences_launcher,
                SaveRequest {
                    id: String::new(),
                    name: name.to_string(),
                    issuer: issuer.to_string(),
                    secret: Zeroizing::new(secret.to_string()),
                    algorithm,
                    digits,
                    period,
                    origin: FormOrigin::Launcher,
                    copy_after,
                },
            );
        },
    );

    let windows_copy = windows.clone();
    let state_copy = Arc::clone(state);
    let repository_copy = Arc::clone(repository);
    let preferences_copy = Arc::clone(preferences);
    main.on_copy_totp(move |id| {
        copy(
            &windows_copy,
            &state_copy,
            &repository_copy,
            &preferences_copy,
            id.to_string(),
            CopyTarget::Main,
        );
    });

    let windows_delete = windows.clone();
    let state_delete = Arc::clone(state);
    let repository_delete = Arc::clone(repository);
    main.on_delete_totp(move |id| {
        delete(
            &windows_delete,
            &state_delete,
            &repository_delete,
            id.to_string(),
        );
    });
}

#[derive(Clone)]
struct BackupDialogLabels {
    export_title: String,
    export_accept: String,
    import_title: String,
    import_accept: String,
    filter: String,
}

fn wire_reveal(main: &MainWindow, repository: &Arc<TotpRepository>) {
    let weak = main.as_weak();
    main.on_tick_totp(move || {
        if let Some(main) = weak.upgrade()
            && let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH)
        {
            // Split the clock so Slint never rounds epoch-sized numbers to f32.
            let seconds = now.as_secs();
            main.set_totp_clock_day(i32::try_from(seconds / 86_400).unwrap_or_default());
            main.set_totp_clock_second(i32::try_from(seconds % 86_400).unwrap_or_default());
        }
    });
    let weak = main.as_weak();
    let repository = Arc::clone(repository);
    // A system keyring can wait on an unlock dialog. Serialize reads and
    // coalesce rapid changes to the latest still-visible request.
    let reading = Rc::new(Cell::new(false));
    main.on_reveal_totp(move || {
        if reading.replace(true) {
            return;
        }
        let active = Rc::clone(&reading);
        let ui = weak.clone();
        let repository = Arc::clone(&repository);
        let load = async move {
            while let Some(main) = ui.upgrade() {
                let id = main.get_totp_revealed_id().to_string();
                if id.is_empty() || !main.window().is_visible() || main.get_active_page() != 1 {
                    break;
                }
                let generation = main.get_totp_reveal_generation();
                drop(main);
                let accounts = Arc::clone(&repository);
                let result = worker::unblock("oksyd-totp-reveal", move || {
                    accounts.current_code_with_validity(&id)
                })
                .await;
                let Some(main) = ui.upgrade() else {
                    break;
                };
                if main.get_totp_reveal_generation() != generation {
                    continue;
                }
                if main.window().is_visible() && main.get_active_page() == 1 {
                    present_code(&main, generation, result);
                }
                break;
            }
            active.set(false);
        };
        if let Err(error) = slint::spawn_local(load) {
            reading.set(false);
            crate::diagnostics::error("TOTP reveal", &error.to_string());
            if let Some(main) = weak.upgrade() {
                reveal_failed(&main);
            }
        }
    });
}

fn reveal_failed(main: &MainWindow) {
    main.invoke_conceal_totp();
    set_main_status(
        main,
        main.global::<I18n>().invoke_totp_reveal_failed(),
        true,
    );
}

fn present_code(main: &MainWindow, generation: i32, result: Result<CurrentCode>) {
    let Ok(code) = result else {
        reveal_failed(main);
        return;
    };
    let Ok(remaining) = code.valid_until.duration_since(SystemTime::now()) else {
        main.invoke_conceal_totp();
        return;
    };
    let (left, right) = code.value.split_at(code.value.len() / 2);
    main.set_totp_revealed_value(format!("{left} {right}").into());
    let weak = main.as_weak();
    slint::Timer::single_shot(remaining.min(Duration::from_secs(10)), move || {
        if let Some(main) = weak.upgrade()
            && main.get_totp_reveal_generation() == generation
        {
            main.invoke_conceal_totp();
        }
    });
}

fn wire_backup(main: &MainWindow, state: &Arc<Mutex<State>>, repository: &Arc<TotpRepository>) {
    let pending = Rc::new(Cell::new(None::<PreparedImport>));
    let pending_for_cancel = Rc::clone(&pending);
    main.on_cancel_totp_backup(move || {
        pending_for_cancel.take();
    });

    let weak = main.as_weak();
    let state = Arc::clone(state);
    let repository = Arc::clone(repository);
    main.on_backup_totp(move |mode, password| {
        let password = Zeroizing::new(password.to_string());
        if mode != 2 && password.chars().count() < 12 {
            if let Some(main) = weak.upgrade() {
                main.set_totp_backup_error(main.global::<I18n>().invoke_vault_password_too_short());
            }
            return;
        }
        let Some(main) = weak.upgrade() else { return };
        if main.get_totp_backup_busy() {
            return;
        }
        let reviewed = pending.take();
        main.set_totp_backup_busy(true);
        main.set_totp_backup_error("".into());
        let labels = backup_labels(&main.global::<I18n>());
        let weak = weak.clone();
        let state = Arc::clone(&state);
        let repository = Arc::clone(&repository);
        let accounts = Arc::clone(&repository);
        let pending = Rc::clone(&pending);
        worker::run(
            "oksyd-totp-backup",
            move || perform_backup(mode, &password, &labels, &accounts, reviewed),
            move |result| {
                let Some(main) = weak.upgrade() else {
                    return;
                };
                main.set_totp_backup_busy(false);
                main.set_totp_backup_password("".into());
                main.set_totp_backup_confirmation("".into());
                main.set_totp_backup_password_visible(false);
                match result {
                    Ok(Some(BackupOutcome::Exported(count))) => {
                        main.invoke_close_totp_backup();
                        let message = main
                            .global::<I18n>()
                            .invoke_totp_backup_exported(i32::try_from(count).unwrap_or(i32::MAX));
                        set_main_status(&main, message, false);
                    }
                    Ok(Some(BackupOutcome::Imported(report))) => {
                        refresh(&main, &state, &repository, main.get_totp_query().as_str());
                        main.invoke_close_totp_backup();
                        let message = main.global::<I18n>().invoke_totp_backup_imported(
                            i32::try_from(report.imported).unwrap_or(i32::MAX),
                            i32::try_from(report.skipped_duplicates).unwrap_or(i32::MAX),
                        );
                        set_main_status(&main, message, false);
                    }
                    Ok(Some(BackupOutcome::Preview(preview, prepared))) => {
                        if !main.get_show_totp_backup() {
                            return;
                        }
                        pending.set(Some(prepared));
                        main.set_totp_backup_mode(2);
                        main.set_totp_backup_preview_total(
                            i32::try_from(preview.total).unwrap_or(i32::MAX),
                        );
                        main.set_totp_backup_preview_duplicates(
                            i32::try_from(preview.duplicates).unwrap_or(i32::MAX),
                        );
                        main.set_totp_backup_preview(preview.account_labels.join("\n").into());
                    }
                    Ok(None) => {}
                    Err(error) => {
                        crate::diagnostics::error("encrypted TOTP backup", &format!("{error:#}"));
                        if mode == 2 {
                            main.set_totp_backup_mode(1);
                            main.set_totp_backup_preview("".into());
                            main.set_totp_backup_preview_total(0);
                            main.set_totp_backup_preview_duplicates(0);
                        }
                        main.set_totp_backup_error(
                            main.global::<I18n>().invoke_totp_backup_failed(),
                        );
                    }
                }
            },
        );
    });
}

fn backup_labels(messages: &I18n<'_>) -> BackupDialogLabels {
    BackupDialogLabels {
        export_title: messages.invoke_totp_backup_export_title().to_string(),
        export_accept: messages.invoke_totp_backup_export_accept().to_string(),
        import_title: messages.invoke_totp_backup_import_title().to_string(),
        import_accept: messages.invoke_totp_backup_import_accept().to_string(),
        filter: messages.invoke_totp_backup_filter().to_string(),
    }
}

fn perform_backup(
    mode: i32,
    password: &str,
    labels: &BackupDialogLabels,
    repository: &TotpRepository,
    reviewed: Option<PreparedImport>,
) -> Result<Option<BackupOutcome>> {
    match mode {
        0 => pollster::block_on(choose_backup_path(mode, labels))?
            .map(|path| {
                repository
                    .export_encrypted(&path, password)
                    .map(BackupOutcome::Exported)
            })
            .transpose(),
        1 => pollster::block_on(choose_backup_path(mode, labels))?
            .map(|path| {
                let (preview, prepared) = repository.prepare_import(&path, password)?;
                Ok(BackupOutcome::Preview(preview, prepared))
            })
            .transpose(),
        2 => {
            let import = reviewed.context("the TOTP backup import preview expired")?;
            repository
                .apply_import(import)
                .map(BackupOutcome::Imported)
                .map(Some)
        }
        _ => anyhow::bail!("the TOTP backup operation is invalid"),
    }
}

fn wire_management(
    main: &MainWindow,
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    repository: &Arc<TotpRepository>,
) {
    wire_management_query(main, state, repository);
    wire_management_mode(main, state, repository);
    wire_management_move(main, windows, state, repository);
    wire_management_selection(main, state, repository);
    wire_management_bulk_delete(main, windows, state, repository);
}

fn management_is_active(
    query: &str,
    arrange_mode: bool,
    active_page: i32,
    has_accounts: bool,
) -> bool {
    arrange_mode && active_page == 1 && query.trim().is_empty() && has_accounts
}

fn reconcile_management_selection(
    selection: &mut BTreeSet<String>,
    available_ids: &BTreeSet<String>,
    management_active: bool,
) {
    if management_active {
        selection.retain(|id| available_ids.contains(id));
    } else {
        selection.clear();
    }
}

fn available_account_ids(repository: &TotpRepository) -> BTreeSet<String> {
    repository
        .accounts()
        .into_iter()
        .map(|account| account.id)
        .collect()
}

fn reconcile_current_selection(
    main: &MainWindow,
    state: &Mutex<State>,
    repository: &TotpRepository,
) -> (bool, Vec<String>) {
    let available_ids = available_account_ids(repository);
    let management_active = management_is_active(
        main.get_totp_query().as_str(),
        main.get_totp_arrange_mode(),
        main.get_active_page(),
        !available_ids.is_empty(),
    );
    let mut state = state.lock_recover();
    reconcile_management_selection(&mut state.selected_totp, &available_ids, management_active);
    (
        management_active,
        state.selected_totp.iter().cloned().collect(),
    )
}

fn wire_management_query(
    main: &MainWindow,
    state: &Arc<Mutex<State>>,
    repository: &Arc<TotpRepository>,
) {
    let weak = main.as_weak();
    let state_for_query = Arc::clone(state);
    let repository_for_query = Arc::clone(repository);
    main.on_totp_query_edited(move |query| {
        if let Some(main) = weak.upgrade() {
            state_for_query.lock_recover().selected_totp.clear();
            main.set_totp_arrange_mode(false);
            main.set_show_bulk_totp_delete(false);
            refresh(
                &main,
                &state_for_query,
                &repository_for_query,
                query.as_str(),
            );
        }
    });
}

fn wire_management_mode(
    main: &MainWindow,
    state: &Arc<Mutex<State>>,
    repository: &Arc<TotpRepository>,
) {
    let weak = main.as_weak();
    let state_for_mode = Arc::clone(state);
    let repository_for_mode = Arc::clone(repository);
    main.on_totp_arrange_mode_changed(move |requested| {
        if let Some(main) = weak.upgrade() {
            let has_accounts = !repository_for_mode.accounts().is_empty();
            let enabled = management_is_active(
                main.get_totp_query().as_str(),
                requested,
                main.get_active_page(),
                has_accounts,
            );
            state_for_mode.lock_recover().selected_totp.clear();
            main.set_totp_arrange_mode(enabled);
            main.set_show_bulk_totp_delete(false);
            refresh(
                &main,
                &state_for_mode,
                &repository_for_mode,
                main.get_totp_query().as_str(),
            );
        }
    });
}

fn wire_management_move(
    main: &MainWindow,
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    repository: &Arc<TotpRepository>,
) {
    let weak = main.as_weak();
    let windows_for_move = windows.clone();
    let state_for_move = Arc::clone(state);
    let repository_for_move = Arc::clone(repository);
    main.on_move_totp(move |id, direction| {
        let Some(main) = weak.upgrade() else {
            return;
        };
        if main.get_busy() {
            return;
        }
        let account_exists = repository_for_move
            .accounts()
            .iter()
            .any(|account| account.id == id.as_str());
        let management_active = management_is_active(
            main.get_totp_query().as_str(),
            main.get_totp_arrange_mode(),
            main.get_active_page(),
            account_exists,
        );
        if !management_active || !matches!(direction, -1 | 1) {
            if !management_active {
                state_for_move.lock_recover().selected_totp.clear();
                main.set_totp_arrange_mode(false);
                main.set_show_bulk_totp_delete(false);
            }
            refresh(
                &main,
                &state_for_move,
                &repository_for_move,
                main.get_totp_query().as_str(),
            );
            return;
        }
        // Keep the displayed order stable until this move has committed.
        main.set_busy(true);
        let windows = windows_for_move.clone();
        let state = Arc::clone(&state_for_move);
        let repository = Arc::clone(&repository_for_move);
        let accounts = Arc::clone(&repository_for_move);
        let id = id.to_string();
        worker::run(
            "oksyd-totp-move",
            move || accounts.move_account(&id, direction),
            move |result| {
                let Some(main) = windows.main.upgrade() else {
                    return;
                };
                main.set_busy(false);
                match result {
                    Ok(_) => refresh_all(&windows, &state, &repository),
                    Err(error) => {
                        crate::diagnostics::error("TOTP ordering", &format!("{error:#}"));
                        set_main_status(
                            &main,
                            main.global::<I18n>().invoke_totp_order_update_failed(),
                            true,
                        );
                    }
                }
            },
        );
    });
}

fn wire_management_selection(
    main: &MainWindow,
    state: &Arc<Mutex<State>>,
    repository: &Arc<TotpRepository>,
) {
    let weak = main.as_weak();
    let state_for_selection = Arc::clone(state);
    let repository_for_selection = Arc::clone(repository);
    main.on_select_totp(move |id, selected| {
        if let Some(main) = weak.upgrade() {
            let account_exists = repository_for_selection
                .accounts()
                .iter()
                .any(|account| account.id == id.as_str());
            let management_active = management_is_active(
                main.get_totp_query().as_str(),
                main.get_totp_arrange_mode(),
                main.get_active_page(),
                account_exists,
            );
            {
                let mut state = state_for_selection.lock_recover();
                if management_active && selected {
                    state.selected_totp.insert(id.to_string());
                } else if management_active {
                    state.selected_totp.remove(id.as_str());
                } else {
                    state.selected_totp.clear();
                }
            }
            if !management_active {
                main.set_totp_arrange_mode(false);
                main.set_show_bulk_totp_delete(false);
            }
            refresh(
                &main,
                &state_for_selection,
                &repository_for_selection,
                main.get_totp_query().as_str(),
            );
        }
    });
}

fn wire_management_bulk_delete(
    main: &MainWindow,
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    repository: &Arc<TotpRepository>,
) {
    let weak = main.as_weak();
    let windows_for_delete = windows.clone();
    let state_for_delete = Arc::clone(state);
    let repository_for_delete = Arc::clone(repository);
    let request_weak = weak.clone();
    let request_state = Arc::clone(state);
    let request_repository = Arc::clone(repository);
    main.on_request_delete_selected_totp(move || {
        let Some(main) = request_weak.upgrade() else {
            return;
        };
        let (management_active, ids) =
            reconcile_current_selection(&main, &request_state, &request_repository);
        if !management_active {
            main.set_totp_arrange_mode(false);
        }
        main.set_bulk_totp_delete_error("".into());
        main.set_show_bulk_totp_delete(false);
        refresh(
            &main,
            &request_state,
            &request_repository,
            main.get_totp_query().as_str(),
        );
        if management_active && !ids.is_empty() {
            main.set_show_bulk_totp_delete(true);
        }
    });
    main.on_delete_selected_totp(move || {
        let Some(main) = weak.upgrade() else {
            return;
        };
        let displayed_count = usize::try_from(main.get_totp_selected_count()).unwrap_or_default();
        let (management_active, ids) =
            reconcile_current_selection(&main, &state_for_delete, &repository_for_delete);
        if !management_active || ids.is_empty() {
            main.set_totp_arrange_mode(false);
            main.invoke_close_bulk_totp_delete();
            refresh(
                &main,
                &state_for_delete,
                &repository_for_delete,
                main.get_totp_query().as_str(),
            );
            return;
        }
        if displayed_count != ids.len() {
            refresh(
                &main,
                &state_for_delete,
                &repository_for_delete,
                main.get_totp_query().as_str(),
            );
            return;
        }
        main.set_bulk_totp_delete_error("".into());
        main.set_busy(true);
        let windows = windows_for_delete.clone();
        let state = Arc::clone(&state_for_delete);
        let repository = Arc::clone(&repository_for_delete);
        let accounts = Arc::clone(&repository_for_delete);
        worker::run(
            "oksyd-totp-bulk-delete",
            move || accounts.delete_many(&ids),
            move |result| {
                let Some(main) = windows.main.upgrade() else {
                    return;
                };
                main.set_busy(false);
                match result {
                    Ok(count) => {
                        state.lock_recover().selected_totp.clear();
                        main.invoke_close_bulk_totp_delete();
                        main.set_totp_arrange_mode(false);
                        set_main_status(
                            &main,
                            main.global::<I18n>()
                                .invoke_totp_bulk_deleted(i32::try_from(count).unwrap_or(i32::MAX)),
                            false,
                        );
                        refresh_all(&windows, &state, &repository);
                    }
                    Err(error) => {
                        crate::diagnostics::error("TOTP bulk deletion", &format!("{error:#}"));
                        main.set_bulk_totp_delete_error(
                            main.global::<I18n>().invoke_totp_delete_failed(),
                        );
                    }
                }
            },
        );
    });
}

enum BackupOutcome {
    Exported(usize),
    Imported(crate::providers::totp::BackupImportReport),
    Preview(crate::providers::totp::BackupPreview, PreparedImport),
}

async fn choose_backup_path(
    mode: i32,
    labels: &BackupDialogLabels,
) -> Result<Option<std::path::PathBuf>> {
    let options = FileDialogOptions {
        kind: if mode == 0 {
            FileDialogKind::Save
        } else {
            FileDialogKind::Open
        },
        title: if mode == 0 {
            &labels.export_title
        } else {
            &labels.import_title
        },
        accept_label: if mode == 0 {
            &labels.export_accept
        } else {
            &labels.import_accept
        },
        filter_label: &labels.filter,
        mime_types: &["application/json"],
        globs: &["*.oksyd-totp"],
        suggested_name: (mode == 0).then_some("oksyd-totp-backup.oksyd-totp"),
    };
    choose_file(&options).await
}

fn wire_import_preview(main: &MainWindow, launcher: &LauncherWindow) {
    let weak = main.as_weak();
    main.on_import_totp_uri(move |value| {
        if let Some(main) = weak.upgrade() {
            apply_provisioning_to_main(&main, value.as_str());
        }
    });

    let weak = launcher.as_weak();
    launcher.on_import_totp_uri(move |value| {
        if let Some(launcher) = weak.upgrade() {
            apply_provisioning_to_launcher(&launcher, value.as_str());
        }
    });
}

enum QrImageSource {
    Clipboard(Arc<clipboard::ClipboardHistory>),
    File,
}

type ExcludeQr = Box<dyn FnOnce() + Send>;

struct ScannedQr {
    uri: Zeroizing<String>,
    exclude: Option<ExcludeQr>,
}

// The form keeps a single-use command for this image, never its bytes.
// Dismissing the form or replacing the secret discards the command.
#[derive(Clone, Default)]
struct QrAction {
    pending: Rc<Cell<Option<ExcludeQr>>>,
}

impl QrAction {
    fn offer(&self, exclude: Option<ExcludeQr>) -> bool {
        let available = exclude.is_some();
        self.pending.set(exclude);
        available
    }

    fn handler(&self, windows: &UiHandles) -> impl Fn(bool) + 'static {
        let pending = Rc::clone(&self.pending);
        let windows = windows.clone();
        move |exclude| {
            if let Some(remove) = pending.take()
                && exclude
            {
                remove();
                if let Some(panel) = windows.clipboard.upgrade() {
                    panel.invoke_refresh();
                }
            }
        }
    }
}

#[derive(Clone)]
enum QrImportTarget {
    Main(slint::Weak<MainWindow>, QrAction),
    Launcher(slint::Weak<LauncherWindow>, QrAction),
}

fn wire_qr_import(
    main: &MainWindow,
    launcher: &LauncherWindow,
    windows: &UiHandles,
    history: &Arc<clipboard::ClipboardHistory>,
) {
    let action = QrAction::default();
    main.on_finish_totp_qr(action.handler(windows));
    let images = Arc::clone(history);
    let file = QrImportTarget::Main(main.as_weak(), action);
    let paste = file.clone();
    main.on_scan_totp_qr_clipboard(move || {
        start_qr_import(paste.clone(), QrImageSource::Clipboard(Arc::clone(&images)));
    });
    main.on_scan_totp_qr_file(move || start_qr_import(file.clone(), QrImageSource::File));
    let action = QrAction::default();
    launcher.on_finish_totp_qr(action.handler(windows));
    let images = Arc::clone(history);
    let file = QrImportTarget::Launcher(launcher.as_weak(), action);
    let paste = file.clone();
    launcher.on_scan_totp_qr_clipboard(move || {
        start_qr_import(paste.clone(), QrImageSource::Clipboard(Arc::clone(&images)));
    });
    launcher.on_scan_totp_qr_file(move || start_qr_import(file.clone(), QrImageSource::File));
}

fn start_qr_import(target: QrImportTarget, source: QrImageSource) {
    let labels = match &target {
        QrImportTarget::Main(weak, _) => {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_totp_form_error("".into());
            ui.invoke_reset_totp_qr();
            ui.set_busy(true);
            let messages = ui.global::<I18n>();
            (
                messages.invoke_totp_qr_open_title().to_string(),
                messages.invoke_totp_qr_open_accept().to_string(),
                messages.invoke_image_open_filter().to_string(),
            )
        }
        QrImportTarget::Launcher(weak, _) => {
            let Some(ui) = weak.upgrade() else {
                return;
            };
            ui.set_totp_form_error("".into());
            ui.invoke_reset_totp_qr();
            ui.set_totp_secret_visible(false);
            ui.set_busy(true);
            let messages = ui.global::<I18n>();
            (
                messages.invoke_totp_qr_open_title().to_string(),
                messages.invoke_totp_qr_open_accept().to_string(),
                messages.invoke_image_open_filter().to_string(),
            )
        }
    };
    worker::run(
        "oksyd-totp-qr",
        move || load_totp_qr(source, &labels),
        move |result| match target {
            QrImportTarget::Main(weak, action) => {
                if let Some(ui) = weak.upgrade() {
                    ui.set_busy(false);
                    finish_qr_import_main(&ui, &action, result);
                }
            }
            QrImportTarget::Launcher(weak, action) => {
                if let Some(ui) = weak.upgrade() {
                    ui.set_busy(false);
                    finish_qr_import_launcher(&ui, &action, result);
                }
            }
        },
    );
}

fn load_totp_qr(
    source: QrImageSource,
    labels: &(String, String, String),
) -> Result<Option<ScannedQr>> {
    let (document, exclude) = match source {
        QrImageSource::Clipboard(history) => {
            let image = clipboard::current_image()?;
            let document = ScreenshotDocument::from_rgba(image.width, image.height, &image.bytes)?;
            let exclude = history
                .is_enabled()
                .then(|| Box::new(history.prepare_image_removal(&image)) as ExcludeQr);
            (document, exclude)
        }
        QrImageSource::File => {
            let options = FileDialogOptions {
                kind: FileDialogKind::Open,
                title: &labels.0,
                accept_label: &labels.1,
                filter_label: &labels.2,
                mime_types: &["image/png", "image/jpeg"],
                globs: &["*.png", "*.jpg", "*.jpeg", "*.PNG", "*.JPG", "*.JPEG"],
                suggested_name: None,
            };
            let Some(path) = pollster::block_on(choose_file(&options))? else {
                return Ok(None);
            };
            (ScreenshotDocument::open(&path)?, None)
        }
    };
    let payload = ScreenshotEditorDocument::new(document)
        .scan_qr(Selection::FULL)
        .into_iter()
        .map(Zeroizing::new)
        .find(|payload| parse_provisioning_uri(payload).is_ok())
        .context("the image does not contain a valid TOTP QR code")?;
    Ok(Some(ScannedQr {
        uri: payload,
        exclude,
    }))
}

fn finish_qr_import_main(main: &MainWindow, action: &QrAction, result: Result<Option<ScannedQr>>) {
    match result {
        Ok(Some(ScannedQr { uri, exclude })) => {
            if !main.get_show_totp_form() {
                return;
            }
            apply_provisioning_to_main(main, &uri);
            main.set_totp_qr_removable(action.offer(exclude));
            main.set_totp_form_error("".into());
        }
        Ok(None) => {}
        Err(error) => {
            if error.is::<worker::WorkerFailure>() {
                main.set_totp_secret("".into());
            }
            crate::diagnostics::warn("TOTP QR import", &format!("{error:#}"));
            let message = main.global::<I18n>().invoke_totp_qr_import_failed();
            main.set_totp_form_error(message);
        }
    }
}

fn finish_qr_import_launcher(
    launcher: &LauncherWindow,
    action: &QrAction,
    result: Result<Option<ScannedQr>>,
) {
    match result {
        Ok(Some(ScannedQr { uri, exclude })) => {
            if !launcher.get_show_totp_form() {
                return;
            }
            apply_provisioning_to_launcher(launcher, &uri);
            launcher.set_totp_qr_removable(action.offer(exclude));
            launcher.set_totp_form_error("".into());
        }
        Ok(None) => {}
        Err(error) => {
            if error.is::<worker::WorkerFailure>() {
                launcher.set_totp_secret("".into());
                launcher.set_totp_secret_visible(false);
            }
            crate::diagnostics::warn("TOTP QR import", &format!("{error:#}"));
            let message = launcher.global::<I18n>().invoke_totp_qr_import_failed();
            launcher.set_totp_form_error(message);
        }
    }
}

fn apply_provisioning_to_main(main: &MainWindow, value: &str) {
    let Ok(provisioning) = parse_provisioning_uri(value) else {
        return;
    };
    main.set_totp_secret(value.into());
    main.set_totp_name(provisioning.name.into());
    main.set_totp_issuer(provisioning.issuer.into());
    main.set_totp_algorithm(provisioning.algorithm.ui_index());
    main.set_totp_digits(i32::try_from(provisioning.digits).unwrap_or(6));
    main.set_totp_period(i32::try_from(provisioning.period).unwrap_or(30));
}

fn apply_provisioning_to_launcher(launcher: &LauncherWindow, value: &str) {
    let Ok(provisioning) = parse_provisioning_uri(value) else {
        return;
    };
    launcher.set_totp_secret(value.into());
    launcher.set_totp_name(provisioning.name.into());
    launcher.set_totp_issuer(provisioning.issuer.into());
    launcher.set_totp_algorithm(provisioning.algorithm.ui_index());
    launcher.set_totp_digits(i32::try_from(provisioning.digits).unwrap_or(6));
    launcher.set_totp_period(i32::try_from(provisioning.period).unwrap_or(30));
}

#[derive(Default)]
pub(super) struct CopyRequests(Option<(CopyTarget, CancellationToken)>);

impl CopyRequests {
    fn begin(&mut self, target: CopyTarget) -> (CancellationToken, Option<CopyTarget>) {
        let token = CancellationToken::new();
        let previous = self
            .0
            .replace((target, token.clone()))
            .map(|(window, pending)| {
                pending.cancel();
                window
            });
        (token, previous)
    }

    fn cancel(&mut self, target: CopyTarget) -> bool {
        if let Some((_, pending)) = self.0.take_if(|(window, _)| *window == target) {
            pending.cancel();
            return true;
        }
        false
    }
    fn finish(&mut self, token: &CancellationToken) -> bool {
        // Starting another request always cancels the previous token.
        !token.is_cancelled() && self.0.take().is_some()
    }
}

fn wire_copy_cancellation(
    main: &MainWindow,
    launcher: &LauncherWindow,
    state: &Arc<Mutex<State>>,
    windows: &UiHandles,
) {
    let cancel = |target| {
        let state = Arc::clone(state);
        let windows = windows.clone();
        move || {
            if state.lock_recover().totp_copy.cancel(target) {
                dismiss_copy(&windows, target);
            }
        }
    };
    main.on_cancel_sensitive_action(cancel(CopyTarget::Main));
    launcher.on_cancel_sensitive_action(cancel(CopyTarget::Launcher));
}

pub(super) fn refresh(
    main: &MainWindow,
    state: &Arc<Mutex<State>>,
    repository: &TotpRepository,
    query: &str,
) {
    let query = query.trim().to_lowercase();
    let all_accounts = repository.accounts();
    let available_ids = all_accounts
        .iter()
        .map(|account| account.id.clone())
        .collect::<BTreeSet<_>>();
    let management_active = management_is_active(
        &query,
        main.get_totp_arrange_mode(),
        main.get_active_page(),
        !available_ids.is_empty(),
    );
    let (favorites, selected, applications) = {
        let mut state = state.lock_recover();
        reconcile_management_selection(&mut state.selected_totp, &available_ids, management_active);
        (
            state.favorites.clone(),
            state.selected_totp.clone(),
            Arc::clone(&state.applications),
        )
    };
    if !management_active {
        main.set_totp_arrange_mode(false);
        main.set_show_bulk_totp_delete(false);
    }
    let account_count = all_accounts.len();
    let accounts = all_accounts
        .into_iter()
        .enumerate()
        .filter(|(_, account)| {
            query.is_empty()
                || account.searchable_text().contains(&query)
                || deunicode::deunicode(&account.searchable_text())
                    .to_lowercase()
                    .replace(' ', "")
                    .contains(&query.replace(' ', ""))
        })
        .map(|(position, account)| {
            let favorite = favorites.contains(&format!("totp:{}", account.id));
            let is_selected = selected.contains(&account.id);
            let title = account.title();
            let glyph = title
                .chars()
                .next()
                .unwrap_or('T')
                .to_uppercase()
                .collect::<String>();
            // Match only the installed name, never a search alias or a URL.
            let icon = applications
                .iter()
                .find(|app| {
                    !account.issuer.is_empty() && app.name.eq_ignore_ascii_case(&account.issuer)
                })
                .and_then(|app| app.icon_path.as_deref());
            let identity = if account.issuer.is_empty() {
                &account.name
            } else {
                &account.issuer
            };
            let tone = identity
                .bytes()
                .fold(0_i32, |hash, b| (hash * 31 + i32::from(b)) % 6);
            TotpItem {
                id: SharedString::from(account.id),
                icon: super::icons::load(icon),
                tone,
                title: SharedString::from(title),
                subtitle: main.global::<I18n>().invoke_totp_description(
                    i32::try_from(account.digits).unwrap_or(i32::MAX),
                    i32::try_from(account.period).unwrap_or(i32::MAX),
                ),
                glyph: SharedString::from(glyph),
                issuer: SharedString::from(account.issuer),
                account_name: SharedString::from(account.name),
                algorithm: account.algorithm.ui_index(),
                digits: i32::try_from(account.digits).unwrap_or(6),
                period: i32::try_from(account.period).unwrap_or(30),
                favorite,
                selected: is_selected,
                can_move_up: management_active && position > 0,
                can_move_down: management_active && position + 1 < account_count,
            }
        })
        .collect::<Vec<_>>();
    let revealed = main.get_totp_revealed_id();
    if !revealed.is_empty() && !accounts.iter().any(|account| account.id == revealed) {
        main.invoke_conceal_totp();
    }
    main.set_totp_accounts(ModelRc::new(VecModel::from(accounts)));
    main.set_totp_selected_count(i32::try_from(selected.len()).unwrap_or(i32::MAX));
}

struct SaveRequest {
    id: String,
    name: String,
    issuer: String,
    secret: Zeroizing<String>,
    algorithm: i32,
    digits: i32,
    period: i32,
    origin: FormOrigin,
    copy_after: bool,
}

struct PreparedSaveRequest {
    id: String,
    name: String,
    issuer: String,
    secret: Zeroizing<String>,
    algorithm: Algorithm,
    digits: u32,
    period: u64,
    origin: FormOrigin,
    copy_after: bool,
}

#[derive(Clone)]
struct SaveContext {
    windows: UiHandles,
    state: Arc<Mutex<State>>,
    repository: Arc<TotpRepository>,
    preferences: Arc<Mutex<Preferences>>,
}

fn save(
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    repository: &Arc<TotpRepository>,
    preferences: &Arc<Mutex<Preferences>>,
    request: SaveRequest,
) {
    if !save_request_allowed(windows, &request) {
        return;
    }
    let origin = request.origin;
    let request = match prepare_save_request(request) {
        Ok(request) => request,
        Err(error) => {
            crate::diagnostics::warn("TOTP account validation", &format!("{error:#}"));
            report_invalid_save_request(windows, origin);
            return;
        }
    };
    report_save_started(windows, origin);
    let PreparedSaveRequest {
        id,
        name,
        issuer,
        secret,
        algorithm,
        digits,
        period,
        origin,
        copy_after,
    } = request;

    let context = SaveContext {
        windows: windows.clone(),
        state: Arc::clone(state),
        repository: Arc::clone(repository),
        preferences: Arc::clone(preferences),
    };
    let editing = !id.is_empty();
    let accounts = Arc::clone(repository);
    worker::run(
        "oksyd-totp-save",
        move || {
            accounts.save(AccountEdit {
                id: editing.then_some(id.as_str()),
                issuer: &issuer,
                name: &name,
                secret: Some(&secret),
                settings: Some(CodeSettings {
                    algorithm,
                    digits,
                    period,
                }),
            })
        },
        move |result| finish_save(&context, origin, editing, copy_after, result),
    );
}

fn save_request_allowed(windows: &UiHandles, request: &SaveRequest) -> bool {
    match request.origin {
        FormOrigin::Main => windows.main.upgrade().is_some_and(|main| {
            main.get_show_totp_form()
                && !main.get_busy()
                && (request.id.is_empty() || main.get_totp_form_dirty())
        }),
        FormOrigin::Launcher => windows
            .launcher
            .upgrade()
            .is_some_and(|launcher| launcher.get_show_totp_form() && !launcher.get_busy()),
    }
}

fn finish_save(
    context: &SaveContext,
    origin: FormOrigin,
    editing: bool,
    copy_after: bool,
    result: Result<crate::providers::totp::TotpAccount>,
) {
    match origin {
        FormOrigin::Main => {
            if let Some(main) = context.windows.main.upgrade() {
                main.set_busy(false);
            }
        }
        FormOrigin::Launcher => {
            if let Some(launcher) = context.windows.launcher.upgrade() {
                launcher.set_busy(false);
            }
        }
    }

    match result {
        Ok(account) => {
            finish_successful_save(&context.windows, origin, editing, &account);
            refresh_all(&context.windows, &context.state, &context.repository);
            if copy_after {
                copy(
                    &context.windows,
                    &context.state,
                    &context.repository,
                    &context.preferences,
                    account.id,
                    match origin {
                        FormOrigin::Main => CopyTarget::Main,
                        FormOrigin::Launcher => CopyTarget::Launcher,
                    },
                );
            }
        }
        Err(error) => {
            crate::diagnostics::error("TOTP account save", &format!("{error:#}"));
            report_save_failure(
                &context.windows,
                origin,
                editing,
                error.is::<worker::WorkerFailure>(),
            );
        }
    }
}

fn finish_successful_save(
    windows: &UiHandles,
    origin: FormOrigin,
    editing: bool,
    account: &crate::providers::totp::TotpAccount,
) {
    match origin {
        FormOrigin::Main => {
            if let Some(main) = windows.main.upgrade() {
                main.invoke_close_totp_form();
                let messages = main.global::<I18n>();
                let message = if editing {
                    messages.invoke_totp_updated(account.title().into())
                } else {
                    messages.invoke_totp_added(account.title().into())
                };
                set_main_status(&main, message, false);
            }
        }
        FormOrigin::Launcher => {
            if let Some(launcher) = windows.launcher.upgrade() {
                launcher.invoke_close_totp_form();
                let message = launcher
                    .global::<I18n>()
                    .invoke_totp_added(account.title().into());
                set_launcher_status(&launcher, message, false);
            }
        }
    }
}

fn report_save_failure(windows: &UiHandles, origin: FormOrigin, editing: bool, clear_secret: bool) {
    match origin {
        FormOrigin::Main => {
            if let Some(main) = windows.main.upgrade() {
                if clear_secret {
                    main.set_totp_secret("".into());
                    main.invoke_reset_totp_qr();
                }
                let messages = main.global::<I18n>();
                let message = if editing {
                    messages.invoke_totp_update_failed()
                } else {
                    messages.invoke_totp_add_failed()
                };
                main.set_totp_form_error(message);
            }
        }
        FormOrigin::Launcher => {
            if let Some(launcher) = windows.launcher.upgrade() {
                if clear_secret {
                    launcher.set_totp_secret("".into());
                    launcher.invoke_reset_totp_qr();
                    launcher.set_totp_secret_visible(false);
                }
                let message = launcher.global::<I18n>().invoke_totp_add_failed();
                launcher.set_totp_form_error(message);
            }
        }
    }
}

fn prepare_save_request(request: SaveRequest) -> Result<PreparedSaveRequest> {
    let SaveRequest {
        id,
        mut name,
        mut issuer,
        mut secret,
        algorithm,
        digits,
        period,
        origin,
        copy_after,
    } = request;
    let mut algorithm =
        Algorithm::from_ui_index(algorithm).context("the TOTP algorithm is invalid")?;
    let mut digits = u32::try_from(digits).context("the TOTP digit count is invalid")?;
    let mut period = u64::try_from(period).context("the TOTP refresh period is invalid")?;

    if secret.trim().starts_with("otpauth://") {
        let provisioning = parse_provisioning_uri(&secret)?;
        if name.trim().is_empty() {
            name = provisioning.name;
        }
        if issuer.trim().is_empty() {
            issuer = provisioning.issuer;
        }
        secret = provisioning.secret;
        algorithm = provisioning.algorithm;
        digits = provisioning.digits;
        period = provisioning.period;
    }
    if name.trim().is_empty() || (id.is_empty() && secret.trim().is_empty()) {
        anyhow::bail!("the account name and secret are required");
    }

    Ok(PreparedSaveRequest {
        id,
        name,
        issuer,
        secret,
        algorithm,
        digits,
        period,
        origin,
        copy_after,
    })
}

fn report_invalid_save_request(windows: &UiHandles, origin: FormOrigin) {
    match origin {
        FormOrigin::Main => {
            if let Some(main) = windows.main.upgrade() {
                let message = main.global::<I18n>().invoke_totp_fields_required();
                main.set_totp_form_error(message);
            }
        }
        FormOrigin::Launcher => {
            if let Some(launcher) = windows.launcher.upgrade() {
                let message = launcher.global::<I18n>().invoke_totp_fields_required();
                launcher.set_totp_form_error(message);
            }
        }
    }
}

fn report_save_started(windows: &UiHandles, origin: FormOrigin) {
    match origin {
        FormOrigin::Main => {
            if let Some(main) = windows.main.upgrade() {
                main.set_busy(true);
                main.set_totp_form_error("".into());
            }
        }
        FormOrigin::Launcher => {
            if let Some(launcher) = windows.launcher.upgrade() {
                launcher.set_busy(true);
                launcher.set_totp_form_error("".into());
            }
        }
    }
}

fn delete(
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    repository: &Arc<TotpRepository>,
    id: String,
) {
    if id.is_empty() {
        return;
    }
    let Some(main) = windows.main.upgrade() else {
        return;
    };
    if main.get_busy() {
        return;
    }
    main.set_busy(true);
    main.set_totp_delete_error("".into());

    let windows = windows.clone();
    let state = Arc::clone(state);
    let accounts = Arc::clone(repository);
    let repository = Arc::clone(repository);
    worker::run(
        "oksyd-totp-delete",
        move || accounts.delete(&id),
        move |result| {
            if let Some(main) = windows.main.upgrade() {
                main.set_busy(false);
                match &result {
                    Ok(true) => {
                        main.invoke_close_delete_confirmation();
                        let message = main.global::<I18n>().invoke_totp_deleted();
                        set_main_status(&main, message, false);
                    }
                    Ok(false) => {
                        main.invoke_close_delete_confirmation();
                        let message = main.global::<I18n>().invoke_totp_not_found();
                        set_main_status(&main, message, true);
                    }
                    Err(error) => {
                        crate::diagnostics::error("TOTP account deletion", &format!("{error:#}"));
                        main.set_totp_delete_error(
                            main.global::<I18n>().invoke_totp_delete_failed(),
                        );
                    }
                }
            }
            if result.is_ok() {
                refresh_all(&windows, &state, &repository);
            }
        },
    );
}

pub(super) fn copy(
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    repository: &Arc<TotpRepository>,
    preferences: &Arc<Mutex<Preferences>>,
    id: String,
    target: CopyTarget,
) {
    let (token, previous, clipboard, ticket) = {
        let mut state = state.lock_recover();
        let (token, previous) = state.totp_copy.begin(target);
        let query = matches!(target, CopyTarget::Launcher).then_some(state.query.as_str());
        let ticket = state.usage.begin(&format!("totp:{id}"), query);
        (token, previous, Arc::clone(&state.clipboard), ticket)
    };
    if let Some(previous) = previous.filter(|previous| *previous != target) {
        dismiss_copy(windows, previous);
    }
    match target {
        CopyTarget::Main => {
            if let Some(main) = windows.main.upgrade() {
                main.set_busy(true);
                let message = main.global::<I18n>().invoke_generating_totp();
                set_main_status(&main, message, false);
            }
        }
        CopyTarget::Launcher => {
            if let Some(launcher) = windows.launcher.upgrade() {
                launcher.set_busy(true);
                let message = launcher.global::<I18n>().invoke_generating_totp();
                set_launcher_status(&launcher, message, false);
            }
        }
    }

    let windows = windows.clone();
    let state = Arc::clone(state);
    let repository = Arc::clone(repository);
    let clear_after = preferences
        .lock_recover()
        .clipboard_clear()
        .seconds()
        .map(Duration::from_secs);
    let current = token.clone();
    worker::run(
        "oksyd-totp-copy",
        move || {
            let mut code = repository.current_code_with_validity(&id)?;
            if code.valid_for_seconds <= 2 {
                thread::sleep(Duration::from_millis(
                    code.valid_for_seconds.saturating_mul(1_000) + 80,
                ));
                if token.is_cancelled() {
                    return Ok(id);
                }
                code = repository.current_code_with_validity(&id)?;
            }
            clipboard.copy_code(&code.value, clear_after, || !token.is_cancelled())?;
            if !token.is_cancelled()
                && let Some(ticket) = ticket
            {
                ticket.complete();
            }
            Ok(id)
        },
        move |result| {
            if !state.lock_recover().totp_copy.finish(&current) {
                return;
            }
            let result = result.map(|id| {
                if matches!(target, CopyTarget::Main)
                    && let Some(main) = windows.main.upgrade()
                {
                    main.set_totp_copied_id(id.into());
                }
            });
            finish_copy_ui(&windows, target, result, clear_after);
        },
    );
}

fn finish_copy_ui(
    windows: &UiHandles,
    target: CopyTarget,
    result: Result<()>,
    clear_after: Option<Duration>,
) {
    match target {
        CopyTarget::Main => {
            if let Some(main) = windows.main.upgrade() {
                main.set_busy(false);
                match result {
                    Ok(()) => {
                        let message = copied_message(&main.global::<I18n>(), clear_after);
                        set_main_status(&main, message, false);
                    }
                    Err(error) => {
                        crate::diagnostics::error("TOTP copy", &format!("{error:#}"));
                        let message = main.global::<I18n>().invoke_totp_copy_failed();
                        set_main_status(&main, message, true);
                    }
                }
            }
        }
        CopyTarget::Launcher => {
            if let Some(launcher) = windows.launcher.upgrade() {
                launcher.set_busy(false);
                match result {
                    Ok(()) => {
                        let message = copied_message(&launcher.global::<I18n>(), clear_after);
                        set_launcher_status(&launcher, message, false);
                        crate::ui::runtime::hide_launcher(&launcher);
                    }
                    Err(error) => {
                        crate::diagnostics::error("TOTP copy", &format!("{error:#}"));
                        let message = launcher.global::<I18n>().invoke_totp_copy_failed();
                        set_launcher_status(&launcher, message, true);
                    }
                }
            }
        }
    }
}

fn copied_message(messages: &I18n, clear_after: Option<Duration>) -> SharedString {
    clear_after.map_or_else(
        || messages.invoke_totp_copied_without_cleanup(),
        |duration| {
            messages.invoke_totp_copied(i32::try_from(duration.as_secs()).unwrap_or(i32::MAX))
        },
    )
}

fn dismiss_copy(windows: &UiHandles, target: CopyTarget) {
    match target {
        CopyTarget::Main => {
            if let Some(main) = windows.main.upgrade() {
                main.set_busy(false);
                main.set_status_visible(false);
            }
        }
        CopyTarget::Launcher => {
            if let Some(launcher) = windows.launcher.upgrade() {
                launcher.set_busy(false);
                launcher.set_status_visible(false);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CopyRequests, CopyTarget, management_is_active, reconcile_management_selection};
    use std::collections::BTreeSet;

    #[test]
    fn rejected_qr_import_releases_both_windows_and_clears_secret_inputs() {
        use super::{LauncherWindow, MainWindow, QrImageSource, QrImportTarget, start_qr_import};
        use slint::ComponentHandle;

        let _runtime = slint_snapshot::SnapshotRuntime::new().unwrap();
        let main = MainWindow::new().unwrap();
        let launcher = LauncherWindow::new().unwrap();
        // This backend rejects scheduling before any clipboard or file I/O.
        assert!(slint::spawn_local(async {}).is_err());
        main.set_totp_secret("example".into());
        launcher.set_totp_secret("example".into());
        launcher.set_totp_secret_visible(true);
        start_qr_import(
            QrImportTarget::Main(main.as_weak(), super::QrAction::default()),
            QrImageSource::File,
        );
        start_qr_import(
            QrImportTarget::Launcher(launcher.as_weak(), super::QrAction::default()),
            QrImageSource::Clipboard(std::sync::Arc::default()),
        );
        assert!(!main.get_busy());
        assert!(!launcher.get_busy());
        assert!(main.get_totp_secret().is_empty());
        assert!(launcher.get_totp_secret().is_empty());
        assert!(!launcher.get_totp_secret_visible());
        assert!(!main.get_totp_form_error().is_empty());
        assert!(!launcher.get_totp_form_error().is_empty());
    }

    #[test]
    fn excluding_a_scanned_qr_is_optional_single_use_and_scoped_to_the_form() {
        use super::{
            LauncherWindow, MainWindow, QrAction, ScannedQr, UiHandles, finish_qr_import_launcher,
            finish_qr_import_main,
        };
        use slint::ComponentHandle;
        use std::sync::{
            Arc,
            atomic::{AtomicUsize, Ordering::Relaxed},
        };
        use zeroize::Zeroizing;

        let _runtime = slint_snapshot::SnapshotRuntime::new().unwrap();
        let main = MainWindow::new().unwrap();
        let launcher = LauncherWindow::new().unwrap();
        let windows = UiHandles {
            main: main.as_weak(),
            launcher: launcher.as_weak(),
            clipboard: slint::Weak::default(),
            screenshot_editor: slint::Weak::default(),
        };
        let workspace = QrAction::default();
        let quick = QrAction::default();
        main.on_finish_totp_qr(workspace.handler(&windows));
        launcher.on_finish_totp_qr(quick.handler(&windows));
        let excluded = Arc::new(AtomicUsize::new(0));
        let scan = |count| {
            let excluded = Arc::clone(&excluded);
            ScannedQr {
                uri: Zeroizing::new("otpauth://totp/test?secret=JBSWY3DPEHPK3PXP".into()),
                exclude: Some(Box::new(move || {
                    excluded.fetch_add(count, Relaxed);
                })),
            }
        };
        main.invoke_open_new_totp_form();
        launcher.invoke_open_totp_form("".into());
        finish_qr_import_main(&main, &workspace, Ok(Some(scan(1))));
        finish_qr_import_launcher(&launcher, &quick, Ok(Some(scan(2))));
        assert!(main.get_totp_qr_removable());
        assert!(launcher.get_totp_qr_removable());
        assert_eq!(excluded.load(Relaxed), 0);
        main.invoke_close_totp_form();
        finish_qr_import_main(&main, &workspace, Ok(Some(scan(4))));
        assert!(main.get_totp_secret().is_empty());
        main.invoke_finish_totp_qr(true);
        assert!(!main.get_totp_qr_removable());
        assert_eq!(excluded.load(Relaxed), 0);
        launcher.invoke_finish_totp_qr(true);
        launcher.invoke_finish_totp_qr(true);
        assert_eq!(excluded.load(Relaxed), 2);
        let file = ScannedQr {
            exclude: None,
            ..scan(3)
        };
        finish_qr_import_launcher(&launcher, &quick, Ok(Some(file)));
        assert!(!launcher.get_totp_qr_removable());
    }

    #[test]
    fn cancellation_and_completion_are_scoped_to_the_current_window_request() {
        let mut copies = CopyRequests::default();
        let (old, _) = copies.begin(CopyTarget::Launcher);
        assert!(!copies.cancel(CopyTarget::Main));
        assert!(!old.is_cancelled());
        let (current, previous) = copies.begin(CopyTarget::Main);
        assert_eq!(previous, Some(CopyTarget::Launcher));
        assert!(!copies.finish(&old));
        assert!(!copies.cancel(CopyTarget::Launcher));
        assert!(copies.finish(&current));
        assert!(!copies.finish(&current));
        let (cancelled, _) = copies.begin(CopyTarget::Launcher);
        assert!(copies.cancel(CopyTarget::Launcher));
        assert!(cancelled.is_cancelled());
        assert!(!copies.finish(&cancelled));
    }

    fn ids(values: &[&str]) -> BTreeSet<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn management_requires_the_totp_page_an_empty_query_and_accounts() {
        assert!(management_is_active("", true, 1, true));
        assert!(management_is_active("   ", true, 1, true));

        assert!(!management_is_active("mail", true, 1, true));
        assert!(!management_is_active("", false, 1, true));
        assert!(!management_is_active("", true, 0, true));
        assert!(!management_is_active("", true, 2, true));
        assert!(!management_is_active("", true, 1, false));
    }

    #[test]
    fn leaving_management_or_searching_clears_every_selection() {
        let available = ids(&["mail", "work"]);
        let invalid_contexts = [
            ("mail", true, 1, true),
            ("", false, 1, true),
            ("", true, 0, true),
            ("", true, 2, true),
        ];

        for (query, arrange_mode, active_page, has_accounts) in invalid_contexts {
            let mut selected = ids(&["mail", "hidden", "work"]);
            let management_active =
                management_is_active(query, arrange_mode, active_page, has_accounts);
            reconcile_management_selection(&mut selected, &available, management_active);
            assert!(selected.is_empty());
        }
    }

    #[test]
    fn active_management_prunes_accounts_that_no_longer_exist() {
        let available = ids(&["mail", "work"]);
        let mut selected = ids(&["mail", "removed", "work"]);

        reconcile_management_selection(&mut selected, &available, true);

        assert_eq!(selected, available);
    }
}
