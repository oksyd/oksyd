//! Both previews derive their results from immutable IDs. Copy requests
//! carry only an ID and a source range or a transformation.
use std::rc::Rc;

use slint::ComponentHandle;

use super::{
    ClipboardWindow, MainWindow, Panel,
    transfer::{Selection, Surface},
};
use crate::{
    providers::clipboard::{
        ClipboardHistory, ExcerptStatus, PassageUnit, TransformPreview, Transformation,
    },
    ui::{ClipboardTextTools, PassageResult, PasteLimit, TransformMethod, TransformResult},
};

pub(super) fn wire(main: &MainWindow, ui: &ClipboardWindow, panel: &Rc<Panel>) {
    let actions = Rc::clone(panel);
    ui.on_paste_limit(move |id| {
        if actions.hidden() || !actions.history.is_enabled() {
            return PasteLimit::Unavailable;
        }
        let target = actions.target.borrow();
        let Some(target) = target.as_ref() else {
            return PasteLimit::Unavailable;
        };
        id.parse()
            .ok()
            .and_then(|id| actions.history.text(id))
            .map_or(PasteLimit::Unavailable, |text| {
                super::transfer::paste_limit(&text, target.allows_multiline())
            })
    });
    for (surface, tools) in [
        (Surface::Workspace, main.global::<ClipboardTextTools>()),
        (Surface::Palette, ui.global::<ClipboardTextTools>()),
    ] {
        let actions = Rc::clone(panel);
        tools.on_locate(move |id, query, exact, unit, step, anchor| {
            if actions.hidden() || !actions.history.is_enabled() {
                return PassageResult::default();
            }
            id.parse()
                .ok()
                .and_then(|id| locate(&actions.history, id, &query, exact, unit, step, anchor))
                .unwrap_or_default()
        });
        let actions = Rc::clone(panel);
        tools.on_transform(move |id, method| {
            if actions.hidden() || !actions.history.is_enabled() {
                return TransformResult::default();
            }
            let preview = id
                .parse()
                .ok()
                .and_then(|id| actions.history.transform_preview(id, method.into()));
            match preview {
                Some(TransformPreview::Ready(text)) => TransformResult {
                    characters: super::metadata::text_counts(&text).0,
                    text: text.into(),
                    ..Default::default()
                },
                Some(TransformPreview::Protected) => TransformResult {
                    sensitive: true,
                    ..Default::default()
                },
                _ => TransformResult::default(),
            }
        });
        let actions = Rc::clone(panel);
        tools.on_copy_transform(move |id, method, timed| {
            if let Ok(id) = id.parse() {
                surface.copy(&actions, Selection::Transformed(id, method.into()), timed);
            }
        });
        let actions = Rc::clone(panel);
        tools.on_copy(move |id, start, end, timed| {
            if let Ok(id) = id.parse() {
                surface.copy(&actions, Selection::Excerpt(id, start, end), timed);
            }
        });
    }
}

impl From<TransformMethod> for Transformation {
    fn from(method: TransformMethod) -> Self {
        match method {
            TransformMethod::Trim => Self::Trim,
            TransformMethod::SingleLine => Self::SingleLine,
            TransformMethod::Dedent => Self::Dedent,
            TransformMethod::CleanLink => Self::CleanLink,
        }
    }
}

fn locate(
    history: &ClipboardHistory,
    id: u64,
    query: &str,
    exact: bool,
    unit: i32,
    step: i32,
    anchor: i32,
) -> Option<PassageResult> {
    let unit = match unit {
        0 => PassageUnit::Match,
        1 => PassageUnit::Line,
        2 => PassageUnit::Paragraph,
        _ => return None,
    };
    let hit = history.passage(id, query, exact, unit, step, anchor)?;
    Some(PassageResult {
        start: hit.start,
        end: hit.end,
        index: hit.index,
        count: hit.count,
        characters: hit.characters,
        line: hit.line,
        ready: hit.status == ExcerptStatus::Ready,
        sensitive: hit.status == ExcerptStatus::Protected,
    })
}
