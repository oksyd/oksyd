//! The writer owns persistence. Only publish confirmed changes to visible rows.
use std::{
    collections::HashSet,
    sync::{Arc, Mutex},
};

use anyhow::Result;
use slint::{ComponentHandle, Model, ModelRc};

use crate::{
    i18n::Preferences,
    providers::clipboard::{ClipboardHistory, ClipboardStorage, StorageEvent},
    ui::{ClipboardItem, ClipboardStorageStatus, ClipboardWindow, I18n, MainWindow},
    worker::RecoverLock,
};

pub(super) fn wire(
    main: &MainWindow,
    ui: &ClipboardWindow,
    history: &Arc<ClipboardHistory>,
    preferences: &Arc<Mutex<Preferences>>,
) -> Result<ClipboardStorage> {
    let retry = Arc::clone(history);
    let workspace = main.as_weak();
    let window = ui.as_weak();
    let retry = move || {
        if !retry.retry_storage() {
            return;
        }
        if let Some(main) = workspace.upgrade() {
            main.set_clipboard_storage_status(ClipboardStorageStatus::Retrying);
            clear_storage_warning(&main);
        }
        if let Some(ui) = window.upgrade() {
            ui.set_storage_status(ClipboardStorageStatus::Retrying);
        }
    };
    main.on_retry_clipboard_storage(retry.clone());
    ui.on_retry_storage(retry);
    let workspace = main.as_weak();
    let window = ui.as_weak();
    let cleanup_preferences = Arc::clone(preferences);
    let state = Arc::clone(history);
    ClipboardStorage::start(
        Arc::clone(history),
        move |pending| {
            cleanup_preferences
                .lock_recover()
                .acknowledge_clipboard_cleanup(pending)
        },
        move |event| {
            let panel = window.clone();
            let history = Arc::clone(&state);
            let _ = workspace.upgrade_in_event_loop(move |main| {
                update_storage_status(&main, event);
                if let Some(ui) = panel.upgrade() {
                    ui.set_storage_status(main.get_clipboard_storage_status());
                    match event {
                        StorageEvent::Restored => ui.invoke_refresh(),
                        StorageEvent::Saved
                        | StorageEvent::Erased
                        | StorageEvent::Recovered
                        | StorageEvent::Cleaned => {
                            let saved = history.saved_ids();
                            update_saved_rows(&ui.get_items(), &saved);
                            update_saved_rows(&main.get_clipboard_items(), &saved);
                        }
                        StorageEvent::WaitingForKeyring | StorageEvent::Failed => {}
                    }
                }
            });
        },
    )
}

fn clear_storage_warning(main: &MainWindow) {
    let messages = main.global::<I18n>();
    let text = main.get_status_text();
    if text == messages.invoke_clipboard_keyring_pending()
        || text == messages.invoke_clipboard_storage_failed()
    {
        main.invoke_present_status("".into(), false);
    }
}

// A late write must not reset search, scrolling, selection or a held preview.
fn update_saved_rows(rows: &ModelRc<ClipboardItem>, saved: &HashSet<u64>) {
    for (index, mut item) in rows.iter().enumerate() {
        let present = item.id.parse().is_ok_and(|id| saved.contains(&id));
        if item.saved != present {
            item.saved = present;
            rows.set_row_data(index, item);
        }
    }
}

fn update_storage_status(main: &MainWindow, event: StorageEvent) {
    let messages = main.global::<I18n>();
    let previous = main.get_clipboard_storage_status();
    let status = match event {
        StorageEvent::WaitingForKeyring => ClipboardStorageStatus::WaitingForKeyring,
        StorageEvent::Failed => ClipboardStorageStatus::Failed,
        StorageEvent::Saved
        | StorageEvent::Restored
        | StorageEvent::Recovered
        | StorageEvent::Erased
        | StorageEvent::Cleaned => ClipboardStorageStatus::Ready,
    };
    main.set_clipboard_storage_status(status);
    if matches!(event, StorageEvent::Erased | StorageEvent::Cleaned)
        && main.get_clipboard_persistent()
    {
        let message = if event == StorageEvent::Cleaned {
            messages.invoke_clipboard_range_cleared()
        } else {
            messages.invoke_clipboard_history_cleared()
        };
        main.invoke_present_status(message, false);
    } else if previous != status {
        match status {
            ClipboardStorageStatus::WaitingForKeyring => {
                main.invoke_present_status(messages.invoke_clipboard_keyring_pending(), true);
            }
            ClipboardStorageStatus::Failed => {
                main.invoke_present_status(messages.invoke_clipboard_storage_failed(), true);
            }
            ClipboardStorageStatus::Ready | ClipboardStorageStatus::Retrying => {
                clear_storage_warning(main);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ClipboardItem, update_saved_rows};
    use slint::{Model, ModelRc, VecModel};

    #[test]
    fn archive_confirmation_only_updates_the_affected_items() {
        let rows = ModelRc::new(VecModel::from(vec![
            ClipboardItem {
                id: "4".into(),
                saved: true,
                ..Default::default()
            },
            ClipboardItem {
                id: "2".into(),
                can_save: true,
                ..Default::default()
            },
        ]));
        update_saved_rows(&rows, &[2, 3].into());
        let first = rows.row_data(0).unwrap();
        assert_eq!(first.id, "4");
        assert!(!first.saved && !first.can_save);
        let second = rows.row_data(1).unwrap();
        assert_eq!(second.id, "2");
        assert!(second.saved && second.can_save);
    }

    #[test]
    fn recovery_clears_only_clipboard_storage_feedback() -> Result<(), Box<dyn std::error::Error>> {
        use super::{ClipboardStorageStatus, MainWindow, StorageEvent, update_storage_status};

        let _runtime = slint_snapshot::SnapshotRuntime::new()?;
        let main = MainWindow::new()?;
        update_storage_status(&main, StorageEvent::WaitingForKeyring);
        assert_eq!(
            main.get_clipboard_storage_status(),
            ClipboardStorageStatus::WaitingForKeyring
        );
        assert!(main.get_status_visible());
        update_storage_status(&main, StorageEvent::Restored);
        assert_eq!(
            main.get_clipboard_storage_status(),
            ClipboardStorageStatus::Ready
        );
        assert!(!main.get_status_visible());
        assert!(!main.get_status_error());

        update_storage_status(&main, StorageEvent::WaitingForKeyring);
        update_storage_status(&main, StorageEvent::Failed);
        assert_eq!(
            main.get_clipboard_storage_status(),
            ClipboardStorageStatus::Failed
        );
        update_storage_status(&main, StorageEvent::Restored);
        assert!(!main.get_status_visible());

        update_storage_status(&main, StorageEvent::Failed);
        main.invoke_present_status("Other error".into(), true);
        update_storage_status(&main, StorageEvent::Recovered);
        assert_eq!(main.get_status_text(), "Other error");
        assert!(main.get_status_visible());
        Ok(())
    }
}
