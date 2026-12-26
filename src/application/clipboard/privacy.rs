//! Each surface reflects the same local choices plus temporary desktop protections.
use std::{
    cell::Cell,
    rc::Rc,
    time::{Duration, SystemTime},
};

use slint::{ComponentHandle, TimerMode};

use super::{MainWindow, Panel, runtime};
use crate::{
    i18n::{ClipboardPause as Pause, ClipboardPrivacy, Preferences},
    search::Query,
    ui::{ClipboardPrivacyAction as Action, ClipboardPrivacyState, I18n},
    worker::RecoverLock,
};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Session {
    Checking,
    Locked,
    #[default]
    Open,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Remote {
    #[default]
    Local,
    Disabled,
    Protected,
    Dismissed,
}

#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Privacy {
    choices: ClipboardPrivacy,
    session: Session,
    remote: Remote,
}

impl Privacy {
    fn active(self) -> bool {
        self.choices.mode || self.session != Session::Open || self.remote == Remote::Protected
    }

    pub(super) fn paused(self) -> bool {
        self.active() || self.choices.pause != Pause::Off
    }

    fn hidden(self) -> bool {
        self.active() || self.choices.hidden
    }

    fn remaining(&mut self, now: SystemTime) -> Duration {
        let Pause::Until(end) = self.choices.pause else {
            return Duration::ZERO;
        };
        let remaining = end.duration_since(now).unwrap_or_default();
        if remaining.is_zero() {
            self.choices.pause = Pause::Off;
        }
        remaining
    }

    fn snapshot(self, remaining: Duration) -> ClipboardPrivacyState {
        let minutes = remaining
            .as_nanos()
            .div_ceil(Duration::from_mins(1).as_nanos());
        ClipboardPrivacyState {
            active: self.active(),
            paused: self.paused(),
            hidden: self.hidden(),
            minutes: i32::try_from(minutes).unwrap_or(i32::MAX),
            remote: self.remote == Remote::Protected
                && !self.choices.mode
                && self.session == Session::Open,
        }
    }

    fn action(&mut self, action: Action, now: SystemTime) {
        if self.session != Session::Open {
            return;
        }
        match action {
            Action::Toggle => {
                self.choices.mode = !self.active();
                if self.remote == Remote::Protected {
                    self.remote = Remote::Dismissed;
                }
            }
            _ if self.active() => (),
            Action::PauseTimed => self.choices.pause = Pause::Until(now + Duration::from_mins(15)),
            Action::PauseManual => self.choices.pause = Pause::Manual,
            Action::Resume => self.choices.pause = Pause::Off,
            Action::TogglePreviews => self.choices.hidden = !self.choices.hidden,
            Action::Clear | Action::Settings => (),
        }
    }

    fn session_changed(&mut self, locked: bool, remote: bool, protect_remote: bool) {
        self.session = if locked {
            Session::Locked
        } else {
            Session::Open
        };
        self.remote = if !remote {
            Remote::Local
        } else if !protect_remote {
            Remote::Disabled
        } else if self.remote == Remote::Dismissed {
            Remote::Dismissed
        } else {
            Remote::Protected
        };
    }
}

impl Panel {
    pub(super) fn locked(&self) -> bool {
        self.privacy.get().session == Session::Locked
    }

    pub(super) fn hidden(&self) -> bool {
        self.privacy.get().hidden()
    }

    fn publish(self: &Rc<Self>) {
        let Some(main) = self.windows.main.upgrade() else {
            return;
        };
        let mut state = self.privacy.get();
        let remaining = state.remaining(SystemTime::now());
        self.privacy.set(state);
        self.schedule_countdown(remaining);
        let privacy = state.snapshot(remaining);
        let previous = main.get_privacy();
        let refresh = privacy.hidden != previous.hidden;
        self.history.set_paused(privacy.paused);
        if privacy.paused || privacy.hidden {
            self.clear_notice();
        }
        if refresh && privacy.hidden {
            // Revealing previews later must not revive an old application target.
            self.target.take();
            if let Some(ui) = self.windows.clipboard.upgrade() {
                ui.set_can_paste(false);
            }
            self.opening.set(false);
            if self.workspace_copy.cancel() {
                main.set_busy(false);
            }
            if self.request.cancel()
                && let Some(ui) = self.windows.clipboard.upgrade()
            {
                ui.set_busy(false);
            }
        }
        if previous.paused && !privacy.paused {
            self.watcher.refresh();
        }
        main.set_privacy(privacy.clone());
        if refresh {
            main.invoke_reset_clipboard_view();
        }
        if let Some(ui) = self.windows.clipboard.upgrade() {
            ui.set_privacy(privacy.clone());
            if refresh {
                ui.set_query("".into());
                ui.set_expanded(false);
                ui.set_items(slint::ModelRc::default());
            }
        }
        if let Some(launcher) = self.windows.launcher.upgrade() {
            let mode_changed = previous.active != privacy.active;
            launcher.set_privacy(privacy);
            if refresh && matches!(Query::parse(&launcher.get_query()), Query::Clipboard(_)) {
                if self.hidden() {
                    launcher.invoke_cancel_search();
                }
                launcher.set_action_mode(false);
                launcher.set_query(";".into());
                launcher.invoke_query_edited(";".into());
            } else if mode_changed && launcher.window().is_visible() {
                launcher.invoke_refresh_clipboard_results();
            }
        }
        if refresh {
            self.refresh_lists();
        }
    }

    fn session_changed(self: &Rc<Self>, locked: bool, remote: bool) {
        let Some(main) = self.windows.main.upgrade() else {
            return;
        };
        let mut state = self.privacy.get();
        state.session_changed(locked, remote, main.get_clipboard_protect_remote());
        self.privacy.set(state);
        self.publish();
        if locked {
            self.close();
            if let Some(launcher) = self.windows.launcher.upgrade()
                && matches!(Query::parse(&launcher.get_query()), Query::Clipboard(_))
            {
                launcher.invoke_dismiss();
            }
            if main.get_clipboard_visible() && !main.get_modal_visible() {
                main.invoke_dismiss();
            }
        }
    }

    fn privacy_action(self: &Rc<Self>, action: Action) -> bool {
        let Some(main) = self.windows.main.upgrade() else {
            return false;
        };
        let previous = self.privacy.get();
        if previous.session != Session::Open {
            return false;
        }
        if matches!(action, Action::Clear | Action::Settings) {
            if self.blocked() || main.get_modal_visible() {
                return false;
            }
            self.close();
            if let Some(launcher) = self.windows.launcher.upgrade()
                && launcher.window().is_visible()
            {
                launcher.invoke_dismiss();
            }
            if !main.window().is_visible() {
                // Do not expose the last workspace behind a cleanup prompt.
                main.invoke_open_clipboard_preferences(false);
                runtime::show_main(&main);
            }
            main.invoke_open_clipboard_preferences(action == Action::Clear);
            return true;
        }
        let mut state = previous;
        state.action(action, SystemTime::now());
        let mut failed = false;
        if state.choices != previous.choices {
            // Stop recording before waiting on disk. Resume only after the
            // requested change has been committed.
            if state.paused() {
                self.history.set_paused(true);
            }
            let mut prefs = self.preferences.lock_recover();
            if prefs.save_clipboard_privacy(state.choices).is_err() {
                state.choices = prefs.clipboard_privacy();
                state.remote = previous.remote;
                failed = true;
            }
        }
        if let Some(ui) = self.windows.clipboard.upgrade() {
            ui.set_error_message("".into());
        }
        self.privacy.set(state);
        self.publish();
        if failed {
            let message = main.global::<I18n>().invoke_setting_save_failed();
            main.invoke_present_status(message.clone(), true);
            if let Some(ui) = self.windows.clipboard.upgrade()
                && ui.window().is_visible()
            {
                ui.set_error_message(message.clone());
            }
            if let Some(launcher) = self.windows.launcher.upgrade()
                && launcher.window().is_visible()
            {
                launcher.invoke_present_status(message, true);
            }
        }
        !failed
    }

    fn schedule_countdown(self: &Rc<Self>, remaining: Duration) {
        if remaining.is_zero() {
            self.countdown.stop();
            return;
        }
        // Align the next tick to the original deadline, including after restart.
        let minutes = remaining.saturating_sub(Duration::from_nanos(1)).as_secs() / 60;
        let delay = remaining
            .saturating_sub(Duration::from_mins(minutes))
            .max(Duration::from_millis(1));
        let weak = Rc::downgrade(self);
        self.countdown.start(TimerMode::SingleShot, delay, move || {
            if let Some(panel) = weak.upgrade() {
                panel.publish();
            }
        });
    }
}

pub(super) fn wire(main: &MainWindow, panel: &Rc<Panel>) {
    let actions = Rc::clone(panel);
    main.on_privacy_action(move |id| actions.privacy_action(id));
    let actions = Rc::clone(panel);
    let action = move |id| {
        actions.privacy_action(id);
    };
    if let Some(ui) = panel.windows.clipboard.upgrade() {
        ui.on_privacy_action(action.clone());
    }
    if let Some(launcher) = panel.windows.launcher.upgrade() {
        launcher.on_privacy_action(action);
    }
    let actions = Rc::clone(panel);
    main.on_clipboard_session_changed(move |locked, remote| {
        actions.session_changed(locked, remote);
    });
    let actions = Rc::clone(panel);
    main.on_clipboard_policy_applied(move || {
        let state = actions.privacy.get();
        if state.session != Session::Checking {
            actions.session_changed(actions.locked(), state.remote != Remote::Local);
        }
        actions.watcher.refresh();
    });
    panel.publish();
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn monitor(main: &MainWindow) -> Option<crate::platform::SessionMonitor> {
    if cfg!(test) {
        return None;
    }
    let weak = main.as_weak();
    crate::platform::SessionMonitor::start(move |locked, remote| {
        let _ = weak.upgrade_in_event_loop(move |main| {
            main.invoke_clipboard_session_changed(locked, remote);
        });
    })
    .inspect_err(|error| crate::diagnostics::warn("desktop session monitor", &error.to_string()))
    .ok()
}

pub(super) fn initial(checking: bool, preferences: &Preferences) -> Cell<Privacy> {
    let mut state = Privacy {
        choices: preferences.clipboard_privacy(),
        session: if checking {
            Session::Checking
        } else {
            Session::Open
        },
        ..Default::default()
    };
    state.remaining(SystemTime::now());
    Cell::new(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_preserves_overlapping_pause_and_hidden_state() {
        let mut state = Privacy::default();
        let now = SystemTime::UNIX_EPOCH;
        for action in [Action::PauseTimed, Action::TogglePreviews, Action::Toggle] {
            state.action(action, now);
        }
        assert!(state.active());
        let remaining = state.remaining(now + Duration::from_secs(59));
        assert_eq!(state.snapshot(remaining).minutes, 15);
        let remaining = state.remaining(now + Duration::from_mins(1));
        assert_eq!(state.snapshot(remaining).minutes, 14);
        let end = now + Duration::from_mins(15);
        assert_eq!(state.remaining(end), Duration::ZERO);
        assert!(state.paused());
        state.action(Action::Toggle, end);
        assert!(!state.paused() && state.hidden());
        for action in [Action::PauseManual, Action::Toggle, Action::Toggle] {
            state.action(action, end);
        }
        assert_eq!(state.choices.pause, Pause::Manual);
    }

    #[test]
    fn lock_cannot_be_overridden_and_remote_exit_survives_unlock() {
        let now = SystemTime::now();
        let mut state = Privacy::default();
        state.session_changed(true, false, true);
        state.action(Action::Toggle, now);
        assert!(state.active());
        state.session_changed(false, false, true);
        assert!(!state.active());
        state.session_changed(false, true, true);
        assert!(state.snapshot(Duration::ZERO).remote);
        state.action(Action::Toggle, now);
        state.session_changed(true, true, true);
        assert!(state.active());
        state.session_changed(false, true, true);
        assert!(!state.active());
        state.session_changed(false, false, true);
        state.session_changed(false, true, true);
        assert!(state.active());
        assert_eq!(state.choices, ClipboardPrivacy::default());
        state.session_changed(false, true, false);
        assert!(!state.active());
        state.action(Action::Toggle, now);
        state.session_changed(false, true, true);
        assert!(!state.snapshot(Duration::ZERO).remote);
        state.session_changed(false, false, true);
        assert!(state.active());
    }

    #[test]
    fn startup_applies_saved_choices_before_the_first_observation() {
        let dir = tempfile::tempdir().unwrap();
        let mut prefs = Preferences::test_defaults(dir.path().join("local.json"));
        let mut choices = ClipboardPrivacy {
            mode: false,
            hidden: true,
            pause: Pause::Until(SystemTime::UNIX_EPOCH),
        };
        prefs.save_clipboard_privacy(choices).unwrap();
        let open = initial(false, &prefs).get();
        assert!(open.hidden() && !open.paused());
        let mut checking = initial(true, &prefs).get();
        checking.action(Action::Toggle, SystemTime::now());
        assert!(checking.active() && !checking.choices.mode);
        choices.pause = Pause::Manual;
        prefs.save_clipboard_privacy(choices).unwrap();
        let open = initial(false, &prefs).get();
        assert!(open.hidden() && open.paused() && !open.active());
    }
}
