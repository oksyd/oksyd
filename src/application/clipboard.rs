//! The clipboard palette owns no history. Every action is resolved by a
//! stable history id, even when a new observation arrives during selection.
mod cleanup;
mod composer;
mod labels;
mod listing;
mod metadata;
mod pinning;
mod privacy;
mod storage;
mod temporary;
mod text_tools;
mod transfer;

pub(super) use listing::{age_labels, neighbor};
pub(super) use transfer::{PendingTransfer, Transfer};

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::{Context, Result};
use slint::{
    ComponentHandle, Model, ModelExt, ModelRc, Rgba8Pixel, SharedPixelBuffer, SharedString,
};

use super::{UiHandles, screenshots};
use crate::{
    i18n::Preferences,
    platform::paste::PasteTarget,
    providers::clipboard::{
        ClipboardEvent, ClipboardHistory, ClipboardImageData, ClipboardPreview, ClipboardStorage,
        ClipboardWatcher,
    },
    ui::{
        ClipboardDetails, ClipboardInspector, ClipboardMatch, ClipboardNotice, ClipboardWindow,
        I18n, MainWindow, OksydTheme, runtime,
    },
    worker::{self, RecoverLock},
};

struct Panel {
    windows: UiHandles,
    history: Arc<ClipboardHistory>,
    watcher: ClipboardWatcher,
    privacy: Cell<privacy::Privacy>,
    countdown: slint::Timer,
    temporary_timer: temporary::Countdown,
    notice_timer: slint::Timer,
    preferences: Arc<Mutex<Preferences>>,
    #[cfg(all(unix, not(target_os = "macos")))]
    _monitor: Option<crate::platform::SessionMonitor>,
    _storage: ClipboardStorage,
    target: RefCell<Option<PasteTarget>>,
    opening: Cell<bool>,
    request: PendingTransfer,
    workspace_copy: PendingTransfer,
}

pub(super) fn wire(
    main: &MainWindow,
    ui: &ClipboardWindow,
    windows: &UiHandles,
    history: &Arc<ClipboardHistory>,
    preferences: &Arc<Mutex<Preferences>>,
    session: &Arc<screenshots::Session>,
) -> Result<()> {
    let storage = storage::wire(main, ui, history, preferences)?;
    let weak = ui.as_weak();
    #[cfg(all(unix, not(target_os = "macos")))]
    let monitor = privacy::monitor(main);
    #[cfg(all(unix, not(target_os = "macos")))]
    let checking = monitor.is_some();
    #[cfg(not(all(unix, not(target_os = "macos"))))]
    let checking = false;
    let privacy = privacy::initial(checking, &preferences.lock_recover());
    history.set_paused(privacy.get().paused());
    let watcher = ClipboardWatcher::start_with_events(Arc::clone(history), move |event| {
        let notice = match event {
            ClipboardEvent::Changed => ClipboardNotice::None,
            ClipboardEvent::Protected => ClipboardNotice::Protected,
            ClipboardEvent::TooLarge => ClipboardNotice::TooLarge,
            ClipboardEvent::Unavailable => ClipboardNotice::Unavailable,
            ClipboardEvent::ClearUnconfirmed => ClipboardNotice::ClearUnconfirmed,
        };
        let _ = weak.upgrade_in_event_loop(move |ui| ui.invoke_observed(notice));
    })
    .context("failed to initialize clipboard history")?;
    let panel = Rc::new(Panel {
        windows: windows.clone(),
        history: Arc::clone(history),
        watcher,
        privacy,
        countdown: slint::Timer::default(),
        temporary_timer: temporary::Countdown::default(),
        notice_timer: slint::Timer::default(),
        preferences: Arc::clone(preferences),
        #[cfg(all(unix, not(target_os = "macos")))]
        _monitor: monitor,
        _storage: storage,
        target: RefCell::default(),
        opening: Cell::default(),
        request: PendingTransfer::default(),
        workspace_copy: PendingTransfer::default(),
    });
    if let Some(launcher) = windows.launcher.upgrade() {
        launcher.set_clipboard_history_enabled(history.is_enabled());
    }
    privacy::wire(main, &panel);
    temporary::wire(main, ui, &panel);
    composer::wire(main, ui, &panel);
    text_tools::wire(main, ui, &panel);
    wire_preview(main, ui, history);
    wire_actions(main, ui, &panel, session);
    let actions = Rc::clone(&panel);
    main.on_open_clipboard(move |external| actions.toggle(external));
    let actions = Rc::clone(&panel);
    ui.on_dismiss(move || actions.close());
    let actions = Rc::clone(&panel);
    ui.window().on_close_requested(move || {
        actions.close();
        slint::CloseRequestResponse::KeepWindowShown
    });
    let actions = Rc::clone(&panel);
    ui.on_refresh(move || actions.refresh_visible());
    let actions = Rc::clone(&panel);
    ui.on_observed(move |notice| actions.observe(notice));
    let actions = Rc::clone(&panel);
    ui.on_filter(move |_| actions.refresh(false));
    let actions = Rc::clone(&panel);
    ui.on_enable_history(move || {
        if let Some(main) = actions.windows.main.upgrade() {
            main.invoke_set_clipboard_history(true);
            if actions.history.is_enabled() {
                actions.watcher.refresh();
            } else if let Some(ui) = actions.windows.clipboard.upgrade() {
                ui.set_error_message(ui.global::<I18n>().invoke_setting_save_failed());
            }
        }
    });
    ui.on_choose(move |id, paste| {
        if let Ok(id) = id.parse() {
            transfer::Surface::Palette.submit(
                &panel,
                transfer::Selection::Item(id),
                if paste {
                    Transfer::Paste
                } else {
                    Transfer::Copy
                },
            );
        }
    });
    Ok(())
}

fn wire_actions(
    main: &MainWindow,
    ui: &ClipboardWindow,
    panel: &Rc<Panel>,
    session: &Arc<screenshots::Session>,
) {
    let actions = Rc::clone(panel);
    main.on_refresh_clipboard(move |preserve| actions.refresh_workspace(preserve));
    let actions = Rc::clone(panel);
    main.on_copy_clipboard_item(move |id| {
        if let Ok(id) = id.parse() {
            transfer::Surface::Workspace.copy(&actions, transfer::Selection::Item(id), false);
        }
    });

    cleanup::wire(main, ui, panel);
    labels::wire(main, ui, panel);
    pinning::wire(main, ui, panel);

    let actions = Rc::clone(panel);
    let session = Arc::clone(session);
    let edit = move |id: SharedString| {
        if !actions.hidden()
            && let Ok(id) = id.parse()
            && let Some(ClipboardPreview::Image(image)) = actions.history.preview(id)
        {
            actions.close();
            screenshots::start_clipboard_image(&actions.windows, &session, image);
        }
    };
    main.on_edit_clipboard_item(edit.clone());
    ui.on_edit(edit);
}

pub(super) fn clipboard_image(image: &ClipboardImageData) -> Option<slint::Image> {
    let width = u32::try_from(image.width).ok()?;
    let height = u32::try_from(image.height).ok()?;
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(&image.bytes, width, height);
    Some(slint::Image::from_rgba8(buffer))
}

fn wire_preview(main: &MainWindow, ui: &ClipboardWindow, history: &Arc<ClipboardHistory>) {
    let images = Arc::clone(history);
    let preview_image = move |id: SharedString| {
        if let Ok(id) = id.parse()
            && let Some(ClipboardPreview::Image(image)) = images.preview(id)
        {
            clipboard_image(&image).unwrap_or_default()
        } else {
            slint::Image::default()
        }
    };
    main.on_clipboard_preview_image(preview_image.clone());
    ui.on_preview_image(preview_image);
    let texts = Arc::clone(history);
    let preview_text = move |id: SharedString| {
        id.parse()
            .ok()
            .and_then(|id| texts.text(id))
            .map_or_else(SharedString::default, |text| text.as_ref().into())
    };
    main.on_clipboard_preview_text(preview_text.clone());
    ui.on_preview_text(preview_text);
    for inspector in [
        main.global::<ClipboardInspector>(),
        ui.global::<ClipboardInspector>(),
    ] {
        let window = main.as_weak();
        inspector.on_index_of(|id, items| {
            items
                .iter()
                .position(|row| row.id == id)
                .and_then(|i| i32::try_from(i).ok())
                .unwrap_or(-1)
        });
        inspector.on_refresh_ages(move |rows| {
            if let Some(main) = window.upgrade() {
                listing::refresh_ages(&rows, &main.global::<I18n>());
            }
        });
        let matches = Arc::clone(history);
        inspector.on_matches(move |id, query| {
            let Some(positions) = id
                .parse()
                .ok()
                .and_then(|id| matches.match_positions(id, &query))
            else {
                return ModelRc::default();
            };
            ModelRc::new(positions.len().map(move |step| {
                positions.at(step).map_or_default(|hit| ClipboardMatch {
                    start: hit.start,
                    end: hit.end,
                    index: hit.index,
                    count: hit.count,
                })
            }))
        });
        inspector.on_details(move |when, lifetime, pinned, text| {
            let captured_at = when.parse().ok();
            let expires = if pinned {
                None
            } else {
                captured_at.and_then(|seconds| metadata::expiry(seconds, lifetime.parse().ok()?))
            };
            let (characters, lines) = metadata::text_counts(&text);
            ClipboardDetails {
                captured: captured_at
                    .and_then(metadata::local_time)
                    .unwrap_or_default()
                    .into(),
                expires: expires.unwrap_or_default().into(),
                characters,
                lines,
            }
        });
    }
}

impl Panel {
    fn publish_notice(&self, notice: ClipboardNotice) {
        if let Some(ui) = self.windows.clipboard.upgrade() {
            ui.set_clipboard_notice(notice);
        }
        if let Some(main) = self.windows.main.upgrade() {
            main.set_clipboard_notice(notice);
        }
        if let Some(launcher) = self.windows.launcher.upgrade() {
            launcher.set_clipboard_notice(notice);
        }
    }

    fn clear_notice(&self) {
        self.notice_timer.stop();
        self.publish_notice(ClipboardNotice::None);
    }

    fn observe(self: &Rc<Self>, notice: ClipboardNotice) {
        if notice == ClipboardNotice::None {
            self.clear_notice();
            self.refresh_visible();
            return;
        }
        if notice == ClipboardNotice::ClearUnconfirmed {
            self.report_transfer(transfer::Feedback::ClearUnconfirmed);
            return;
        }
        if !self.history.is_enabled() || self.privacy.get().paused() || self.hidden() {
            return;
        }
        self.publish_notice(notice);
        let weak = Rc::downgrade(self);
        self.notice_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_secs(10),
            move || {
                if let Some(panel) = weak.upgrade() {
                    panel.clear_notice();
                }
            },
        );
    }

    fn blocked(&self) -> bool {
        self.locked()
            || runtime::screenshot_editor_active()
            || self
                .windows
                .main
                .upgrade()
                .is_none_or(|main| main.get_close_blocked())
            || self
                .windows
                .launcher
                .upgrade()
                .is_none_or(|launcher| launcher.get_busy() || launcher.get_show_totp_form())
    }

    fn toggle(self: &Rc<Self>, external: bool) {
        let Some(ui) = self.windows.clipboard.upgrade() else {
            return;
        };
        if self.opening.get() || ui.window().is_visible() {
            self.close();
            return;
        }
        if self.blocked() {
            return;
        }
        // Invalidate late paste feedback as soon as a new panel is requested.
        self.request.cancel();
        self.watcher.refresh();
        if let Some(launcher) = self.windows.launcher.upgrade()
            && launcher.window().is_visible()
        {
            launcher.invoke_dismiss();
            self.show(None);
            return;
        }
        if !external || self.hidden() || !self.history.is_enabled() {
            self.show(None);
            return;
        }
        // The original control has to be identified before our window takes
        // focus. This bounded lookup never runs on the UI thread.
        self.opening.set(true);
        let panel = Rc::clone(self);
        let token = panel.request.begin();
        worker::run(
            "oksyd-clipboard-focus",
            || Ok(PasteTarget::focused()),
            move |target| {
                if !panel.request.finish(&token) {
                    return;
                }
                panel.opening.set(false);
                if !panel.blocked()
                    && !panel
                        .windows
                        .launcher
                        .upgrade()
                        .is_some_and(|launcher| launcher.window().is_visible())
                {
                    // A failed focus lookup leaves the panel in copy-only mode.
                    panel.show(target.unwrap_or_default());
                }
            },
        );
    }

    fn show(&self, target: Option<PasteTarget>) {
        let Some(ui) = self.windows.clipboard.upgrade() else {
            return;
        };
        if let Some(main) = self.windows.main.upgrade() {
            ui.global::<OksydTheme>()
                .set_mode(main.get_theme_preference());
        }
        let target = target.filter(|_| !self.hidden() && self.history.is_enabled());
        ui.set_can_paste(target.is_some());
        self.target.replace(target);
        self.refresh(false);
        if let Err(error) = ui.show() {
            crate::diagnostics::error("clipboard window", &error.to_string());
            self.close();
            return;
        }
        ui.invoke_prepare_for_show();
    }

    fn close(&self) {
        self.request.cancel();
        self.opening.set(false);
        self.target.take();
        if let Some(ui) = self.windows.clipboard.upgrade() {
            ui.invoke_prepare_for_hide();
            runtime::hide_window(ui.window());
            ui.set_query("".into());
            ui.set_error_message("".into());
            ui.set_selection(0);
            ui.set_pinned_count(0);
            ui.set_expanded(false);
            ui.set_can_paste(false);
            ui.set_busy(false);
            ui.set_items(ModelRc::default());
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn privacy_actions_sync_all_windows_and_discard_previous_queries()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{ClipboardHistory, ClipboardWindow, MainWindow, UiHandles, screenshots};
        use crate::ui::{ClipboardNotice, LauncherWindow};
        use slint::ComponentHandle;
        use std::sync::Arc;

        let _runtime = slint_snapshot::SnapshotRuntime::new()?;
        let main = MainWindow::new()?;
        let launcher = LauncherWindow::new()?;
        let panel = ClipboardWindow::new()?;
        let windows = UiHandles {
            main: main.as_weak(),
            launcher: launcher.as_weak(),
            clipboard: panel.as_weak(),
            screenshot_editor: slint::Weak::default(),
        };
        let history = Arc::new(ClipboardHistory::default());
        let dir = tempfile::tempdir()?;
        super::wire(
            &main,
            &panel,
            &windows,
            &history,
            &Arc::new(std::sync::Mutex::new(
                crate::i18n::Preferences::test_defaults(dir.path().join("settings.json")),
            )),
            &Arc::new(screenshots::Session::default()),
        )?;
        panel.set_query("previous".into());
        main.set_clipboard_query("previous".into());
        launcher.set_query("  ;previous".into());
        launcher.set_action_mode(true);
        launcher.on_query_edited(|query| assert_eq!(query, ";"));
        panel.invoke_observed(ClipboardNotice::Protected);
        assert_eq!(
            main.get_clipboard_notice(),
            ClipboardNotice::None,
            "recording is off"
        );
        main.set_clipboard_notice(ClipboardNotice::Protected);
        panel.set_clipboard_notice(ClipboardNotice::Protected);
        launcher.set_clipboard_notice(ClipboardNotice::Protected);
        panel.invoke_privacy_action(crate::ui::ClipboardPrivacyAction::PauseTimed);
        assert_eq!(main.get_clipboard_notice(), ClipboardNotice::None);
        assert_eq!(panel.get_clipboard_notice(), ClipboardNotice::None);
        assert_eq!(launcher.get_clipboard_notice(), ClipboardNotice::None);
        assert_eq!(main.get_privacy().minutes, 15);
        assert!(!main.get_privacy().hidden);
        panel.set_can_paste(true);
        main.invoke_privacy_action(crate::ui::ClipboardPrivacyAction::Toggle);
        assert!(!panel.get_can_paste());
        assert!(panel.get_query().is_empty() && main.get_clipboard_query().is_empty());
        assert_eq!(launcher.get_query(), ";");
        assert!(!launcher.get_action_mode());
        assert!(launcher.get_privacy().active && panel.get_privacy().active);
        launcher.invoke_privacy_action(crate::ui::ClipboardPrivacyAction::Toggle);
        assert!(panel.get_privacy().paused && !launcher.get_privacy().hidden);
        assert!(
            !panel.get_can_paste(),
            "revealing history cannot restore an old paste target"
        );
        main.invoke_privacy_action(crate::ui::ClipboardPrivacyAction::Resume);
        assert!(!launcher.get_privacy().paused);
        main.invoke_clipboard_session_changed(true, false);
        assert!(panel.get_privacy().hidden);
        main.invoke_clipboard_session_changed(false, false);
        assert!(!panel.get_privacy().hidden);
        main.set_clipboard_protect_remote(false);
        main.invoke_clipboard_session_changed(false, true);
        assert!(!main.get_privacy().active);
        main.set_clipboard_protect_remote(true);
        main.invoke_clipboard_policy_applied();
        assert!(launcher.get_privacy().hidden && main.get_privacy().paused);
        assert!(!history.is_enabled());
        Ok(())
    }

    #[test]
    fn clipboard_reopens_with_fresh_input_after_dismissal_or_blur()
    -> Result<(), Box<dyn std::error::Error>> {
        use super::{ClipboardHistory, ClipboardWindow, MainWindow, UiHandles, screenshots};
        use crate::{
            i18n::{ClipboardPause, ClipboardPrivacy, Preferences},
            ui::LauncherWindow,
        };
        use slint::{
            ComponentHandle,
            platform::{Key, WindowEvent},
        };
        use std::sync::Arc;

        let runtime = slint_snapshot::SnapshotRuntime::new()?;
        let main = MainWindow::new()?;
        let launcher = LauncherWindow::new()?;
        let panel = ClipboardWindow::new()?;
        let window = panel.window();
        runtime.set_size(window, (420, 554), 1.)?;
        let windows = UiHandles {
            main: main.as_weak(),
            launcher: launcher.as_weak(),
            clipboard: panel.as_weak(),
            screenshot_editor: slint::Weak::default(),
        };
        // Enable the real search field without reading the desktop clipboard.
        let history = Arc::new(ClipboardHistory::default());
        history.set_enabled(true);
        let dir = tempfile::tempdir()?;
        let mut preferences = Preferences::test_defaults(dir.path().join("settings.json"));
        preferences.save_clipboard_privacy(ClipboardPrivacy {
            pause: ClipboardPause::Manual,
            ..Default::default()
        })?;
        super::wire(
            &main,
            &panel,
            &windows,
            &history,
            &Arc::new(std::sync::Mutex::new(preferences)),
            &Arc::new(screenshots::Session::default()),
        )?;
        // Dispatch directly so a transient blur and reactivation can happen
        // before the next timer tick runs the pending dismissal.
        let focus = |active| window.dispatch_event(WindowEvent::WindowActiveChanged(active));
        let assert_search_focus = || -> Result<(), Box<dyn std::error::Error>> {
            let field = runtime
                .focused_element(window)?
                .ok_or("missing keyboard focus")?;
            assert_eq!(field.id(), "clipboard-panel-search");
            Ok(())
        };
        main.invoke_open_clipboard(false);
        focus(true);
        // A hotkey can destroy the surface before either key-up or focus-out.
        // A modifier that survives dismissal would suppress the next text input.
        runtime.key_down(window, Key::Control)?;
        main.invoke_open_clipboard(false);
        assert!(!window.is_visible());
        main.invoke_open_clipboard(false);
        focus(true);
        assert_search_focus()?;
        runtime.type_text(window, "中文")?;
        assert_eq!(panel.get_query(), "中文");
        let _ = window.take_snapshot()?;
        focus(false);
        let _ = window.take_snapshot()?;
        focus(true);
        slint::platform::update_timers_and_animations();
        assert!(
            window.is_visible(),
            "a transient focus change must not dismiss the panel"
        );
        assert_search_focus()?;

        for _ in 0..3 {
            focus(false);
            let _ = window.take_snapshot()?;
            assert!(window.is_visible(), "drawing must not destroy the window");
            window.dispatch_event(WindowEvent::CloseRequested);
            assert!(!window.is_visible());
            assert!(panel.get_query().is_empty());
            main.invoke_open_clipboard(false);
            slint::platform::update_timers_and_animations();
            assert!(window.is_visible(), "stale blur after reopening");
            focus(true);
            let _ = window.take_snapshot()?;
            assert_search_focus()?;
            runtime.type_text(window, "搜索")?;
            assert_eq!(panel.get_query(), "搜索");
        }

        focus(false);
        let _ = window.take_snapshot()?;
        assert!(window.is_visible());
        slint::platform::update_timers_and_animations();
        assert!(!window.is_visible());
        Ok(())
    }
}
