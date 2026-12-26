//! Commit local clipboard choices before applying them to the live history.
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use slint::ComponentHandle;

use super::{State, UiHandles, set_main_status};
use crate::{
    i18n::{ClipboardClearPreference, ClipboardPolicy, Preferences},
    providers::clipboard::ClipboardHistory,
    ui::{ClipboardClearPreview, ClipboardClearResult, I18n, MainWindow},
    worker::RecoverLock,
};

pub(super) fn display(main: &MainWindow, preferences: &Preferences) {
    display_policy(
        main,
        preferences.clipboard_clear(),
        preferences.clipboard_history(),
        preferences.clipboard_policy(),
    );
}

fn display_policy(
    main: &MainWindow,
    clear: ClipboardClearPreference,
    enabled: bool,
    policy: ClipboardPolicy,
) {
    main.set_clipboard_clear_preference(clear.ui_index());
    main.set_clipboard_history_enabled(enabled);
    main.set_clipboard_persistent(policy.persistent);
    main.set_clipboard_pinned_only(policy.pinned_only);
    main.set_clipboard_record_images(policy.record_images);
    main.set_clipboard_images_in_memory(policy.images_in_memory);
    main.set_clipboard_protect_remote(policy.protect_remote);
    main.set_clipboard_retention(policy.retention_index());
    main.set_clipboard_limit(policy.limit_index());
}

#[derive(Clone, Copy)]
enum Change {
    ClearAfter(i32),
    Enabled(bool),
    Scope(i32),
    RecordImages(bool),
    ImagesInMemory(bool),
    ProtectRemote(bool),
    Retention(i32),
    Limit(i32),
}

impl Change {
    fn save(self, preferences: &mut Preferences) -> Result<()> {
        let mut policy = preferences.clipboard_policy();
        match self {
            Self::ClearAfter(index) => {
                let clear = ClipboardClearPreference::from_ui_index(index)
                    .context("invalid clipboard clear time")?;
                return preferences.save_clipboard_clear(clear);
            }
            Self::Enabled(enabled) => return preferences.save_clipboard_history(enabled),
            Self::Scope(index @ 0..=2) => {
                policy.persistent = index != 0;
                policy.pinned_only = index == 1;
            }
            Self::Scope(_) => bail!("invalid clipboard storage scope"),
            Self::RecordImages(enabled) => policy.record_images = enabled,
            Self::ImagesInMemory(enabled) => policy.images_in_memory = enabled,
            Self::ProtectRemote(enabled) => policy.protect_remote = enabled,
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

fn save_failed(main: &MainWindow, error: &anyhow::Error) {
    crate::diagnostics::error("clipboard preference save", &format!("{error:#}"));
    set_main_status(
        main,
        main.global::<I18n>().invoke_setting_save_failed(),
        true,
    );
}

pub(super) fn wire(
    main: &MainWindow,
    windows: &UiHandles,
    state: &Arc<Mutex<State>>,
    preferences: &Arc<Mutex<Preferences>>,
) {
    let history = Arc::clone(&state.lock_recover().clipboard);
    let panel = windows.clipboard.clone();
    let refresh = move || {
        if let Some(panel) = panel.upgrade() {
            panel.invoke_refresh();
        }
    };
    wire_cleanup(main, &history, preferences, refresh.clone());

    let weak = main.as_weak();
    let preferences = Arc::clone(preferences);
    let apply = move |change: Change, include_existing: bool| {
        let Some(main) = weak.upgrade() else { return };
        let mut prefs = preferences.lock_recover();
        let result = change.save(&mut prefs);
        let clear = prefs.clipboard_clear();
        let enabled = prefs.clipboard_history();
        let policy = prefs.clipboard_policy();
        // Restore the saved selection on failure. Slint may synchronously
        // request a pruning preview, so release the preferences lock first.
        drop(prefs);
        display_policy(&main, clear, enabled, policy);
        if let Err(error) = result {
            save_failed(&main, &error);
            return;
        }
        if !matches!(change, Change::ClearAfter(_)) {
            history.configure_with_consent(enabled, policy, include_existing);
            main.invoke_clipboard_policy_applied();
            refresh();
        }
        set_main_status(&main, main.global::<I18n>().invoke_setting_saved(), false);
    };

    main.on_set_clipboard_clear(update(apply.clone(), Change::ClearAfter));
    main.on_set_clipboard_history(update(apply.clone(), Change::Enabled));
    main.on_set_clipboard_record_images(update(apply.clone(), Change::RecordImages));
    main.on_set_clipboard_protect_remote(update(apply.clone(), Change::ProtectRemote));
    main.on_set_clipboard_retention(update(apply.clone(), Change::Retention));
    main.on_set_clipboard_limit(update(apply.clone(), Change::Limit));
    let scope = apply.clone();
    main.on_set_clipboard_scope(move |index, include| scope(Change::Scope(index), include));
    main.on_set_clipboard_images_in_memory(move |enabled, include| {
        apply(Change::ImagesInMemory(enabled), include);
    });
}

// Only the two explicit consent prompts may include existing entries.
fn update<T>(apply: impl Fn(Change, bool), change: fn(T) -> Change) -> impl Fn(T) {
    move |value| apply(change(value), false)
}

fn wire_cleanup(
    main: &MainWindow,
    history: &Arc<ClipboardHistory>,
    preferences: &Arc<Mutex<Preferences>>,
    refresh: impl Fn() + 'static,
) {
    let preview = Arc::clone(history);
    let prefs = Arc::clone(preferences);
    main.on_count_pruned(move |retention, index| {
        let policy = prefs.lock_recover().clipboard_policy();
        let next = if retention {
            policy.with_retention(index)
        } else {
            policy.with_limit(index)
        };
        next.map_or(0, |policy| count(preview.count_pruned(policy)))
    });
    let preview = Arc::clone(history);
    main.on_preview_clipboard_clear(move |range, pins| {
        let Ok(seconds) = clear_interval(range) else {
            return ClipboardClearPreview::default();
        };
        preview.preview_clear(seconds, pins).into()
    });

    let weak = main.as_weak();
    let history = Arc::clone(history);
    let preferences = Arc::clone(preferences);
    main.on_clear_clipboard_history(move |range, pins, system, expected| {
        let Some(main) = weak.upgrade() else {
            return ClipboardClearResult::Failed;
        };
        let Ok(seconds) = clear_interval(range) else {
            return ClipboardClearResult::Failed;
        };
        let mut prefs = preferences.lock_recover();
        let persistent = prefs.clipboard_policy().persistent;
        let result = history.clear_reviewed(seconds, pins, system, &expected, |now| {
            if persistent && seconds.is_none() && pins {
                prefs.save_clipboard_erase_pending(true).map(|()| None)
            } else {
                prefs.save_clipboard_clear_pending(seconds, pins, now)
            }
        });
        drop(prefs);
        match result {
            Ok(true) => (),
            Ok(false) => return ClipboardClearResult::Changed,
            Err(error) => {
                save_failed(&main, &error);
                return ClipboardClearResult::Failed;
            }
        }
        refresh();
        let messages = main.global::<I18n>();
        let text = if persistent {
            messages.invoke_clipboard_cleanup_pending()
        } else if seconds.is_none() && pins {
            messages.invoke_clipboard_history_cleared()
        } else {
            messages.invoke_clipboard_range_cleared()
        };
        set_main_status(&main, text, false);
        ClipboardClearResult::Cleared
    });
}

fn count(value: usize) -> i32 {
    i32::try_from(value).unwrap_or(i32::MAX)
}

fn clear_interval(range: i32) -> Result<Option<u64>> {
    match range {
        0 => Ok(Some(300)),
        1 => Ok(Some(900)),
        2 => Ok(Some(3600)),
        3 => Ok(None),
        _ => bail!("invalid clipboard clear interval"),
    }
}
