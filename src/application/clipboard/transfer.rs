//! Copying and delivering a paste have different outcomes. A paste is never retried.
use std::{cell::Cell, rc::Rc, sync::Arc};

use slint::ComponentHandle;

use super::{Panel, composer, temporary};
use crate::{
    application::set_main_status,
    platform::paste::{self, PasteOutcome, PasteTarget},
    process::CancellationToken,
    providers::clipboard::{ClipboardHistory, Transformation},
    ui::{
        ClipboardComposer, ClipboardTextTools, ClipboardTimer, I18n, LauncherWindow, PasteLimit,
        runtime,
    },
    worker,
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::application) enum Transfer {
    Copy,
    Paste,
    Temporary,
}

// A text range and a combined selection share the ordinary copy lifecycle.
// Only a complete history item can ever request a paste.
#[derive(Clone)]
pub(super) enum Selection {
    Item(u64),
    Excerpt(u64, i32, i32),
    Transformed(u64, Transformation),
    Joined(Vec<u64>, &'static str),
}

#[derive(Clone, Copy)]
pub(super) enum Surface {
    Workspace,
    Palette,
}

/// Inspect the complete payload, not the collapsed row title. A copy always
/// preserves every character. Only the optional automatic paste is restricted.
pub(super) fn paste_limit(text: &str, multiline: bool) -> PasteLimit {
    if crate::providers::clipboard::has_hidden_controls(text) {
        PasteLimit::Controls
    } else if !multiline && crate::providers::clipboard::has_line_break(text) {
        PasteLimit::Multiline
    } else {
        PasteLimit::None
    }
}

impl Surface {
    pub(super) fn copy(self, panel: &Rc<Panel>, selection: Selection, timed: bool) {
        let mode = if timed {
            Transfer::Temporary
        } else {
            Transfer::Copy
        };
        self.submit(panel, selection, mode);
    }

    pub(super) fn submit(self, panel: &Rc<Panel>, selection: Selection, mode: Transfer) {
        if panel.hidden() || panel.blocked() || !panel.history.is_enabled() {
            return;
        }
        let pending = match self {
            Self::Workspace => {
                let Some(main) = panel.windows.main.upgrade() else {
                    return;
                };
                if main.get_busy() || !main.get_clipboard_visible() {
                    return;
                }
                main.set_busy(true);
                &panel.workspace_copy
            }
            Self::Palette => {
                let Some(ui) = panel.windows.clipboard.upgrade() else {
                    return;
                };
                if ui.get_busy() || !ui.window().is_visible() {
                    return;
                }
                ui.set_busy(true);
                &panel.request
            }
        };
        // Keep only the IDs and offsets needed to route the completion. The
        // payload is resolved once, by the worker, never in the view.
        let owner = Rc::clone(panel);
        pending.restore(&panel.history, selection.clone(), mode, move |result| {
            self.complete(&owner, &selection, mode, result);
        });
    }

    fn complete(
        self,
        panel: &Rc<Panel>,
        selection: &Selection,
        mode: Transfer,
        result: anyhow::Result<Option<Arc<str>>>,
    ) {
        let (Some(main), Some(ui)) = (
            panel.windows.main.upgrade(),
            panel.windows.clipboard.upgrade(),
        ) else {
            return;
        };
        let (editor, tools) = match self {
            Self::Workspace => {
                main.set_busy(false);
                (
                    main.global::<ClipboardComposer>(),
                    main.global::<ClipboardTextTools>(),
                )
            }
            Self::Palette => {
                ui.set_busy(false);
                (
                    ui.global::<ClipboardComposer>(),
                    ui.global::<ClipboardTextTools>(),
                )
            }
        };
        if panel.hidden() {
            return;
        }
        let messages = main.global::<I18n>();
        let content = match result {
            Ok(content) => content,
            Err(error) => {
                match selection {
                    Selection::Joined(..) => composer::copy_failed(&editor, &panel.history, &error),
                    Selection::Excerpt(..) | Selection::Transformed(..) => tools.set_failed(true),
                    Selection::Item(_) => {
                        crate::diagnostics::error(
                            "clipboard history restore",
                            &format!("{error:#}"),
                        );
                        let text = messages.invoke_result_copy_failed();
                        match self {
                            Self::Workspace => set_main_status(&main, text, true),
                            Self::Palette => ui.set_error_message(text),
                        }
                    }
                }
                panel.refresh_lists();
                return;
            }
        };
        main.global::<ClipboardTimer>().invoke_refresh();
        match self {
            Self::Workspace => {
                match selection {
                    Selection::Joined(..) => editor.invoke_cancel(),
                    Selection::Excerpt(..) | Selection::Transformed(..) => tools.set_failed(false),
                    Selection::Item(_) => (),
                }
                set_main_status(&main, messages.invoke_result_copied(), false);
            }
            Self::Palette => {
                let target = panel.target.take();
                panel.close();
                if mode == Transfer::Paste
                    && let (Some(text), Some(target)) = (content, target)
                {
                    if paste_limit(&text, target.allows_multiline()) == PasteLimit::None {
                        panel.paste_once(target, text);
                    } else {
                        panel.report_transfer(Feedback::Paste(PasteOutcome::CopyOnly));
                    }
                }
            }
        }
    }
}

impl Selection {
    fn write(
        &self,
        history: &ClipboardHistory,
        mode: Transfer,
    ) -> anyhow::Result<Option<Arc<str>>> {
        let delay = (mode == Transfer::Temporary).then_some(temporary::LIFETIME);
        match self {
            Self::Item(id) => {
                return match delay {
                    Some(after) => history.restore_with_timeout(*id, after),
                    None => history.restore(*id),
                };
            }
            Self::Transformed(id, method) => history.copy_transformed(*id, *method, delay)?,
            Self::Excerpt(id, start, end) => history.copy_excerpt(*id, *start, *end, delay)?,
            Self::Joined(ids, delimiter) => history.copy_joined(ids, delimiter, delay)?,
        }
        Ok(None)
    }
}

#[derive(Clone, Copy)]
pub(super) enum Feedback {
    Paste(PasteOutcome),
    ClearUnconfirmed,
}

// One request per window. Closing or masking it invalidates late results
// even if the same item is selected again in a newly opened window.
#[derive(Clone, Default)]
pub(in crate::application) struct PendingTransfer(Rc<Cell<Option<CancellationToken>>>);

impl PendingTransfer {
    pub(super) fn begin(&self) -> CancellationToken {
        self.cancel();
        let token = CancellationToken::new();
        self.0.set(Some(token.clone()));
        token
    }

    pub(in crate::application) fn cancel(&self) -> bool {
        let Some(token) = self.0.take() else {
            return false;
        };
        token.cancel();
        true
    }

    pub(super) fn finish(&self, token: &CancellationToken) -> bool {
        !token.is_cancelled() && self.cancel()
    }

    fn restore(
        &self,
        history: &Arc<ClipboardHistory>,
        selection: Selection,
        mode: Transfer,
        then: impl FnOnce(anyhow::Result<Option<Arc<str>>>) + 'static,
    ) {
        let history = Arc::clone(history);
        let request = self.clone();
        let token = self.begin();
        let pending = token.clone();
        worker::run(
            "oksyd-clipboard-restore",
            move || {
                anyhow::ensure!(!pending.is_cancelled(), "clipboard request cancelled");
                selection.write(&history, mode)
            },
            move |result| {
                if request.finish(&token) {
                    then(result);
                }
            },
        );
    }

    pub(in crate::application) fn copy_from_launcher(
        &self,
        weak: &slint::Weak<LauncherWindow>,
        history: &Arc<ClipboardHistory>,
        id: u64,
        mode: Transfer,
    ) {
        let Some(ui) = weak.upgrade() else { return };
        if !ui.window().is_visible() || ui.get_busy() || ui.get_privacy().hidden {
            return;
        }
        let weak = weak.clone();
        ui.set_busy(true);
        self.restore(history, Selection::Item(id), mode, move |result| {
            let Some(ui) = weak.upgrade() else { return };
            ui.set_busy(false);
            if !ui.window().is_visible() || ui.get_privacy().hidden {
                return;
            }
            if result.is_ok() {
                ui.global::<ClipboardTimer>().invoke_refresh();
                runtime::hide_launcher(&ui);
            } else {
                ui.invoke_present_status(ui.global::<I18n>().invoke_result_copy_failed(), true);
                ui.invoke_refresh_clipboard_results();
            }
        });
    }
}

impl Panel {
    fn paste_once(self: &Rc<Self>, target: PasteTarget, text: Arc<str>) {
        let panel = Rc::downgrade(self);
        let token = self.request.begin();
        let pending = token.clone();
        worker::run(
            "oksyd-clipboard-paste",
            move || Ok(target.paste(&text, &pending)),
            move |result| {
                let Some(panel) = panel.upgrade() else { return };
                if panel.request.finish(&token) {
                    panel.report_transfer(Feedback::Paste(
                        result.unwrap_or(PasteOutcome::Unconfirmed),
                    ));
                }
            },
        );
    }

    pub(super) fn report_transfer(&self, outcome: Feedback) {
        if self.hidden() || !self.history.is_enabled() {
            return;
        }
        let Some(main) = self.windows.main.upgrade() else {
            return;
        };
        let messages = main.global::<I18n>();
        let text = match outcome {
            Feedback::Paste(PasteOutcome::Pasted) => return,
            Feedback::Paste(PasteOutcome::CopyOnly) => messages.invoke_paste_copy_only(),
            Feedback::Paste(PasteOutcome::ClipboardChanged) => {
                messages.invoke_paste_clipboard_changed()
            }
            Feedback::Paste(PasteOutcome::Unconfirmed) => messages.invoke_paste_unconfirmed(),
            Feedback::ClearUnconfirmed => messages.invoke_clear_unconfirmed(),
        };
        // The target now owns focus. Never reopen the palette or include its data.
        if let Some(ui) = self.windows.clipboard.upgrade()
            && ui.window().is_visible()
        {
            ui.set_error_message(text);
        } else if let Some(ui) = self.windows.launcher.upgrade()
            && ui.window().is_visible()
        {
            ui.invoke_present_status(text, true);
        } else if main.window().is_visible() && !main.window().is_minimized() {
            set_main_status(&main, text, true);
        } else {
            let message = text.to_string();
            worker::run(
                "oksyd-clipboard-feedback",
                move || {
                    paste::notify_fallback(&message);
                    Ok(())
                },
                drop,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_paste_multiline_text_into_known_multiline_controls() {
        use super::{PasteLimit, paste_limit};
        for separator in ["\n", "\r", "\r\n", "\u{85}", "\u{2028}", "\u{2029}"] {
            let note = format!("{}{separator}", "中文".repeat(110));
            assert_eq!(paste_limit(&note, false), PasteLimit::Multiline);
            assert_eq!(paste_limit(&note, true), PasteLimit::None);
        }
        for value in [
            "A\tB",
            "a\n\u{1b}",
            "a\u{202e}b",
            "\u{2066}x",
            "\u{feff}z",
            "a\u{200b}",
        ] {
            assert_eq!(paste_limit(value, true), PasteLimit::Controls);
            assert_eq!(paste_limit(value, false), PasteLimit::Controls);
        }
        for value in ["中文 👩‍💻", "می‌روم", "עברית", "Hello world"] {
            assert_eq!(paste_limit(value, false), PasteLimit::None);
        }
    }

    #[test]
    fn dismissed_copy_cannot_finish_a_new_request() {
        let copies = super::PendingTransfer::default();
        assert!(!copies.cancel());
        let old = copies.begin();
        assert!(copies.cancel());
        assert!(old.is_cancelled());
        let reopened = copies.clone();
        let current = reopened.begin();
        assert!(!copies.finish(&old));
        assert!(!current.is_cancelled());
        assert!(reopened.finish(&current));
        assert!(!copies.cancel());
    }
}
