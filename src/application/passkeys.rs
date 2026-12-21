//! The UI owns a single unlocked session. Workers borrow it by move; a close
//! or timeout invalidates the reply before it can reinsert the session.

use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    time::Duration,
};

use anyhow::Result;
use jiff::{Timestamp, tz::TimeZone};
use slint::{ComponentHandle, ModelRc, SharedString, Timer, TimerMode, VecModel};
use zeroize::Zeroizing;

use crate::{
    passkeys::vault::{
        VaultBackupPreview, VaultChanged, VaultImport, VaultSession, default_vault_path,
    },
    platform::file_dialog::{FileDialogKind, FileDialogOptions, choose_file},
    ui::{I18n, MainWindow, PasskeyItem},
    worker,
};

use super::set_main_status;

const AUTO_LOCK_AFTER: Duration = Duration::from_mins(5);

enum PendingImport {
    Selected(PathBuf),
    Reviewed(VaultImport),
}

struct Manager {
    main: slint::Weak<MainWindow>,
    session: RefCell<Option<VaultSession>>,
    pending: RefCell<Option<PendingImport>>,
    timeout: Timer,
    epoch: Cell<u64>,
}

impl Manager {
    fn new(main: &MainWindow) -> Rc<Self> {
        Rc::new(Self {
            main: main.as_weak(),
            session: RefCell::default(),
            pending: RefCell::default(),
            timeout: Timer::default(),
            epoch: Cell::default(),
        })
    }

    fn selected_backup(&self) -> Option<PathBuf> {
        // Leave the selection available for password retries, but release the
        // borrow before any operation that may synchronously reset the vault.
        match self.pending.borrow().as_ref()? {
            PendingImport::Selected(path) => Some(path.clone()),
            PendingImport::Reviewed(_) => None,
        }
    }

    fn reset(&self, main: &MainWindow) {
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.timeout.stop();
        self.session.take();
        self.pending.take();
        main.set_passkey_manager_busy(false);
        main.set_passkey_manager_unlocked(false);
        main.set_passkey_manager_mode(0);
        main.set_passkey_credentials(ModelRc::default());
        main.set_pending_passkey_id("".into());
        main.set_pending_passkey_title("".into());
        main.set_passkey_vault_delete_confirmation("".into());
        main.set_passkey_query("".into());
        main.set_passkey_manager_error("".into());
        clear_password(main);
        clear_backup_preview(main);
    }

    fn locked(&self, main: &MainWindow) {
        self.reset(main);
        main.set_passkey_vault_created(default_vault_path().is_ok_and(|path| path.is_file()));
        main.set_passkey_manager_error(main.global::<I18n>().invoke_vault_session_locked());
    }

    fn touch(&self) {
        if self.session.borrow().is_none() {
            return;
        }
        let weak = self.main.clone();
        self.timeout
            .start(TimerMode::SingleShot, AUTO_LOCK_AFTER, move || {
                if let Some(main) = weak.upgrade() {
                    main.invoke_dismiss_passkey_manager();
                    set_main_status(
                        &main,
                        main.global::<I18n>().invoke_vault_locked_after_inactivity(),
                        false,
                    );
                }
            });
    }

    fn refresh(&self, main: &MainWindow) {
        let entries = self
            .session
            .borrow()
            .as_ref()
            .map(|session| items(session, main, main.get_passkey_query().as_str()));
        if let Some(entries) = entries {
            main.set_passkey_credentials(ModelRc::new(VecModel::from(entries)));
        }
    }

    fn run<T: Send + 'static>(
        self: &Rc<Self>,
        main: &MainWindow,
        task: impl FnOnce() -> T + Send + 'static,
        finish: impl FnOnce(&Rc<Self>, &MainWindow, T) + 'static,
    ) {
        if main.get_passkey_manager_busy() {
            return;
        }
        main.set_passkey_manager_busy(true);
        main.set_passkey_manager_error("".into());
        self.touch();
        let manager = self.clone();
        let epoch = self.epoch.get();
        // An ordinary operation error may return a session for retry. A worker
        // failure cannot, so discard all sensitive state and require an unlock.
        worker::run(
            "oksyd-passkeys",
            move || Ok(task()),
            move |result| {
                if manager.epoch.get() != epoch {
                    return;
                }
                let Some(main) = manager.main.upgrade() else {
                    return;
                };
                let Ok(value) = result else {
                    manager.locked(&main);
                    return;
                };
                main.set_passkey_manager_busy(false);
                finish(&manager, &main, value);
                manager.touch();
            },
        );
    }

    fn error(&self, main: &MainWindow, error: &anyhow::Error, message: SharedString) {
        crate::diagnostics::warn("passkey manager", &format!("{error:#}"));
        if error.is::<VaultChanged>() {
            self.locked(main);
        } else {
            main.set_passkey_manager_error(message);
        }
    }

    fn with_session<T: Send + 'static>(
        self: &Rc<Self>,
        main: &MainWindow,
        failure: SharedString,
        work: impl FnOnce(&mut VaultSession) -> Result<T> + Send + 'static,
        success: impl FnOnce(&Rc<Self>, &MainWindow, T) + 'static,
    ) {
        if main.get_passkey_manager_busy() {
            return;
        }
        self.touch();
        let Some(mut vault) = self.session.take() else {
            self.locked(main);
            return;
        };
        let job = move || {
            let result = work(&mut vault);
            (vault, result)
        };
        self.run(main, job, move |manager, main, (vault, result)| {
            manager.session.replace(Some(vault));
            match result {
                Ok(value) => success(manager, main, value),
                Err(error) => manager.error(main, &error, failure),
            }
        });
    }

    fn unlock(self: &Rc<Self>, main: &MainWindow, password: Zeroizing<String>, create: bool) {
        clear_password(main);
        let Ok(path) = default_vault_path() else {
            main.set_passkey_manager_error(
                main.global::<I18n>().invoke_vault_location_unavailable(),
            );
            return;
        };
        let task = move || {
            if create {
                let mut session = VaultSession::create(path, &password)?;
                session.persist()?;
                Ok(session)
            } else {
                VaultSession::open(path, &password)
            }
        };
        self.run(main, task, move |manager, main, result| {
            let messages = main.global::<I18n>();
            match result {
                Ok(vault) => {
                    manager.session.replace(Some(vault));
                    manager.refresh(main);
                    main.set_passkey_vault_created(true);
                    main.set_passkey_manager_unlocked(true);
                    main.set_passkey_manager_mode(1);
                    if create {
                        set_main_status(main, messages.invoke_vault_created(), false);
                    }
                }
                Err(error) => manager.error(
                    main,
                    &error,
                    if create {
                        messages.invoke_vault_create_failed()
                    } else {
                        messages.invoke_vault_unlock_failed()
                    },
                ),
            }
        });
    }

    fn choose(self: &Rc<Self>, main: &MainWindow, kind: FileDialogKind) {
        let messages = main.global::<I18n>();
        let (title, accept, suggested_name) = match kind {
            FileDialogKind::Save => (
                messages.invoke_passkey_backup_export_title(),
                messages.invoke_passkey_backup_export_accept(),
                Some("oksyd-passkeys-backup.oksyd-passkeys"),
            ),
            FileDialogKind::Open => (
                messages.invoke_passkey_backup_import_title(),
                messages.invoke_passkey_backup_import_accept(),
                None,
            ),
        };
        let title = title.to_string();
        let accept = accept.to_string();
        let filter = messages.invoke_passkey_backup_filter().to_string();
        // Never move a vault or its key into a potentially long-lived chooser.
        let task = move || {
            pollster::block_on(choose_file(&FileDialogOptions {
                kind,
                title: &title,
                accept_label: &accept,
                filter_label: &filter,
                mime_types: &["application/json"],
                globs: &["*.oksyd-passkeys"],
                suggested_name,
            }))
        };
        self.run(main, task, move |manager, main, result| {
            let failure = main.global::<I18n>().invoke_passkey_backup_failed();
            match result {
                Ok(Some(path)) if kind == FileDialogKind::Save => {
                    manager.with_session(
                        main,
                        failure,
                        move |vault| vault.export_encrypted(&path),
                        |_, main, count| {
                            let message = main.global::<I18n>().invoke_passkey_backup_exported(
                                i32::try_from(count).unwrap_or(i32::MAX),
                            );
                            set_main_status(main, message, false);
                        },
                    );
                }
                Ok(Some(path)) => {
                    manager.pending.replace(Some(PendingImport::Selected(path)));
                    clear_password(main);
                    main.set_passkey_manager_mode(5);
                }
                Ok(None) => {}
                Err(error) => manager.error(main, &error, failure),
            }
        });
    }
}

pub(super) fn wire(main: &MainWindow) {
    let manager = Manager::new(main);
    let open = manager.clone();
    main.on_open_passkey_manager(move || {
        if let Some(main) = open.main.upgrade() {
            open.reset(&main);
            main.set_passkey_vault_created(default_vault_path().is_ok_and(|path| path.is_file()));
        }
    });
    let close = manager.clone();
    main.on_close_passkey_manager(move || {
        if let Some(main) = close.main.upgrade() {
            close.reset(&main);
        }
    });

    let search = manager.clone();
    main.on_passkey_query_edited(move |query| {
        if let Some(main) = search.main.upgrade() {
            search.touch();
            main.set_passkey_query(query);
            search.refresh(&main);
        }
    });
    wire_passwords(main, &manager);
    wire_deletion(main, &manager);
    wire_backup(main, &manager);
}

fn clear_password(main: &MainWindow) {
    main.set_passkey_manager_password("".into());
    main.set_passkey_manager_password_confirmation("".into());
    main.set_passkey_manager_password_visible(false);
    main.set_passkey_manager_password_policy_valid(false);
}

fn wire_passwords(main: &MainWindow, manager: &Rc<Manager>) {
    let edited = manager.clone();
    main.on_passkey_manager_password_edited(move |password| {
        if let Some(main) = edited.main.upgrade() {
            edited.touch();
            main.set_passkey_manager_password_policy_valid(password.chars().count() >= 12);
        }
    });
    let unlock = manager.clone();
    main.on_unlock_passkey_manager(move |password| {
        let Some(main) = unlock.main.upgrade() else {
            return;
        };
        if password.is_empty() {
            main.set_passkey_manager_error(main.global::<I18n>().invoke_password_required());
            return;
        }
        unlock.unlock(&main, Zeroizing::new(password.to_string()), false);
    });
    let create = manager.clone();
    main.on_create_passkey_vault(move |password, confirmation| {
        let Some(main) = create.main.upgrade() else {
            return;
        };
        let messages = main.global::<I18n>();
        if password.chars().count() < 12 {
            main.set_passkey_manager_error(messages.invoke_vault_password_too_short());
        } else if password != confirmation {
            main.set_passkey_manager_error(messages.invoke_passwords_do_not_match());
        } else {
            create.unlock(&main, Zeroizing::new(password.to_string()), true);
        }
    });
    let change = manager.clone();
    main.on_change_passkey_vault_password(move |password, confirmation| {
        let Some(main) = change.main.upgrade() else {
            return;
        };
        let messages = main.global::<I18n>();
        if password.chars().count() < 12 {
            main.set_passkey_manager_error(messages.invoke_new_password_too_short());
        } else if password != confirmation {
            main.set_passkey_manager_error(messages.invoke_new_passwords_do_not_match());
        } else {
            let password = Zeroizing::new(password.to_string());
            clear_password(&main);
            change.with_session(
                &main,
                messages.invoke_vault_password_change_failed(),
                move |vault| vault.change_password(&password),
                |_, main, ()| {
                    main.set_passkey_manager_mode(1);
                    set_main_status(
                        main,
                        main.global::<I18n>().invoke_vault_password_changed(),
                        false,
                    );
                },
            );
        }
    });
}

fn wire_deletion(main: &MainWindow, manager: &Rc<Manager>) {
    let remove = manager.clone();
    main.on_delete_passkey(move |id| {
        let Some(main) = remove.main.upgrade() else {
            return;
        };
        let messages = main.global::<I18n>();
        let Ok(id) = data_encoding::BASE64URL_NOPAD.decode(id.as_bytes()) else {
            main.set_passkey_manager_error(messages.invoke_invalid_passkey_id());
            main.set_passkey_manager_mode(1);
            return;
        };
        remove.with_session(
            &main,
            messages.invoke_vault_save_failed(),
            move |vault| vault.delete_credential(&id),
            |manager, main, deleted| {
                main.set_pending_passkey_id("".into());
                main.set_pending_passkey_title("".into());
                main.set_passkey_manager_mode(1);
                let messages = main.global::<I18n>();
                if deleted {
                    manager.refresh(main);
                    set_main_status(main, messages.invoke_passkey_deleted(), false);
                } else {
                    main.set_passkey_manager_error(messages.invoke_passkey_not_found());
                }
            },
        );
    });

    let delete = manager.clone();
    main.on_delete_passkey_vault(move || {
        let Some(main) = delete.main.upgrade() else {
            return;
        };
        delete.with_session(
            &main,
            main.global::<I18n>().invoke_vault_delete_failed(),
            |vault| vault.delete(),
            |_, main, ()| {
                main.set_passkey_vault_created(false);
                main.invoke_dismiss_passkey_manager();
                set_main_status(main, main.global::<I18n>().invoke_vault_deleted(), false);
            },
        );
    });
}

fn wire_backup(main: &MainWindow, manager: &Rc<Manager>) {
    let cancel = manager.clone();
    main.on_cancel_passkey_backup(move || {
        cancel.pending.take();
    });
    let export = manager.clone();
    main.on_export_passkey_backup(move || {
        if let Some(main) = export.main.upgrade() {
            export.choose(&main, FileDialogKind::Save);
        }
    });
    let select = manager.clone();
    main.on_select_passkey_backup(move || {
        if let Some(main) = select.main.upgrade() {
            select.choose(&main, FileDialogKind::Open);
        }
    });
    let preview = manager.clone();
    main.on_preview_passkey_backup(move |password| {
        let Some(main) = preview.main.upgrade() else {
            return;
        };
        let messages = main.global::<I18n>();
        if password.is_empty() {
            main.set_passkey_manager_error(messages.invoke_password_required());
            return;
        }
        let Some(path) = preview.selected_backup() else {
            return;
        };
        let password = Zeroizing::new(password.to_string());
        clear_password(&main);
        preview.with_session(
            &main,
            messages.invoke_passkey_backup_open_failed(),
            move |vault| vault.prepare_import(&path, &password),
            |manager, main, (preview, prepared)| {
                manager
                    .pending
                    .replace(Some(PendingImport::Reviewed(prepared)));
                apply_backup_preview(main, &preview);
                main.set_passkey_manager_mode(6);
            },
        );
    });
    let import = manager.clone();
    main.on_import_passkey_backup(move || {
        let Some(main) = import.main.upgrade() else {
            return;
        };
        if main.get_passkey_manager_busy() {
            return;
        }
        let Some(PendingImport::Reviewed(prepared)) = import.pending.take() else {
            return;
        };
        clear_backup_preview(&main);
        main.set_passkey_manager_mode(1);
        import.with_session(
            &main,
            main.global::<I18n>().invoke_passkey_backup_failed(),
            move |vault| vault.apply_import(prepared),
            |manager, main, count| {
                main.set_passkey_query("".into());
                manager.refresh(main);
                let message = main
                    .global::<I18n>()
                    .invoke_passkey_backup_imported(i32::try_from(count).unwrap_or(i32::MAX));
                set_main_status(main, message, false);
            },
        );
    });
}

fn apply_backup_preview(main: &MainWindow, preview: &VaultBackupPreview) {
    main.set_passkey_backup_preview_total(
        i32::try_from(preview.credential_count).unwrap_or(i32::MAX),
    );
    main.set_passkey_backup_preview_sites(i32::try_from(preview.site_count).unwrap_or(i32::MAX));
    main.set_passkey_backup_preview(preview.account_labels.join("\n").into());
}

fn clear_backup_preview(main: &MainWindow) {
    main.set_passkey_backup_preview_total(0);
    main.set_passkey_backup_preview_sites(0);
    main.set_passkey_backup_preview("".into());
}

fn items(vault: &VaultSession, main: &MainWindow, query: &str) -> Vec<PasskeyItem> {
    let needle = deunicode::deunicode(query.trim()).to_lowercase();
    let zone = TimeZone::system();
    vault
        .summaries()
        .into_iter()
        .filter_map(|summary| {
            let messages = main.global::<I18n>();
            let unnamed_account = messages.invoke_unnamed_account();
            let title = summary
                .label()
                .unwrap_or(unnamed_account.as_str())
                .to_owned();
            let searchable =
                deunicode::deunicode(&format!("{title} {} {}", summary.rp_id, summary.username))
                    .to_lowercase();
            if !needle.is_empty() && !searchable.contains(&needle) {
                return None;
            }
            let account = if summary.username.trim().is_empty() || summary.username == title {
                title
            } else {
                format!("{title} · {}", summary.username)
            };
            Some(PasskeyItem {
                id: data_encoding::BASE64URL_NOPAD
                    .encode(&summary.credential_id)
                    .into(),
                title: summary.rp_id.into(),
                subtitle: account.into(),
                activity: summary.last_used_at.map_or_else(
                    || messages.invoke_passkey_never_used(),
                    |timestamp| local_time(&zone, timestamp, "%Y-%m-%d %H:%M"),
                ),
                created: local_time(&zone, summary.created_at, "%Y-%m-%d"),
            })
        })
        .collect()
}

fn local_time(zone: &TimeZone, timestamp: u64, format: &str) -> SharedString {
    i64::try_from(timestamp)
        .ok()
        .and_then(|seconds| Timestamp::from_second(seconds).ok())
        .map_or_else(
            || "—".into(),
            |instant| {
                zone.to_datetime(instant)
                    .strftime(format)
                    .to_string()
                    .into()
            },
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_with_a_lost_session_can_reset_the_pending_selection() {
        let _runtime = slint_snapshot::SnapshotRuntime::new().unwrap();
        let main = MainWindow::new().unwrap();
        let manager = Manager::new(&main);
        wire_backup(&main, &manager);
        let path = PathBuf::from("backup.oksyd-passkeys");
        manager
            .pending
            .replace(Some(PendingImport::Selected(path.clone())));
        assert_eq!(manager.selected_backup(), Some(path));
        main.set_passkey_manager_mode(5);
        main.set_passkey_manager_unlocked(true);
        main.set_passkey_manager_password("example".into());
        main.set_passkey_manager_password_visible(true);
        main.set_passkey_backup_preview("example account".into());

        // No vault exists, so with_session synchronously cancels the preview.
        // No chooser, decryption or worker is involved.
        main.invoke_preview_passkey_backup(main.get_passkey_manager_password());

        assert!(manager.pending.borrow().is_none());
        assert!(!main.get_passkey_manager_busy());
        assert!(!main.get_passkey_manager_unlocked());
        assert_eq!(main.get_passkey_manager_mode(), 0);
        assert!(main.get_passkey_manager_password().is_empty());
        assert!(!main.get_passkey_manager_password_visible());
        assert!(main.get_passkey_backup_preview().is_empty());
        assert!(!main.get_passkey_manager_error().is_empty());
    }

    #[test]
    fn rejected_vault_job_locks_and_drops_pending_sensitive_data() {
        // The headless platform has no event-loop proxy. Scheduling must
        // fail synchronously without leaving the UI busy or invoking finish.
        let _runtime = slint_snapshot::SnapshotRuntime::new().unwrap();
        let main = MainWindow::new().unwrap();
        let manager = Manager::new(&main);
        main.set_passkey_manager_unlocked(true);
        main.set_passkey_manager_password("example".into());
        main.set_passkey_manager_password_confirmation("example".into());
        main.set_passkey_vault_delete_confirmation("example".into());
        manager
            .pending
            .replace(Some(PendingImport::Selected("example".into())));
        let epoch = manager.epoch.get();
        manager.run(&main, || (), |_, _, ()| panic!("rejected task completed"));
        assert_ne!(manager.epoch.get(), epoch);
        assert!(!main.get_passkey_manager_busy());
        assert!(!main.get_passkey_manager_unlocked());
        assert!(main.get_passkey_manager_password().is_empty());
        assert!(main.get_passkey_manager_password_confirmation().is_empty());
        assert!(main.get_passkey_vault_delete_confirmation().is_empty());
        assert!(manager.pending.borrow().is_none());
        assert!(!main.get_passkey_manager_error().is_empty());
    }

    #[test]
    fn passkey_dates_use_the_local_calendar_and_reject_out_of_range_times() {
        let zone = TimeZone::fixed(jiff::tz::offset(-5));
        assert_eq!(local_time(&zone, 0, "%Y-%m-%d"), "1969-12-31");
        assert_eq!(local_time(&zone, 0, "%Y-%m-%d %H:%M"), "1969-12-31 19:00");
        for timestamp in [i64::MAX.cast_unsigned(), u64::MAX] {
            assert_eq!(local_time(&zone, timestamp, "%Y-%m-%d"), "—");
        }
    }
}
