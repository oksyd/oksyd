//! An unpin can trigger the retention policy or remove a persisted copy.
//! The originating window owns the confirmation, keyed by stable IDs only.
use std::rc::Rc;

use slint::ComponentHandle;

use super::{ClipboardWindow, MainWindow, Panel};
use crate::{
    providers::clipboard::UnpinRisk,
    ui::{ClipboardPins, UnpinEffect, UnpinRequest},
};

pub(super) fn wire(main: &MainWindow, ui: &ClipboardWindow, panel: &Rc<Panel>) {
    let actions = Rc::clone(panel);
    let change = move |request: UnpinRequest| {
        if actions.hidden() || !actions.history.is_enabled() {
            return UnpinRequest::default();
        }
        let Ok(id) = request.id.parse() else {
            return UnpinRequest::default();
        };
        let consent = match request.effect {
            UnpinEffect::None => None,
            UnpinEffect::RemoveSelf => Some(UnpinRisk::RemoveSelf),
            UnpinEffect::RemoveOther | UnpinEffect::RemoveOtherAndSaved => {
                let Ok(other) = request.displaced_id.parse() else {
                    return UnpinRequest::default();
                };
                Some(UnpinRisk::Displace {
                    id: other,
                    delete_copy: request.effect == UnpinEffect::RemoveOtherAndSaved,
                })
            }
            UnpinEffect::RemoveSaved => Some(UnpinRisk::RemoveSaved),
        };
        match actions.history.try_toggle_pin(id, consent) {
            Ok(_) => {
                actions.refresh_visible();
                UnpinRequest::default()
            }
            Err(risk) => {
                let mut pending = UnpinRequest {
                    id: request.id,
                    ..Default::default()
                };
                pending.effect = match risk {
                    UnpinRisk::RemoveSelf => UnpinEffect::RemoveSelf,
                    UnpinRisk::Displace {
                        id: other,
                        delete_copy,
                    } => {
                        pending.displaced_id = other.to_string().into();
                        if delete_copy {
                            UnpinEffect::RemoveOtherAndSaved
                        } else {
                            UnpinEffect::RemoveOther
                        }
                    }
                    UnpinRisk::RemoveSaved => UnpinEffect::RemoveSaved,
                };
                pending
            }
        }
    };
    main.global::<ClipboardPins>().on_change(change.clone());
    ui.global::<ClipboardPins>().on_change(change.clone());
    if let Some(launcher) = panel.windows.launcher.upgrade() {
        launcher.global::<ClipboardPins>().on_change(change);
    }
}
