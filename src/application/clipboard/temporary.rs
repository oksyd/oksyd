//! One countdown for the system selection. The desktop worker owns the
//! deadline and the comparison. The UI never needs the copied value.
use std::{cell::Cell, rc::Rc, time::Duration};

use slint::{ComponentHandle, TimerMode};

use super::{
    ClipboardWindow, MainWindow, Panel,
    transfer::{Selection, Surface},
};
use crate::{providers::clipboard::TemporaryCopy, ui::ClipboardTimer};

pub(super) const LIFETIME: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(super) struct Countdown {
    displayed: Cell<Option<TemporaryCopy>>,
    timer: slint::Timer,
}

pub(super) fn wire(main: &MainWindow, ui: &ClipboardWindow, panel: &Rc<Panel>) {
    for (surface, timer) in [
        (Surface::Workspace, main.global::<ClipboardTimer>()),
        (Surface::Palette, ui.global::<ClipboardTimer>()),
    ] {
        let actions = Rc::clone(panel);
        timer.on_copy(move |id| {
            if let Ok(id) = id.parse() {
                surface.copy(&actions, Selection::Item(id), true);
            }
        });
    }
    let launcher = panel.windows.launcher.upgrade();
    let timers = [
        Some(main.global::<ClipboardTimer>()),
        Some(ui.global::<ClipboardTimer>()),
        launcher
            .as_ref()
            .map(ComponentHandle::global::<ClipboardTimer>),
    ];
    for timer in timers.into_iter().flatten() {
        timer.set_seconds(i32::try_from(LIFETIME.as_secs()).unwrap_or(i32::MAX));
        let actions = Rc::clone(panel);
        timer.on_refresh(move || actions.update_temporary());
        let actions = Rc::clone(panel);
        timer.on_cancel(move || actions.finish_temporary(false));
        let actions = Rc::clone(panel);
        timer.on_clear_now(move || actions.finish_temporary(true));
    }
}

impl Panel {
    fn finish_temporary(self: &Rc<Self>, clear: bool) {
        if self.hidden() {
            return;
        }
        let Some(displayed) = self.temporary_timer.displayed.take() else {
            return;
        };
        if clear {
            if self.history.clear_temporary_now(&displayed) {
                self.watcher.refresh();
            }
        } else {
            self.history.cancel_temporary(&displayed);
        }
        self.update_temporary();
    }

    fn update_temporary(self: &Rc<Self>) {
        let displayed = self.history.temporary_copy();
        let remaining = displayed.as_ref().map_or(0, |copy| {
            i32::try_from(copy.remaining.as_millis().div_ceil(1000))
                .unwrap_or(i32::MAX)
                .max(1)
        });
        self.temporary_timer.displayed.set(displayed);
        if let Some(main) = self.windows.main.upgrade() {
            main.global::<ClipboardTimer>().set_remaining(remaining);
        }
        if let Some(ui) = self.windows.clipboard.upgrade() {
            ui.global::<ClipboardTimer>().set_remaining(remaining);
        }
        if let Some(launcher) = self.windows.launcher.upgrade() {
            launcher.global::<ClipboardTimer>().set_remaining(remaining);
        }
        let timer = &self.temporary_timer.timer;
        if remaining == 0 {
            timer.stop();
        } else if !timer.running() {
            let weak = Rc::downgrade(self);
            timer.start(TimerMode::Repeated, Duration::from_secs(1), move || {
                if let Some(panel) = weak.upgrade() {
                    panel.update_temporary();
                }
            });
        }
    }
}
