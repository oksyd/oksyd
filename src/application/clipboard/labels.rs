//! A name editor addresses the original selection even while the list refreshes.
use std::rc::Rc;

use slint::ComponentHandle;

use super::{ClipboardWindow, MainWindow, Panel};
use crate::{
    providers::clipboard::{LabelError, MAX_LABEL_CHARS},
    ui::{ClipboardName, ClipboardNames, NameStatus},
};

pub(super) fn wire(main: &MainWindow, ui: &ClipboardWindow, panel: &Rc<Panel>) {
    let launcher = panel.windows.launcher.upgrade();
    for names in [
        Some(main.global::<ClipboardNames>()),
        Some(ui.global::<ClipboardNames>()),
        launcher
            .as_ref()
            .map(ComponentHandle::global::<ClipboardNames>),
    ]
    .into_iter()
    .flatten()
    {
        names.set_limit(i32::from(MAX_LABEL_CHARS));
        names.on_length(|text| i32::try_from(text.trim().chars().count()).unwrap_or(i32::MAX));
        let actions = Rc::clone(panel);
        names.on_load(move |id| {
            if !actions.hidden()
                && actions.history.is_enabled()
                && let Ok(key) = id.parse()
                && let Some((label, version)) = actions.history.label(key)
            {
                return ClipboardName {
                    id,
                    label: label.into(),
                    version: version.to_string().into(),
                };
            }
            ClipboardName::default()
        });
        let actions = Rc::clone(panel);
        names.on_save(move |item, text| {
            if actions.hidden() || !actions.history.is_enabled() {
                return NameStatus::Missing;
            }
            let (Ok(id), Ok(version)) = (item.id.parse(), item.version.parse()) else {
                return NameStatus::Missing;
            };
            let status = match actions.history.rename(id, version, &text) {
                Ok(()) => NameStatus::Saved,
                Err(LabelError::Changed) => NameStatus::Changed,
                Err(LabelError::Missing) => NameStatus::Missing,
                Err(LabelError::Protected) => return NameStatus::Protected,
                Err(LabelError::Invalid) => return NameStatus::Invalid,
                Err(LabelError::TooLong) => return NameStatus::TooLong,
            };
            actions.refresh_visible();
            status
        });
    }
}
