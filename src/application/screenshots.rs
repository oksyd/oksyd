use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

use anyhow::Context;
use slint::{ComponentHandle, SharedString};

use crate::{
    platform::file_dialog::{FileDialogKind, FileDialogOptions, choose_file},
    providers::clipboard::ClipboardImageData,
    screenshots::{
        AnnotationStyle, AnnotationTool, CaptureFailure, CaptureFailureKind, CaptureParent,
        CaptureTarget, OcrCancellationToken, PreparedCapture, SaveDialogLabels, ScreenshotDocument,
        ScreenshotEditorDocument, Selection,
    },
    ui::{
        AnnotationDraftPreview, AnnotationSelection, I18n, OksydTheme, ScreenshotEditorWindow,
        runtime,
    },
    worker::{self, RecoverLock},
};

use super::{UiHandles, set_launcher_status, set_main_status};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct SessionId(u64);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum OperationKind {
    Edit,
    Copy,
    Save,
    Ocr,
    Qr,
    AnalysisCommit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct OperationTicket {
    session_id: SessionId,
    operation_id: u64,
    kind: OperationKind,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum LifecyclePhase {
    Authorizing,
    CapturePending,
    Editing,
    Busy {
        operation_id: u64,
        kind: OperationKind,
    },
}

struct ActiveSession<Document> {
    id: SessionId,
    phase: LifecyclePhase,
    document: Option<Document>,
    restore_main: bool,
    origin_hidden: bool,
    view_epoch: u64,
}

struct SessionState<Document> {
    generation: u64,
    operation_sequence: u64,
    active: Option<ActiveSession<Document>>,
}

impl<Document> Default for SessionState<Document> {
    fn default() -> Self {
        Self {
            generation: 0,
            operation_sequence: 0,
            active: None,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FinishedSession {
    restore_main: bool,
    origin_hidden: bool,
}

impl<Document> SessionState<Document> {
    fn begin_capture(
        &mut self,
        restore_main: bool,
        initial_phase: LifecyclePhase,
    ) -> Option<SessionId> {
        if self.active.is_some()
            || !matches!(
                initial_phase,
                LifecyclePhase::Authorizing | LifecyclePhase::CapturePending
            )
        {
            return None;
        }
        self.generation = self.generation.checked_add(1)?;
        let id = SessionId(self.generation);
        self.active = Some(ActiveSession {
            id,
            phase: initial_phase,
            document: None,
            restore_main,
            origin_hidden: false,
            view_epoch: 0,
        });
        Some(id)
    }

    fn is_in_phase(&self, id: SessionId, phase: LifecyclePhase) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| active.id == id && active.phase == phase)
    }

    fn mark_capture_pending(&mut self, id: SessionId) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        if active.id != id || active.phase != LifecyclePhase::Authorizing {
            return false;
        }
        active.phase = LifecyclePhase::CapturePending;
        true
    }

    fn mark_origin_hidden(&mut self, id: SessionId) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        if active.id != id || active.phase != LifecyclePhase::CapturePending {
            return false;
        }
        active.origin_hidden = true;
        true
    }

    fn open_editor(&mut self, id: SessionId, document: Document) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        if active.id != id || active.phase != LifecyclePhase::CapturePending {
            return false;
        }
        active.document = Some(document);
        active.phase = LifecyclePhase::Editing;
        true
    }

    fn editing_document(&self) -> Option<&Document> {
        let active = self.active.as_ref()?;
        (active.phase == LifecyclePhase::Editing)
            .then_some(active.document.as_ref())
            .flatten()
    }

    fn editing_document_mut(&mut self) -> Option<&mut Document> {
        let active = self.active.as_mut()?;
        (active.phase == LifecyclePhase::Editing)
            .then_some(active.document.as_mut())
            .flatten()
    }

    fn touch_editor(&mut self) {
        let Some(next_epoch) = self.operation_sequence.checked_add(1) else {
            return;
        };
        let Some(active) = self.active.as_mut() else {
            return;
        };
        if active.phase != LifecyclePhase::Editing {
            return;
        }
        self.operation_sequence = next_epoch;
        active.view_epoch = next_epoch;
    }

    fn preview_is_current(&self, id: SessionId, view_epoch: u64) -> bool {
        self.active.as_ref().is_some_and(|active| {
            active.id == id
                && active.phase == LifecyclePhase::Editing
                && active.view_epoch == view_epoch
        })
    }

    fn finish_capture(&mut self, id: SessionId) -> Option<FinishedSession> {
        let active = self.active.as_ref()?;
        if active.id != id
            || !matches!(
                active.phase,
                LifecyclePhase::Authorizing | LifecyclePhase::CapturePending
            )
        {
            return None;
        }
        self.take_active()
    }

    fn cancel_editor(&mut self) -> Option<FinishedSession> {
        let active = self.active.as_ref()?;
        if !matches!(
            active.phase,
            LifecyclePhase::Editing | LifecyclePhase::Busy { .. }
        ) {
            return None;
        }
        self.take_active()
    }

    fn finish_editor(&mut self, id: SessionId) -> Option<FinishedSession> {
        let active = self.active.as_ref()?;
        if active.id != id
            || !matches!(
                active.phase,
                LifecyclePhase::Editing | LifecyclePhase::Busy { .. }
            )
        {
            return None;
        }
        self.take_active()
    }

    fn finish_operation(&mut self, ticket: OperationTicket) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        if !operation_matches(active, ticket) || active.document.is_none() {
            return false;
        }
        active.phase = LifecyclePhase::Editing;
        true
    }

    fn cancel_busy_operation(&mut self) -> Option<OperationTicket> {
        let active = self.active.as_mut()?;
        let LifecyclePhase::Busy { operation_id, kind } = active.phase else {
            return None;
        };
        if !matches!(kind, OperationKind::Ocr | OperationKind::Qr) {
            return None;
        }
        let ticket = OperationTicket {
            session_id: active.id,
            operation_id,
            kind,
        };
        active.phase = LifecyclePhase::Editing;
        Some(ticket)
    }

    fn begin_analysis_commit(&mut self, ticket: OperationTicket) -> Option<OperationTicket> {
        if !matches!(ticket.kind, OperationKind::Ocr | OperationKind::Qr) {
            return None;
        }
        let active = self.active.as_mut()?;
        if !operation_matches(active, ticket) {
            return None;
        }
        let commit_ticket = OperationTicket {
            kind: OperationKind::AnalysisCommit,
            ..ticket
        };
        active.phase = LifecyclePhase::Busy {
            operation_id: commit_ticket.operation_id,
            kind: commit_ticket.kind,
        };
        Some(commit_ticket)
    }

    // A worker may fail either before or during the clipboard write. Check
    // both phases, without ever releasing a different operation or session.
    fn finish_analysis(&mut self, ticket: OperationTicket) -> bool {
        if !matches!(ticket.kind, OperationKind::Ocr | OperationKind::Qr) {
            return false;
        }
        self.finish_operation(ticket)
            || self.finish_operation(OperationTicket {
                kind: OperationKind::AnalysisCommit,
                ..ticket
            })
    }

    fn commit_operation(&mut self, ticket: OperationTicket, document: Document) -> bool {
        let Some(active) = self.active.as_mut() else {
            return false;
        };
        if !operation_matches(active, ticket) {
            return false;
        }
        active.document = Some(document);
        active.phase = LifecyclePhase::Editing;
        true
    }

    fn finish_operation_and_session(&mut self, ticket: OperationTicket) -> Option<FinishedSession> {
        let active = self.active.as_ref()?;
        if !operation_matches(active, ticket) {
            return None;
        }
        self.take_active()
    }

    fn operation_is_current(&self, ticket: OperationTicket) -> bool {
        self.active
            .as_ref()
            .is_some_and(|active| operation_matches(active, ticket))
    }

    fn editor_close_is_blocked(&self) -> bool {
        self.active.as_ref().is_some_and(|active| {
            matches!(
                active.phase,
                LifecyclePhase::Busy {
                    kind: OperationKind::Copy | OperationKind::Save | OperationKind::AnalysisCommit,
                    ..
                }
            )
        })
    }

    fn take_active(&mut self) -> Option<FinishedSession> {
        let active = self.active.take()?;
        Some(FinishedSession {
            restore_main: active.restore_main,
            origin_hidden: active.origin_hidden,
        })
    }
}

impl<Document: Clone> SessionState<Document> {
    fn preview_context(&self) -> Option<(SessionId, u64, Document)> {
        let active = self.active.as_ref()?;
        if active.phase != LifecyclePhase::Editing {
            return None;
        }
        Some((
            active.id,
            active.view_epoch,
            active.document.as_ref()?.clone(),
        ))
    }

    fn begin_operation(&mut self, kind: OperationKind) -> Option<(OperationTicket, Document)> {
        let operation_id = self.operation_sequence.checked_add(1)?;
        let active = self.active.as_mut()?;
        if active.phase != LifecyclePhase::Editing {
            return None;
        }
        // An edit always returns its document through commit_operation, even
        // when rejected. Give the worker ownership so consecutive strokes
        // don't force a full-resolution copy-on-write for every commit.
        let document = if kind == OperationKind::Edit {
            active.document.take()?
        } else {
            active.document.clone()?
        };
        self.operation_sequence = operation_id;
        active.view_epoch = operation_id;
        active.phase = LifecyclePhase::Busy { operation_id, kind };
        let ticket = OperationTicket {
            session_id: active.id,
            operation_id,
            kind,
        };
        Some((ticket, document))
    }
}

fn operation_matches<Document>(active: &ActiveSession<Document>, ticket: OperationTicket) -> bool {
    active.id == ticket.session_id
        && active.phase
            == LifecyclePhase::Busy {
                operation_id: ticket.operation_id,
                kind: ticket.kind,
            }
}

pub(super) struct Session {
    state: Mutex<SessionState<ScreenshotEditorDocument>>,
    ocr_cancellation: Mutex<Option<(OperationTicket, OcrCancellationToken)>>,
}

impl Default for Session {
    fn default() -> Self {
        Self {
            state: Mutex::new(SessionState::default()),
            ocr_cancellation: Mutex::new(None),
        }
    }
}

impl Session {
    fn register_ocr(&self, ticket: OperationTicket, cancellation: OcrCancellationToken) {
        *self.ocr_cancellation.lock_recover() = Some((ticket, cancellation));
    }

    fn finish_ocr(&self, ticket: OperationTicket) {
        let mut active = self.ocr_cancellation.lock_recover();
        if active
            .as_ref()
            .is_some_and(|(active_ticket, _)| *active_ticket == ticket)
        {
            *active = None;
        }
    }

    fn cancel_ocr(&self, ticket: OperationTicket) {
        let active = self.ocr_cancellation.lock_recover();
        if let Some((active_ticket, cancellation)) = active.as_ref()
            && *active_ticket == ticket
        {
            cancellation.cancel();
        }
    }

    fn cancel_any_ocr(&self) {
        let cancellation = self.ocr_cancellation.lock_recover().take();
        if let Some((_, cancellation)) = cancellation {
            cancellation.cancel();
        }
    }

    fn cancel_busy_operation(&self) -> bool {
        let ticket = self.state.lock_recover().cancel_busy_operation();
        let Some(ticket) = ticket else {
            return false;
        };
        if ticket.kind == OperationKind::Ocr {
            self.cancel_ocr(ticket);
        }
        true
    }

    fn begin_analysis_commit(&self, ticket: OperationTicket) -> Option<OperationTicket> {
        self.state.lock_recover().begin_analysis_commit(ticket)
    }
}

pub(super) fn wire(editor: &ScreenshotEditorWindow, windows: &UiHandles, session: &Arc<Session>) {
    if let Some(main) = windows.main.upgrade() {
        let handles = windows.clone();
        let capture = Arc::clone(session);
        main.on_capture_area(move || {
            start_capture(
                &handles,
                &capture,
                CaptureOrigin::Main,
                CaptureTarget::Area,
                Duration::ZERO,
            );
        });
        let handles = windows.clone();
        let capture = Arc::clone(session);
        main.on_capture_area_shortcut(move || {
            if runtime::screenshot_editor_active()
                || handles.main.upgrade().is_none_or(|main| {
                    main.get_settings_recording_shortcut() || main.get_shortcuts_pending()
                })
            {
                return;
            }
            start_capture(
                &handles,
                &capture,
                CaptureOrigin::Shortcut,
                CaptureTarget::Area,
                Duration::ZERO,
            );
        });
    }
    wire_cancel(editor, windows, session);
    wire_copy(editor, windows, session);
    wire_save(editor, windows, session);
    wire_edits(editor, session);
    wire_ocr(editor, session);
    wire_qr(editor, windows, session);
}

fn wire_cancel(editor: &ScreenshotEditorWindow, windows: &UiHandles, session: &Arc<Session>) {
    let cancel_editor = editor.as_weak();
    let cancel_windows = windows.clone();
    let cancel_session = Arc::clone(session);
    editor.on_cancel(move || {
        if let Some(editor) = cancel_editor.upgrade() {
            cancel_editor_session(&cancel_windows, &cancel_session, &editor);
        }
    });

    let cancel_operation_editor = editor.as_weak();
    let cancel_operation_session = Arc::clone(session);
    editor.on_cancel_busy_operation(move || {
        let cancelled = cancel_operation_session.cancel_busy_operation();
        if cancelled && let Some(editor) = cancel_operation_editor.upgrade() {
            editor.invoke_finish_busy_cancellation();
        }
    });

    let close_editor = editor.as_weak();
    let close_session = Arc::clone(session);
    editor.window().on_close_requested(move || {
        if close_session.state.lock_recover().editor_close_is_blocked() {
            return slint::CloseRequestResponse::KeepWindowShown;
        }
        if let Some(editor) = close_editor.upgrade() {
            editor.invoke_cancel();
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
}

fn wire_copy(editor: &ScreenshotEditorWindow, windows: &UiHandles, session: &Arc<Session>) {
    let weak = editor.as_weak();
    let windows = windows.clone();
    let session = Arc::clone(session);
    editor.on_copy_selection(move |x, y, width, height| {
        let Some(selection) = Selection::normalized(x, y, width, height) else {
            return;
        };
        let operation = session
            .state
            .lock_recover()
            .begin_operation(OperationKind::Copy);
        let Some((ticket, document)) = operation else {
            return;
        };
        if let Some(editor) = weak.upgrade() {
            editor.set_busy_cancelable(false);
            editor.set_show_busy_overlay(false);
            editor.set_status_visible(false);
            editor.set_busy(true);
            let delayed = editor.as_weak();
            let session = session.clone();
            slint::Timer::single_shot(Duration::from_millis(180), move || {
                if operation_is_current(&session, ticket)
                    && let Some(editor) = delayed.upgrade()
                {
                    editor.set_show_busy_overlay(true);
                    let message = editor.global::<I18n>().invoke_screenshot_copying();
                    present_editor_status(&editor, message, false);
                }
            });
        }

        let weak = weak.clone();
        let windows = windows.clone();
        let completion_session = Arc::clone(&session);
        let active = Arc::clone(&session);
        worker::run(
            "oksyd-screenshot-copy",
            move || {
                if operation_is_current(&active, ticket) {
                    document.copy(selection)?;
                }
                Ok(())
            },
            move |result| {
                let Some(editor) = weak.upgrade() else { return };
                match result {
                    Ok(()) => {
                        let Some(finished) =
                            finish_operation_and_session(&completion_session, ticket)
                        else {
                            return;
                        };
                        finish_editor_ui(&editor);
                        finished
                            .restore_with_status(&windows, |i18n| i18n.invoke_screenshot_copied());
                    }
                    Err(error) => {
                        if !finish_operation(&completion_session, ticket) {
                            return;
                        }
                        editor.set_busy(false);
                        editor.set_busy_cancelable(false);
                        crate::diagnostics::error(
                            "screenshot clipboard export",
                            &format!("{error:#}"),
                        );
                        let message = editor.global::<I18n>().invoke_screenshot_copy_failed();
                        present_editor_status(&editor, message, true);
                    }
                }
            },
        );
    });
}

fn wire_save(editor: &ScreenshotEditorWindow, windows: &UiHandles, session: &Arc<Session>) {
    let weak = editor.as_weak();
    let windows = windows.clone();
    let session = Arc::clone(session);
    editor.on_save_selection(move |x, y, width, height| {
        let Some(selection) = Selection::normalized(x, y, width, height) else {
            return;
        };
        let operation = session
            .state
            .lock_recover()
            .begin_operation(OperationKind::Save);
        let Some((ticket, document)) = operation else {
            return;
        };
        if let Some(editor) = weak.upgrade() {
            editor.set_busy_cancelable(false);
            editor.set_show_busy_overlay(true);
            editor.set_busy(true);
            let messages = editor.global::<I18n>();
            let labels = SaveDialogLabels {
                title: messages.invoke_screenshot_save_dialog_title().to_string(),
                accept: messages.invoke_screenshot_save_dialog_accept().to_string(),
                png_filter: messages.invoke_screenshot_png_filter().to_string(),
            };
            let message = messages.invoke_screenshot_saving();
            present_editor_status(&editor, message, false);
            start_save_task(
                &weak,
                document,
                selection,
                labels,
                windows.clone(),
                Arc::clone(&session),
                ticket,
            );
        }
    });
}

fn start_save_task(
    weak: &slint::Weak<ScreenshotEditorWindow>,
    document: ScreenshotEditorDocument,
    selection: Selection,
    labels: SaveDialogLabels,
    windows: UiHandles,
    session: Arc<Session>,
    ticket: OperationTicket,
) {
    let weak = weak.clone();
    let active = Arc::clone(&session);
    worker::run(
        "oksyd-screenshot-save",
        move || {
            let Some(path) = pollster::block_on(crate::screenshots::choose_save_path(&labels))?
            else {
                return Ok(None);
            };
            if !operation_is_current(&active, ticket) {
                return Ok(None);
            }
            document.save_png(selection, &path)?;
            Ok(Some(path))
        },
        move |result| {
            let Some(editor) = weak.upgrade() else { return };
            match result {
                Ok(Some(path)) => {
                    let Some(finished) = finish_operation_and_session(&session, ticket) else {
                        return;
                    };
                    finish_editor_ui(&editor);
                    let name = path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .unwrap_or("PNG");
                    finished.restore_with_status(&windows, |i18n| {
                        i18n.invoke_screenshot_saved(SharedString::from(name))
                    });
                }
                Ok(None) => {
                    if !finish_operation(&session, ticket) {
                        return;
                    }
                    editor.set_busy(false);
                    editor.set_busy_cancelable(false);
                    editor.set_status_error(false);
                    editor.set_status_visible(false);
                }
                Err(error) => {
                    if !finish_operation(&session, ticket) {
                        return;
                    }
                    editor.set_busy(false);
                    editor.set_busy_cancelable(false);
                    crate::diagnostics::error("screenshot file export", &format!("{error:#}"));
                    let message = editor.global::<I18n>().invoke_screenshot_save_failed();
                    present_editor_status(&editor, message, true);
                }
            }
        },
    );
}

#[derive(Clone)]
enum EditRequest {
    Apply {
        tool: AnnotationTool,
        style: AnnotationStyle,
        text: String,
        start_x: f32,
        start_y: f32,
        end_x: f32,
        end_y: f32,
    },
    ApplyBrush {
        style: AnnotationStyle,
        points: Vec<(f32, f32)>,
    },
    Transform {
        index: usize,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    },
    Restyle {
        index: usize,
        style: AnnotationStyle,
    },
    EditText {
        index: usize,
        text: String,
    },
    Delete {
        index: usize,
    },
    Undo,
    Redo,
}

fn wire_edits(editor: &ScreenshotEditorWindow, session: &Arc<Session>) {
    let loupe = Arc::clone(session);
    editor.on_sample_loupe(move |x, y| {
        let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y)) else {
            return slint::Image::default();
        };
        let tile = loupe
            .state
            .lock_recover()
            .editing_document()
            .and_then(|document| document.loupe_tile(x, y));
        tile.as_ref()
            .map_or_default(crate::screenshots::rgba_to_slint)
    });
    wire_crop_selection(editor, session);
    wire_effect_preview(editor, session);
    wire_brush(editor, session);
    wire_annotation_application(editor, session);
    wire_annotation_selection(editor, session);
    wire_annotation_mutations(editor, session);
    wire_edit_history(editor, session);
}

fn next_preview_id(sequence: &AtomicU64) -> u64 {
    sequence.fetch_add(1, Ordering::AcqRel).wrapping_add(1)
}

fn wire_effect_preview(editor: &ScreenshotEditorWindow, session: &Arc<Session>) {
    let (requests, receiver) = mpsc::channel::<EffectPreviewRequest>();
    let request_sequence = Arc::new(AtomicU64::new(0));
    let worker_sequence = Arc::clone(&request_sequence);
    let worker_session = Arc::clone(session);
    let weak = editor.as_weak();
    if let Err(error) = thread::Builder::new()
        .name("oksyd-effect-preview".to_owned())
        .spawn(move || {
            run_effect_preview_worker(&receiver, &weak, &worker_sequence, &worker_session);
        })
    {
        crate::diagnostics::error("screenshot effect preview", &error.to_string());
    }

    let preview_session = Arc::clone(session);
    let next_request = Arc::clone(&request_sequence);
    editor.on_request_effect_preview(move |tool, start_x, start_y, end_x, end_y| {
        let Some(tool) = AnnotationTool::from_ui_index(tool) else {
            return;
        };
        let context = preview_session.state.lock_recover().preview_context();
        let Some((session_id, view_epoch, document)) = context else {
            return;
        };
        let request_id = next_preview_id(&next_request);
        let _ = requests.send(EffectPreviewRequest {
            request_id,
            session_id,
            view_epoch,
            document,
            tool,
            start_x,
            start_y,
            end_x,
            end_y,
        });
    });

    editor.on_discard_effect_preview(move || {
        request_sequence.fetch_add(1, Ordering::AcqRel);
    });
}

struct EffectPreviewRequest {
    request_id: u64,
    session_id: SessionId,
    view_epoch: u64,
    document: ScreenshotEditorDocument,
    tool: AnnotationTool,
    start_x: f32,
    start_y: f32,
    end_x: f32,
    end_y: f32,
}

fn run_effect_preview_worker(
    receiver: &mpsc::Receiver<EffectPreviewRequest>,
    weak: &slint::Weak<ScreenshotEditorWindow>,
    current_request: &Arc<AtomicU64>,
    session: &Arc<Session>,
) {
    while let Ok(mut request) = receiver.recv() {
        // Pointer events may arrive faster than blur can render. Always skip
        // directly to the newest geometry instead of building latency.
        while let Ok(newer) = receiver.try_recv() {
            request = newer;
        }
        if request.request_id != current_request.load(Ordering::Acquire)
            || !preview_is_current(session, request.session_id, request.view_epoch)
        {
            continue;
        }
        let Ok(Some(preview)) = worker::attempt("screenshot effect preview", || {
            request.document.annotation_effect_preview(
                request.tool,
                request.start_x,
                request.start_y,
                request.end_x,
                request.end_y,
            )
        }) else {
            continue;
        };
        if request.request_id != current_request.load(Ordering::Acquire)
            || !preview_is_current(session, request.session_id, request.view_epoch)
        {
            continue;
        }

        let request_id = request.request_id;
        let session_id = request.session_id;
        let view_epoch = request.view_epoch;
        let current_request = Arc::clone(current_request);
        let session = Arc::clone(session);
        let _ = weak.upgrade_in_event_loop(move |editor| {
            if request_id != current_request.load(Ordering::Acquire)
                || !preview_is_current(&session, session_id, view_epoch)
            {
                return;
            }
            editor.invoke_apply_effect_draft(AnnotationDraftPreview {
                valid: true,
                image: slint::Image::from_rgba8(preview.pixels),
                x: preview.x,
                y: preview.y,
                width: preview.width,
                height: preview.height,
            });
        });
    }
}

const MAX_RAW_BRUSH_POINTS: usize = 8_192;

#[derive(Clone)]
struct BrushDraft {
    session_id: SessionId,
    view_epoch: u64,
    gesture_generation: u64,
    document: ScreenshotEditorDocument,
    style: AnnotationStyle,
    points: Vec<(f32, f32)>,
    sampling_distance: f32,
}

impl BrushDraft {
    fn new(
        session_id: SessionId,
        view_epoch: u64,
        gesture_generation: u64,
        document: ScreenshotEditorDocument,
        style: AnnotationStyle,
    ) -> Self {
        Self {
            session_id,
            view_epoch,
            gesture_generation,
            document,
            style,
            points: Vec::with_capacity(256),
            sampling_distance: 1.25,
        }
    }

    fn push(&mut self, x: f32, y: f32, display_width: f32, display_height: f32) {
        if !x.is_finite() || !y.is_finite() {
            return;
        }
        let point = (x.clamp(0.0, 1.0), y.clamp(0.0, 1.0));
        if self.points.last().is_some_and(|previous| {
            let delta_x = (previous.0 - point.0) * display_width.max(1.0);
            let delta_y = (previous.1 - point.1) * display_height.max(1.0);
            delta_x.hypot(delta_y) < self.sampling_distance
        }) {
            return;
        }
        if self.points.len() >= MAX_RAW_BRUSH_POINTS {
            self.compact();
        }
        self.points.push(point);
    }

    fn compact(&mut self) {
        let Some(last) = self.points.last().copied() else {
            return;
        };
        let mut compacted = self.points.iter().step_by(2).copied().collect::<Vec<_>>();
        if compacted.last().copied() != Some(last) {
            compacted.push(last);
        }
        self.points = compacted;
        self.sampling_distance = (self.sampling_distance * 1.5).min(12.0);
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
enum BrushRenderPurpose {
    Live,
    Commit,
}

struct BrushRenderRequest {
    purpose: BrushRenderPurpose,
    draft: BrushDraft,
}

fn wire_brush(editor: &ScreenshotEditorWindow, session: &Arc<Session>) {
    let draft = Arc::new(Mutex::new(None::<BrushDraft>));
    let gesture_generation = Arc::new(AtomicU64::new(0));
    let (requests, receiver) = mpsc::channel::<BrushRenderRequest>();
    spawn_brush_render_worker(editor, session, &gesture_generation, receiver);

    let begin_draft = Arc::clone(&draft);
    let begin_generation = Arc::clone(&gesture_generation);
    let begin_session = Arc::clone(session);
    editor.on_begin_brush(move |color, weight, x, y, display_width, display_height| {
        let context = begin_session.state.lock_recover().preview_context();
        let Some((session_id, view_epoch, document)) = context else {
            return false;
        };
        let gesture_generation = next_preview_id(&begin_generation);
        let mut next = BrushDraft::new(
            session_id,
            view_epoch,
            gesture_generation,
            document,
            AnnotationStyle::from_ui(color, weight),
        );
        next.push(x, y, display_width, display_height);
        *begin_draft.lock_recover() = Some(next);
        true
    });

    let extend_draft = Arc::clone(&draft);
    editor.on_extend_brush(move |x, y, display_width, display_height| {
        if let Some(draft) = extend_draft.lock_recover().as_mut() {
            draft.push(x, y, display_width, display_height);
        }
    });

    let preview_draft = Arc::clone(&draft);
    let preview_requests = requests.clone();
    editor.on_request_brush_preview(move || {
        let Some(draft) = preview_draft.lock_recover().clone() else {
            return;
        };
        let _ = preview_requests.send(BrushRenderRequest {
            purpose: BrushRenderPurpose::Live,
            draft,
        });
    });

    let cancel_draft = Arc::clone(&draft);
    let cancel_generation = Arc::clone(&gesture_generation);
    editor.on_cancel_brush(move || {
        cancel_generation.fetch_add(1, Ordering::AcqRel);
        cancel_draft.lock_recover().take();
    });

    let commit_draft = Arc::clone(&draft);
    let commit_session = Arc::clone(session);
    let commit_editor = editor.as_weak();
    editor.on_commit_brush(move || {
        let Some(draft) = commit_draft.lock_recover().take() else {
            return;
        };
        if !preview_is_current(&commit_session, draft.session_id, draft.view_epoch) {
            return;
        }
        let request = BrushRenderRequest {
            purpose: BrushRenderPurpose::Commit,
            draft,
        };
        if let Err(error) = requests.send(request) {
            let draft = error.0.draft;
            start_edit(
                &commit_editor,
                &commit_session,
                EditRequest::ApplyBrush {
                    style: draft.style,
                    points: draft.points,
                },
            );
        }
    });
}

fn spawn_brush_render_worker(
    editor: &ScreenshotEditorWindow,
    session: &Arc<Session>,
    gesture_generation: &Arc<AtomicU64>,
    receiver: mpsc::Receiver<BrushRenderRequest>,
) {
    let weak = editor.as_weak();
    let worker_generation = Arc::clone(gesture_generation);
    let worker_session = Arc::clone(session);
    if let Err(error) = thread::Builder::new()
        .name("oksyd-brush-preview".to_owned())
        .spawn(move || {
            run_brush_render_worker(&receiver, &weak, &worker_generation, &worker_session);
        })
    {
        crate::diagnostics::error("screenshot brush preview", &error.to_string());
    }
}

fn run_brush_render_worker(
    receiver: &mpsc::Receiver<BrushRenderRequest>,
    weak: &slint::Weak<ScreenshotEditorWindow>,
    current_generation: &Arc<AtomicU64>,
    session: &Arc<Session>,
) {
    while let Ok(request) = receiver.recv() {
        let request = coalesce_brush_render_requests(receiver, request);
        let draft = &request.draft;
        if draft.gesture_generation != current_generation.load(Ordering::Acquire)
            || !preview_is_current(session, draft.session_id, draft.view_epoch)
        {
            continue;
        }
        // A missing preview must not consume the user's final brush commit.
        let preview = worker::attempt("screenshot brush preview", || {
            draft
                .document
                .annotation_brush_preview(draft.style, &draft.points)
        })
        .unwrap_or_default();
        if draft.gesture_generation != current_generation.load(Ordering::Acquire)
            || !preview_is_current(session, draft.session_id, draft.view_epoch)
        {
            continue;
        }
        let gesture_generation = draft.gesture_generation;
        let session_id = draft.session_id;
        let view_epoch = draft.view_epoch;
        let edit =
            (request.purpose == BrushRenderPurpose::Commit).then_some(EditRequest::ApplyBrush {
                style: request.draft.style,
                points: request.draft.points,
            });
        let current_generation = Arc::clone(current_generation);
        let session = Arc::clone(session);
        let _ = weak.upgrade_in_event_loop(move |editor| {
            if gesture_generation != current_generation.load(Ordering::Acquire)
                || !preview_is_current(&session, session_id, view_epoch)
            {
                return;
            }
            if let Some(preview) = preview {
                editor.invoke_apply_brush_draft(AnnotationDraftPreview {
                    valid: true,
                    image: slint::Image::from_rgba8(preview.pixels),
                    x: preview.x,
                    y: preview.y,
                    width: preview.width,
                    height: preview.height,
                });
            }
            if let Some(edit) = edit {
                start_edit(&editor.as_weak(), &session, edit);
            }
        });
    }
}

fn coalesce_brush_render_requests(
    receiver: &mpsc::Receiver<BrushRenderRequest>,
    mut request: BrushRenderRequest,
) -> BrushRenderRequest {
    while let Ok(newer) = receiver.try_recv() {
        request = newer;
    }
    request
}

fn wire_crop_selection(editor: &ScreenshotEditorWindow, session: &Arc<Session>) {
    let selection_session = Arc::clone(session);
    let selection_editor = editor.as_weak();
    editor.on_commit_selection(move |x, y, width, height| {
        let history = {
            let mut state = selection_session.state.lock_recover();
            let Some(document) = state.editing_document_mut() else {
                return;
            };
            let Some(selection) = Selection::normalized(x, y, width, height) else {
                return;
            };
            if !document.commit_selection(selection) {
                return;
            }
            let history = (document.can_undo(), document.can_redo());
            state.touch_editor();
            history
        };
        if let Some(editor) = selection_editor.upgrade() {
            editor.set_can_undo(history.0);
            editor.set_can_redo(history.1);
        }
    });
}

fn wire_annotation_application(editor: &ScreenshotEditorWindow, session: &Arc<Session>) {
    let weak = editor.as_weak();
    let edit_session = Arc::clone(session);
    editor.on_apply_tool(
        move |tool, color, weight, text, start_x, start_y, end_x, end_y| {
            let Some(tool) = AnnotationTool::from_ui_index(tool) else {
                return;
            };
            start_edit(
                &weak,
                &edit_session,
                EditRequest::Apply {
                    tool,
                    style: AnnotationStyle::from_ui(color, weight),
                    text: text.to_string(),
                    start_x,
                    start_y,
                    end_x,
                    end_y,
                },
            );
        },
    );
}

fn wire_annotation_selection(editor: &ScreenshotEditorWindow, session: &Arc<Session>) {
    let selection_session = Arc::clone(session);
    editor.on_select_annotation(move |x, y, display_width, display_height| {
        let document = selection_session
            .state
            .lock_recover()
            .editing_document()
            .cloned();
        document
            .and_then(|document| {
                let object = document.annotation_at(x, y, display_width, display_height)?;
                Some(annotation_selection_metadata(&document, object))
            })
            .unwrap_or_else(empty_annotation_selection)
    });

    let (requests, receiver) = mpsc::channel::<AnnotationPreviewRequest>();
    let request_sequence = Arc::new(AtomicU64::new(0));
    let worker_sequence = Arc::clone(&request_sequence);
    let worker_session = Arc::clone(session);
    let weak = editor.as_weak();
    if let Err(error) = thread::Builder::new()
        .name("oksyd-annotation-preview".to_owned())
        .spawn(move || {
            run_annotation_preview_worker(&receiver, &weak, &worker_sequence, &worker_session);
        })
    {
        crate::diagnostics::error("screenshot annotation preview", &error.to_string());
    }

    let next_request = Arc::clone(&request_sequence);
    let selection_session = Arc::clone(session);
    editor.on_prepare_annotation_drag(move |index| {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        let context = selection_session.state.lock_recover().preview_context();
        let Some((session_id, view_epoch, document)) = context else {
            return;
        };
        let request_id = next_preview_id(&next_request);
        let _ = requests.send(AnnotationPreviewRequest {
            request_id,
            session_id,
            view_epoch,
            document,
            index,
        });
    });
}

struct AnnotationPreviewRequest {
    request_id: u64,
    session_id: SessionId,
    view_epoch: u64,
    document: ScreenshotEditorDocument,
    index: usize,
}

fn run_annotation_preview_worker(
    receiver: &mpsc::Receiver<AnnotationPreviewRequest>,
    weak: &slint::Weak<ScreenshotEditorWindow>,
    current_request: &Arc<AtomicU64>,
    session: &Arc<Session>,
) {
    while let Ok(mut request) = receiver.recv() {
        while let Ok(newer) = receiver.try_recv() {
            request = newer;
        }
        if request.request_id != current_request.load(Ordering::Acquire)
            || !preview_is_current(session, request.session_id, request.view_epoch)
        {
            continue;
        }
        let Ok(Some(selection)) = worker::attempt("screenshot annotation preview", || {
            request
                .document
                .annotation(request.index)
                .and_then(|object| prepare_annotation_selection(&request.document, object))
        }) else {
            continue;
        };
        if request.request_id != current_request.load(Ordering::Acquire)
            || !preview_is_current(session, request.session_id, request.view_epoch)
        {
            continue;
        }

        let request_id = request.request_id;
        let session_id = request.session_id;
        let view_epoch = request.view_epoch;
        let current_request = Arc::clone(current_request);
        let session = Arc::clone(session);
        let _ = weak.upgrade_in_event_loop(move |editor| {
            if request_id != current_request.load(Ordering::Acquire)
                || !preview_is_current(&session, session_id, view_epoch)
            {
                return;
            }
            editor.invoke_apply_annotation_drag_preview(selection.into_ui());
        });
    }
}

fn wire_annotation_mutations(editor: &ScreenshotEditorWindow, session: &Arc<Session>) {
    let weak = editor.as_weak();
    let edit_session = Arc::clone(session);
    editor.on_transform_annotation(move |index, x, y, width, height| {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        start_edit(
            &weak,
            &edit_session,
            EditRequest::Transform {
                index,
                x,
                y,
                width,
                height,
            },
        );
    });

    let weak = editor.as_weak();
    let edit_session = Arc::clone(session);
    editor.on_restyle_annotation(move |index, color, weight| {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        start_edit(
            &weak,
            &edit_session,
            EditRequest::Restyle {
                index,
                style: AnnotationStyle::from_ui(color, weight),
            },
        );
    });

    let weak = editor.as_weak();
    let edit_session = Arc::clone(session);
    editor.on_edit_annotation_text(move |index, text| {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        start_edit(
            &weak,
            &edit_session,
            EditRequest::EditText {
                index,
                text: text.to_string(),
            },
        );
    });

    let weak = editor.as_weak();
    let edit_session = Arc::clone(session);
    editor.on_delete_annotation(move |index| {
        let Ok(index) = usize::try_from(index) else {
            return;
        };
        start_edit(&weak, &edit_session, EditRequest::Delete { index });
    });
}

fn wire_edit_history(editor: &ScreenshotEditorWindow, session: &Arc<Session>) {
    let weak = editor.as_weak();
    let edit_session = Arc::clone(session);
    editor.on_undo(move || {
        if !apply_crop_history(&weak, &edit_session, true) {
            start_edit(&weak, &edit_session, EditRequest::Undo);
        }
    });

    let weak = editor.as_weak();
    let edit_session = Arc::clone(session);
    editor.on_redo(move || {
        if !apply_crop_history(&weak, &edit_session, false) {
            start_edit(&weak, &edit_session, EditRequest::Redo);
        }
    });
}

fn apply_crop_history(
    weak: &slint::Weak<ScreenshotEditorWindow>,
    session: &Session,
    undo: bool,
) -> bool {
    let update = {
        let mut state = session.state.lock_recover();
        let Some(document) = state.editing_document_mut() else {
            return true;
        };
        let is_crop = if undo {
            !document.next_undo_changes_pixels()
        } else {
            !document.next_redo_changes_pixels()
        };
        if !is_crop {
            return false;
        }
        let changed = if undo {
            document.undo()
        } else {
            document.redo()
        };
        if !changed {
            return true;
        }
        let coordinates = document.selection().coordinates();
        let can_undo = document.can_undo();
        let can_redo = document.can_redo();
        state.touch_editor();
        (coordinates, can_undo, can_redo)
    };
    if let Some(editor) = weak.upgrade() {
        let (x, y, width, height) = update.0;
        editor.set_selection_x(x);
        editor.set_selection_y(y);
        editor.set_selection_width(width);
        editor.set_selection_height(height);
        editor.set_can_undo(update.1);
        editor.set_can_redo(update.2);
        editor.invoke_clear_annotation_selection();
    }
    true
}

fn start_edit(
    weak: &slint::Weak<ScreenshotEditorWindow>,
    session: &Arc<Session>,
    request: EditRequest,
) {
    let operation = session
        .state
        .lock_recover()
        .begin_operation(OperationKind::Edit);
    let Some((ticket, document)) = operation else {
        if let Some(editor) = weak.upgrade() {
            editor.invoke_finish_annotation_commit(empty_annotation_selection(), false);
        }
        return;
    };
    let capture_mode = weak
        .upgrade()
        .is_some_and(|editor| editor.get_capture_mode());
    if let Some(editor) = weak.upgrade() {
        editor.set_busy_cancelable(false);
        editor.set_show_busy_overlay(false);
        editor.set_busy(true);
        if capture_mode || matches!(&request, EditRequest::ApplyBrush { .. }) {
            editor.set_status_visible(false);
        } else {
            let message = editor.global::<I18n>().invoke_screenshot_applying_edit();
            present_editor_status(&editor, message, false);
        }
    }

    let weak = weak.clone();
    let session = Arc::clone(session);
    let checkpoint = document.edit_checkpoint();
    let rejection = edit_rejection(&request);
    let active = Arc::clone(&session);
    worker::run(
        "oksyd-screenshot-edit",
        move || {
            Ok(operation_is_current(&active, ticket)
                .then(|| complete_edit(document, request, capture_mode)))
        },
        move |result| {
            let Some(editor) = weak.upgrade() else { return };
            let completed = match result {
                Ok(Some(completed)) => completed,
                Ok(None) => return,
                Err(_) => CompletedEdit {
                    selection: checkpoint.selection(),
                    can_undo: checkpoint.can_undo(),
                    can_redo: checkpoint.can_redo(),
                    document: checkpoint,
                    pixels: None,
                    followup: SelectionFollowup::Clear,
                    prepared_selection: None,
                    rejection: Some(rejection.unwrap_or(EditRejection {
                        reason: EditRejectionReason::Rejected,
                        placement: None,
                    })),
                },
            };
            present_completed_edit(&editor, &session, ticket, completed);
        },
    );
}

#[derive(Clone, Copy)]
enum SelectionFollowup {
    None,
    Clear,
    RestoreCrop,
    SelectCreated,
    Retain(usize),
}

#[derive(Clone, Copy)]
enum EditRejectionReason {
    TextRequired,
    Rejected,
}

struct RejectedTextPlacement {
    text: String,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

struct EditRejection {
    reason: EditRejectionReason,
    placement: Option<RejectedTextPlacement>,
}

struct CompletedEdit {
    document: ScreenshotEditorDocument,
    pixels: Option<slint::SharedPixelBuffer<slint::Rgba8Pixel>>,
    selection: Selection,
    can_undo: bool,
    can_redo: bool,
    followup: SelectionFollowup,
    prepared_selection: Option<PreparedAnnotationSelection>,
    rejection: Option<EditRejection>,
}

fn complete_edit(
    mut document: ScreenshotEditorDocument,
    request: EditRequest,
    capture_mode: bool,
) -> CompletedEdit {
    let followup = edit_selection_followup(&request, capture_mode);
    let rejection = edit_rejection(&request);
    let changes_pixels = match &request {
        EditRequest::Undo => document.next_undo_changes_pixels(),
        EditRequest::Redo => document.next_redo_changes_pixels(),
        EditRequest::Apply { .. }
        | EditRequest::ApplyBrush { .. }
        | EditRequest::Transform { .. }
        | EditRequest::Restyle { .. }
        | EditRequest::EditText { .. }
        | EditRequest::Delete { .. } => true,
    };
    let changed = apply_edit_request(&mut document, request);
    let pixels = (changed && changes_pixels).then(|| document.slint_pixel_buffer());
    let object = match followup {
        SelectionFollowup::SelectCreated if changed => document.last_annotation(),
        SelectionFollowup::Retain(index) => document.annotation(index),
        SelectionFollowup::None
        | SelectionFollowup::Clear
        | SelectionFollowup::RestoreCrop
        | SelectionFollowup::SelectCreated => None,
    };
    let prepared_selection =
        object.and_then(|object| prepare_annotation_selection(&document, object));
    CompletedEdit {
        selection: document.selection(),
        can_undo: document.can_undo(),
        can_redo: document.can_redo(),
        document,
        pixels,
        followup,
        prepared_selection,
        rejection: (!changed).then_some(rejection).flatten(),
    }
}

fn apply_edit_request(document: &mut ScreenshotEditorDocument, request: EditRequest) -> bool {
    match request {
        EditRequest::Apply {
            tool: AnnotationTool::Text,
            style,
            text,
            start_x,
            start_y,
            end_x,
            end_y,
        } => document.apply_text_styled(&text, style, start_x, start_y, end_x, end_y),
        EditRequest::Apply {
            tool,
            style,
            start_x,
            start_y,
            end_x,
            end_y,
            ..
        } => document.apply_styled(tool, style, start_x, start_y, end_x, end_y),
        EditRequest::ApplyBrush { style, points } => document.apply_brush_stroke(style, &points),
        EditRequest::Transform {
            index,
            x,
            y,
            width,
            height,
        } => document.transform_annotation(index, x, y, width, height),
        EditRequest::Restyle { index, style } => document.restyle_annotation(index, style),
        EditRequest::EditText { index, text } => document.edit_annotation_text(index, &text),
        EditRequest::Delete { index } => document.delete_annotation(index),
        EditRequest::Undo => document.undo(),
        EditRequest::Redo => document.redo(),
    }
}

fn edit_selection_followup(request: &EditRequest, capture_mode: bool) -> SelectionFollowup {
    match request {
        EditRequest::Apply { tool, .. } if !capture_mode && *tool != AnnotationTool::Step => {
            SelectionFollowup::SelectCreated
        }
        EditRequest::Transform { index, .. }
        | EditRequest::Restyle { index, .. }
        | EditRequest::EditText { index, .. } => SelectionFollowup::Retain(*index),
        EditRequest::Delete { .. } => SelectionFollowup::Clear,
        EditRequest::Undo | EditRequest::Redo => SelectionFollowup::RestoreCrop,
        EditRequest::ApplyBrush { .. } | EditRequest::Apply { .. } => SelectionFollowup::None,
    }
}

fn edit_rejection(request: &EditRequest) -> Option<EditRejection> {
    let reason = match request {
        EditRequest::Apply {
            tool: AnnotationTool::Text,
            text,
            ..
        }
        | EditRequest::EditText { text, .. }
            if text.trim().is_empty() =>
        {
            EditRejectionReason::TextRequired
        }
        EditRequest::Apply { .. }
        | EditRequest::ApplyBrush { .. }
        | EditRequest::EditText { .. } => EditRejectionReason::Rejected,
        EditRequest::Transform { .. }
        | EditRequest::Restyle { .. }
        | EditRequest::Delete { .. }
        | EditRequest::Undo
        | EditRequest::Redo => return None,
    };
    let placement = match request {
        EditRequest::Apply {
            tool: AnnotationTool::Text,
            text,
            start_x,
            start_y,
            end_x,
            end_y,
            ..
        } => Some(RejectedTextPlacement {
            text: text.clone(),
            x: start_x.min(*end_x),
            y: start_y.min(*end_y),
            width: (end_x - start_x).abs(),
            height: (end_y - start_y).abs(),
        }),
        EditRequest::Apply { .. }
        | EditRequest::ApplyBrush { .. }
        | EditRequest::Transform { .. }
        | EditRequest::Restyle { .. }
        | EditRequest::EditText { .. }
        | EditRequest::Delete { .. }
        | EditRequest::Undo
        | EditRequest::Redo => None,
    };
    Some(EditRejection { reason, placement })
}

fn present_completed_edit(
    editor: &ScreenshotEditorWindow,
    session: &Session,
    ticket: OperationTicket,
    completed: CompletedEdit,
) {
    if !commit_operation(session, ticket, completed.document) {
        return;
    }
    if let Some(pixels) = completed.pixels {
        editor.set_screenshot_image(slint::Image::from_rgba8(pixels));
    }
    editor.set_can_undo(completed.can_undo);
    editor.set_can_redo(completed.can_redo);
    match completed.followup {
        SelectionFollowup::Clear => editor.invoke_clear_annotation_selection(),
        SelectionFollowup::RestoreCrop => {
            editor.invoke_clear_annotation_selection();
            let (x, y, width, height) = completed.selection.coordinates();
            editor.set_selection_x(x);
            editor.set_selection_y(y);
            editor.set_selection_width(width);
            editor.set_selection_height(height);
        }
        SelectionFollowup::None
        | SelectionFollowup::SelectCreated
        | SelectionFollowup::Retain(_) => {}
    }
    editor.set_busy(false);
    editor.set_busy_cancelable(false);
    editor.set_show_busy_overlay(true);
    editor.set_status_visible(false);
    present_completed_selection(editor, completed.followup, completed.prepared_selection);
    if let Some(rejection) = completed.rejection {
        present_edit_rejection(editor, rejection);
    }
}

fn present_completed_selection(
    editor: &ScreenshotEditorWindow,
    followup: SelectionFollowup,
    prepared: Option<PreparedAnnotationSelection>,
) {
    if let Some(selection) = prepared {
        let selection = selection.into_ui();
        if matches!(followup, SelectionFollowup::SelectCreated) {
            editor.invoke_finish_annotation_commit(selection, true);
        } else {
            editor.invoke_apply_prepared_annotation_selection(selection);
            editor.invoke_finish_annotation_commit(empty_annotation_selection(), false);
        }
    } else {
        editor.invoke_finish_annotation_commit(empty_annotation_selection(), false);
    }
}

fn present_edit_rejection(editor: &ScreenshotEditorWindow, rejection: EditRejection) {
    if let Some(placement) = rejection.placement {
        editor.invoke_restore_text_placement(
            SharedString::from(placement.text),
            placement.x,
            placement.y,
            placement.width,
            placement.height,
        );
    }
    let messages = editor.global::<I18n>();
    let message = match rejection.reason {
        EditRejectionReason::TextRequired => messages.invoke_screenshot_text_required(),
        EditRejectionReason::Rejected => messages.invoke_screenshot_edit_rejected(),
    };
    present_editor_status(editor, message, true);
}

struct PreparedAnnotationSelection {
    object: crate::screenshots::AnnotationObject,
    text: String,
    preview: crate::screenshots::AnnotationDragPreview,
}

impl PreparedAnnotationSelection {
    fn into_ui(self) -> AnnotationSelection {
        let object = self.object;
        let preview = self.preview;
        AnnotationSelection {
            index: i32::try_from(object.index).unwrap_or(i32::MAX),
            tool: object.tool,
            x: object.x,
            y: object.y,
            width: object.width,
            height: object.height,
            color: object.color,
            weight: object.weight,
            supports_color: object.supports_color,
            supports_weight: object.supports_weight,
            supports_text: object.tool == 7,
            resizable: object.resizable,
            drag_ready: true,
            drag_layer_visible: preview.layer_visible,
            text: SharedString::from(self.text),
            drag_base: slint::Image::from_rgba8(preview.base),
            drag_layer: slint::Image::from_rgba8(preview.layer),
            drag_overlay: slint::Image::from_rgba8(preview.overlay),
            drag_layer_x: preview.layer_x,
            drag_layer_y: preview.layer_y,
            drag_layer_width: preview.layer_width,
            drag_layer_height: preview.layer_height,
        }
    }
}

fn prepare_annotation_selection(
    document: &ScreenshotEditorDocument,
    selection: crate::screenshots::AnnotationObject,
) -> Option<PreparedAnnotationSelection> {
    let preview = document.annotation_drag_preview(selection.index)?;
    Some(PreparedAnnotationSelection {
        text: document
            .annotation_text(selection.index)
            .unwrap_or_default()
            .to_owned(),
        object: selection,
        preview,
    })
}

fn annotation_selection_metadata(
    document: &ScreenshotEditorDocument,
    selection: crate::screenshots::AnnotationObject,
) -> AnnotationSelection {
    AnnotationSelection {
        index: i32::try_from(selection.index).unwrap_or(i32::MAX),
        tool: selection.tool,
        x: selection.x,
        y: selection.y,
        width: selection.width,
        height: selection.height,
        color: selection.color,
        weight: selection.weight,
        supports_color: selection.supports_color,
        supports_weight: selection.supports_weight,
        supports_text: selection.tool == 7,
        resizable: selection.resizable,
        drag_ready: false,
        text: SharedString::from(
            document
                .annotation_text(selection.index)
                .unwrap_or_default(),
        ),
        ..Default::default()
    }
}

fn empty_annotation_selection() -> AnnotationSelection {
    AnnotationSelection {
        index: -1,
        ..Default::default()
    }
}

fn present_editor_status(editor: &ScreenshotEditorWindow, message: SharedString, error: bool) {
    editor.invoke_present_status(message, error);
}

fn wire_ocr(editor: &ScreenshotEditorWindow, session: &Arc<Session>) {
    let weak = editor.as_weak();
    let analysis_session = Arc::clone(session);
    editor.on_copy_recognized_text(move |x, y, width, height| {
        let Some(selection) = Selection::normalized(x, y, width, height) else {
            return;
        };
        let operation = analysis_session
            .state
            .lock_recover()
            .begin_operation(OperationKind::Ocr);
        let Some((ticket, document)) = operation else {
            return;
        };
        let cancellation = OcrCancellationToken::new();
        analysis_session.register_ocr(ticket, cancellation.clone());
        if let Some(editor) = weak.upgrade() {
            editor.set_busy(true);
            editor.set_busy_cancelable(true);
            editor.set_show_busy_overlay(true);
            let message = editor.global::<I18n>().invoke_screenshot_recognizing_text();
            present_editor_status(&editor, message, false);
        }
        let weak = weak.clone();
        let active = Arc::clone(&analysis_session);
        let session = Arc::clone(&analysis_session);
        worker::run(
            "oksyd-screenshot-ocr",
            move || {
                if !operation_is_current(&active, ticket) {
                    return Ok(());
                }
                let text = document.recognize_text_cancellable(selection, &cancellation)?;
                if active.begin_analysis_commit(ticket).is_none() {
                    return Ok(());
                }
                arboard::Clipboard::new()
                    .context("failed to access the system clipboard")?
                    .set_text(text)
                    .context("failed to copy recognized text")
            },
            move |result| {
                session.finish_ocr(ticket);
                if !session.state.lock_recover().finish_analysis(ticket) {
                    return;
                }
                let Some(editor) = weak.upgrade() else { return };
                editor.set_busy(false);
                editor.set_busy_cancelable(false);
                let messages = editor.global::<I18n>();
                match result {
                    Ok(()) => present_editor_status(
                        &editor,
                        messages.invoke_screenshot_text_copied(),
                        false,
                    ),
                    Err(error) => {
                        crate::diagnostics::error(
                            "screenshot local text recognition",
                            &format!("{error:#}"),
                        );
                        present_editor_status(
                            &editor,
                            messages.invoke_screenshot_text_recognition_failed(),
                            true,
                        );
                    }
                }
            },
        );
    });
}

enum QrOutcome {
    Missing,
    Copied,
    Totp(OperationTicket, String),
}

fn wire_qr(editor: &ScreenshotEditorWindow, windows: &UiHandles, session: &Arc<Session>) {
    let weak = editor.as_weak();
    let windows = windows.clone();
    let analysis_session = Arc::clone(session);
    editor.on_scan_qr(move |x, y, width, height| {
        let Some(selection) = Selection::normalized(x, y, width, height) else {
            return;
        };
        let operation = analysis_session
            .state
            .lock_recover()
            .begin_operation(OperationKind::Qr);
        let Some((ticket, document)) = operation else {
            return;
        };
        if let Some(editor) = weak.upgrade() {
            editor.set_busy(true);
            editor.set_busy_cancelable(true);
            editor.set_show_busy_overlay(true);
            let message = editor.global::<I18n>().invoke_screenshot_scanning_qr();
            present_editor_status(&editor, message, false);
        }
        let weak = weak.clone();
        let windows = windows.clone();
        let active = Arc::clone(&analysis_session);
        let session = Arc::clone(&analysis_session);
        worker::run(
            "oksyd-screenshot-qr",
            move || {
                if !operation_is_current(&active, ticket) {
                    return Ok(QrOutcome::Missing);
                }
                let Some(payload) = document.scan_qr(selection).into_iter().next() else {
                    return Ok(QrOutcome::Missing);
                };
                let Some(commit) = active.begin_analysis_commit(ticket) else {
                    return Ok(QrOutcome::Missing);
                };
                if payload.starts_with("otpauth://totp/") {
                    return Ok(QrOutcome::Totp(commit, payload));
                }
                copy_qr_payload(&payload)?;
                Ok(QrOutcome::Copied)
            },
            move |result| {
                let Some(editor) = weak.upgrade() else { return };
                let messages = editor.global::<I18n>();
                let (message, error) = match result {
                    Ok(QrOutcome::Totp(commit, payload)) => {
                        if finish_operation_and_session(&session, commit).is_none() {
                            return;
                        }
                        finish_editor_ui(&editor);
                        if let Some(launcher) = windows.launcher.upgrade() {
                            launcher.invoke_reset_for_show();
                            launcher.invoke_open_totp_form(payload.into());
                            runtime::show_prepared_launcher(&launcher);
                        }
                        return;
                    }
                    Ok(QrOutcome::Missing) => (messages.invoke_screenshot_qr_not_found(), true),
                    Ok(QrOutcome::Copied) => (messages.invoke_screenshot_qr_copied(), false),
                    Err(error) => {
                        crate::diagnostics::error(
                            "screenshot QR clipboard export",
                            &format!("{error:#}"),
                        );
                        (messages.invoke_screenshot_qr_copy_failed(), true)
                    }
                };
                if session.state.lock_recover().finish_analysis(ticket) {
                    editor.set_busy(false);
                    editor.set_busy_cancelable(false);
                    present_editor_status(&editor, message, error);
                }
            },
        );
    });
}

fn copy_qr_payload(payload: &str) -> anyhow::Result<()> {
    let mut clipboard =
        arboard::Clipboard::new().context("failed to access the system clipboard")?;
    clipboard
        .set_text(payload.to_owned())
        .context("failed to copy the QR code payload")
}

/// A global shortcut belongs to the desktop, not to whichever oksyd
/// window happens to be visible at the time.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum CaptureOrigin {
    Main,
    Launcher,
    Shortcut,
}

impl CaptureOrigin {
    fn with_window<T>(self, windows: &UiHandles, f: impl FnOnce(&slint::Window) -> T) -> Option<T> {
        match self {
            Self::Main => windows.main.upgrade().map(|main| f(main.window())),
            Self::Launcher => windows
                .launcher
                .upgrade()
                .map(|launcher| f(launcher.window())),
            Self::Shortcut => None,
        }
    }

    fn is_visible(self, windows: &UiHandles) -> bool {
        self.with_window(windows, |w| w.is_visible() && !w.is_minimized()) == Some(true)
    }

    fn parent(self, windows: &UiHandles) -> anyhow::Result<Option<CaptureParent>> {
        let context = match self {
            Self::Shortcut => return Ok(None),
            Self::Main => "main window",
            Self::Launcher => "quick launcher",
        };
        self.with_window(windows, CaptureParent::from_window)
            .context("the screenshot source window is unavailable")?
            .context(context)
            .map(Some)
    }

    fn set_busy(self, windows: &UiHandles, busy: bool) {
        match self {
            Self::Main | Self::Shortcut => {
                if let Some(main) = windows.main.upgrade() {
                    main.set_busy(busy);
                }
            }
            Self::Launcher => {
                if let Some(launcher) = windows.launcher.upgrade() {
                    launcher.set_busy(busy);
                }
            }
        }
    }

    fn status(
        self,
        windows: &UiHandles,
        error: bool,
        message: impl FnOnce(I18n<'_>) -> SharedString,
    ) {
        match self {
            Self::Main | Self::Shortcut => {
                if let Some(main) = windows.main.upgrade() {
                    set_main_status(&main, message(main.global()), error);
                }
            }
            Self::Launcher => {
                if let Some(launcher) = windows.launcher.upgrade() {
                    set_launcher_status(&launcher, message(launcher.global()), error);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct CaptureRequest {
    origin: CaptureOrigin,
    target: CaptureTarget,
    delay: Duration,
}

fn capture_delay(windows: &UiHandles, requested: Duration) -> Duration {
    // Give the compositor time to remove our windows, but don't slow down
    // a shortcut invoked while oksyd is already in the background.
    if CaptureOrigin::Main.is_visible(windows)
        || CaptureOrigin::Launcher.is_visible(windows)
        || windows
            .clipboard
            .upgrade()
            .is_some_and(|ui| ui.window().is_visible())
    {
        requested.max(Duration::from_millis(140))
    } else {
        requested
    }
}

fn capture_origin_is_blocked(windows: &UiHandles) -> bool {
    windows
        .main
        .upgrade()
        .is_some_and(|main| main.get_close_blocked() || main.get_modal_visible())
        || windows
            .launcher
            .upgrade()
            .is_some_and(|launcher| launcher.get_busy() || launcher.get_show_totp_form())
        || windows
            .clipboard
            .upgrade()
            .is_some_and(|clipboard| clipboard.get_busy())
}

fn begin_capture_session(
    windows: &UiHandles,
    session: &Session,
    origin: CaptureOrigin,
) -> Option<SessionId> {
    if capture_origin_is_blocked(windows) {
        origin.status(windows, true, |i18n| {
            i18n.invoke_screenshot_operation_active()
        });
        return None;
    }
    let restore_main = CaptureOrigin::Main.is_visible(windows);
    let id = session
        .state
        .lock_recover()
        .begin_capture(restore_main, LifecyclePhase::Authorizing)?;

    // Reserve every entry point before authorization or a capture delay so
    // a launcher opened in the meantime cannot become part of the image.
    runtime::set_screenshot_editor_active(true);
    Some(id)
}

pub(super) fn start_capture(
    windows: &UiHandles,
    session: &Arc<Session>,
    origin: CaptureOrigin,
    target: CaptureTarget,
    delay: Duration,
) {
    let Some(session_id) = begin_capture_session(windows, session, origin) else {
        return;
    };
    let request = CaptureRequest {
        origin,
        target,
        delay,
    };
    prepare_and_capture(windows, session, session_id, request);
}

pub(super) fn start_clipboard_image(
    windows: &UiHandles,
    session: &Arc<Session>,
    image: ClipboardImageData,
) {
    start_external_image(windows, session, move || {
        ScreenshotDocument::from_rgba(image.width, image.height, &image.bytes).map(Some)
    });
}

pub(super) fn start_current_clipboard_image(windows: &UiHandles, session: &Arc<Session>) {
    start_external_image(windows, session, move || {
        let image = crate::providers::clipboard::current_image()?;
        ScreenshotDocument::from_rgba(image.width, image.height, &image.bytes).map(Some)
    });
}

pub(super) fn choose_image_file(windows: &UiHandles, session: &Arc<Session>) {
    let Some(launcher) = windows.launcher.upgrade() else {
        return;
    };
    let messages = launcher.global::<I18n>();
    let title = messages.invoke_image_open_title().to_string();
    let accept = messages.invoke_image_open_accept().to_string();
    let filter = messages.invoke_image_open_filter().to_string();
    start_external_image(windows, session, move || {
        let options = FileDialogOptions {
            kind: FileDialogKind::Open,
            title: &title,
            accept_label: &accept,
            filter_label: &filter,
            mime_types: &["image/png", "image/jpeg"],
            globs: &["*.png", "*.jpg", "*.jpeg", "*.PNG", "*.JPG", "*.JPEG"],
            suggested_name: None,
        };
        pollster::block_on(choose_file(&options))?
            .map(|path| ScreenshotDocument::open(&path))
            .transpose()
    });
}

fn start_external_image(
    windows: &UiHandles,
    session: &Arc<Session>,
    load: impl FnOnce() -> anyhow::Result<Option<ScreenshotDocument>> + Send + 'static,
) {
    let origin = if CaptureOrigin::Main.is_visible(windows)
        && !CaptureOrigin::Launcher.is_visible(windows)
    {
        CaptureOrigin::Main
    } else {
        CaptureOrigin::Launcher
    };
    let Some(session_id) = begin_capture_session(windows, session, origin) else {
        return;
    };
    origin.set_busy(windows, true);
    origin.status(windows, false, |i18n| i18n.invoke_image_loading());

    let windows = windows.clone();
    let session = Arc::clone(session);
    worker::run(
        "oksyd-image-import",
        move || {
            load().map(|document| {
                document.map(|document| {
                    let document = ScreenshotEditorDocument::new(document);
                    let pixels = document.slint_pixel_buffer();
                    (document, pixels)
                })
            })
        },
        move |result| {
            if !is_in_phase(&session, session_id, LifecyclePhase::Authorizing) {
                return;
            }
            origin.set_busy(&windows, false);
            match result {
                Ok(Some((document, pixels))) => {
                    if !hide_for_capture(&windows, &session, session_id, origin) {
                        return;
                    }
                    show_editor(
                        &windows, &session, session_id, document, pixels, origin, None,
                    );
                }
                Ok(None) => {
                    finish_capture_session(&session, session_id);
                    origin.status(&windows, false, |_| SharedString::default());
                }
                Err(error) => {
                    crate::diagnostics::error("image editor import", &format!("{error:#}"));
                    finish_capture_session(&session, session_id);
                    origin.status(&windows, true, |i18n| i18n.invoke_image_open_failed());
                }
            }
        },
    );
}

fn prepare_and_capture(
    windows: &UiHandles,
    session: &Arc<Session>,
    session_id: SessionId,
    request: CaptureRequest,
) {
    let origin = request.origin;
    let parent = match origin.parent(windows) {
        Ok(parent) => parent,
        Err(error) => {
            crate::diagnostics::error("screenshot authorization setup", &format!("{error:#}"));
            finish_capture_session(session, session_id);
            origin.status(windows, true, |i18n| {
                i18n.invoke_screenshot_capture_failed()
            });
            return;
        }
    };
    origin.set_busy(windows, true);
    origin.status(windows, false, |i18n| i18n.invoke_screenshot_authorizing());

    let task = authorize_capture(
        windows.clone(),
        Arc::clone(session),
        session_id,
        parent,
        request,
    );
    if let Err(error) = slint::spawn_local(task) {
        crate::diagnostics::error("screenshot preparation task", &error.to_string());
        origin.set_busy(windows, false);
        finish_capture_session(session, session_id);
        origin.status(windows, true, |i18n| {
            i18n.invoke_screenshot_capture_failed()
        });
    }
}

async fn authorize_capture(
    windows: UiHandles,
    session: Arc<Session>,
    session_id: SessionId,
    parent: Option<CaptureParent>,
    mut request: CaptureRequest,
) {
    let origin = request.origin;
    let result = crate::screenshots::prepare_capture(parent).await;
    if !is_in_phase(&session, session_id, LifecyclePhase::Authorizing) {
        return;
    }
    origin.set_busy(&windows, false);
    // A dismissed launcher must not start a capture when a slow portal
    // finally returns, even if the workspace is still open behind it.
    if origin != CaptureOrigin::Shortcut && !origin.is_visible(&windows) {
        finish_capture_session(&session, session_id);
        origin.status(&windows, false, |_| SharedString::default());
        return;
    }
    match result {
        Ok(prepared) => {
            request.delay = capture_delay(&windows, request.delay);
            if !hide_for_capture(&windows, &session, session_id, origin) {
                return;
            }
            origin.status(&windows, false, |i18n| i18n.invoke_screenshot_capturing());
            schedule_capture(&windows, &session, session_id, prepared, request);
        }
        Err(error) => {
            crate::diagnostics::error("screenshot preparation", &format!("{error:#}"));
            finish_capture_session(&session, session_id);
            show_capture_error(&windows, origin, &error);
        }
    }
}

fn hide_for_capture(
    windows: &UiHandles,
    session: &Session,
    session_id: SessionId,
    origin: CaptureOrigin,
) -> bool {
    // A modal or another operation may have appeared during preparation.
    // Never hide a window if doing so could discard an in-progress draft.
    if capture_origin_is_blocked(windows) {
        finish_capture_session(session, session_id);
        origin.status(windows, true, |i18n| {
            i18n.invoke_screenshot_operation_active()
        });
        return false;
    }
    {
        let mut state = session.state.lock_recover();
        if !state.mark_capture_pending(session_id) || !state.mark_origin_hidden(session_id) {
            return false;
        }
    }
    if let Some(clipboard) = windows.clipboard.upgrade()
        && clipboard.window().is_visible()
    {
        clipboard.invoke_dismiss();
        if clipboard.window().is_visible() {
            finish_capture_session(session, session_id);
            origin.status(windows, true, |i18n| {
                i18n.invoke_screenshot_capture_failed()
            });
            return false;
        }
    }
    if let Some(launcher) = windows.launcher.upgrade()
        && launcher.window().is_visible()
    {
        runtime::hide_launcher(&launcher);
    }
    if let Some(main) = windows.main.upgrade()
        && main.window().is_visible()
        && !main.window().is_minimized()
    {
        runtime::hide_main(&main);
    }
    true
}

fn schedule_capture(
    windows: &UiHandles,
    session: &Arc<Session>,
    session_id: SessionId,
    prepared: PreparedCapture,
    request: CaptureRequest,
) {
    let CaptureRequest {
        origin,
        target,
        delay,
    } = request;
    let windows = windows.clone();
    let session = Arc::clone(session);
    slint::Timer::single_shot(delay, move || {
        if !is_in_phase(&session, session_id, LifecyclePhase::CapturePending) {
            return;
        }
        let active = Arc::clone(&session);
        worker::run(
            "oksyd-screenshot-capture",
            move || {
                if !is_in_phase(&active, session_id, LifecyclePhase::CapturePending) {
                    return Ok(None);
                }
                let document = pollster::block_on(crate::screenshots::capture(prepared, target))?;
                Ok(document.map(|document| {
                    let document = ScreenshotEditorDocument::for_capture(document, target);
                    let pixels = document.slint_pixel_buffer();
                    (document, pixels)
                }))
            },
            move |result| {
                if !is_in_phase(&session, session_id, LifecyclePhase::CapturePending) {
                    return;
                }
                match result {
                    Ok(Some((document, pixels))) => {
                        show_editor(
                            &windows,
                            &session,
                            session_id,
                            document,
                            pixels,
                            origin,
                            Some(target),
                        );
                    }
                    Ok(None) => {
                        if let Some(finished) = finish_capture_session(&session, session_id) {
                            restore_after_capture(&windows, origin, finished);
                            origin
                                .status(&windows, false, |i18n| i18n.invoke_screenshot_cancelled());
                        }
                    }
                    Err(error) => {
                        crate::diagnostics::error("screenshot capture", &format!("{error:#}"));
                        if let Some(finished) = finish_capture_session(&session, session_id) {
                            restore_after_capture(&windows, origin, finished);
                            if let Some(cause) = error.downcast_ref::<CaptureFailure>() {
                                show_capture_error(&windows, origin, cause);
                            } else {
                                origin.status(&windows, true, |i18n| {
                                    i18n.invoke_screenshot_capture_failed()
                                });
                            }
                        }
                    }
                }
            },
        );
    });
}

fn show_capture_error(windows: &UiHandles, origin: CaptureOrigin, error: &CaptureFailure) {
    origin.status(windows, true, |messages| match error.kind() {
        CaptureFailureKind::DesktopIntegration => {
            messages.invoke_screenshot_desktop_integration_required()
        }
        CaptureFailureKind::PermissionDenied => messages.invoke_screenshot_permission_denied(),
        CaptureFailureKind::PortalUnavailable => messages.invoke_screenshot_portal_unavailable(),
        CaptureFailureKind::InvalidImage => messages.invoke_screenshot_capture_failed(),
    });
}

impl FinishedSession {
    fn restore_with_status(
        self,
        windows: &UiHandles,
        message: impl FnOnce(I18n<'_>) -> SharedString,
    ) {
        restore_origin(windows, self);
        let destination = if self.restore_main {
            CaptureOrigin::Main
        } else {
            CaptureOrigin::Launcher
        };
        destination.status(windows, false, message);
    }
}

fn restore_after_capture(windows: &UiHandles, origin: CaptureOrigin, finished: FinishedSession) {
    restore_origin(windows, finished);
    if finished.origin_hidden
        && origin == CaptureOrigin::Launcher
        && let Some(launcher) = windows.launcher.upgrade()
    {
        runtime::show_launcher(&launcher);
    }
}

fn restore_origin(windows: &UiHandles, finished: FinishedSession) {
    if finished.origin_hidden
        && finished.restore_main
        && let Some(main) = windows.main.upgrade()
    {
        runtime::show_main(&main);
    }
}

fn show_editor(
    windows: &UiHandles,
    session: &Arc<Session>,
    session_id: SessionId,
    document: ScreenshotEditorDocument,
    pixels: slint::SharedPixelBuffer<slint::Rgba8Pixel>,
    origin: CaptureOrigin,
    capture: Option<CaptureTarget>,
) {
    let image = slint::Image::from_rgba8(pixels);
    let width = i32::try_from(document.width()).unwrap_or(i32::MAX);
    let height = i32::try_from(document.height()).unwrap_or(i32::MAX);
    if !session
        .state
        .lock_recover()
        .open_editor(session_id, document)
    {
        return;
    }
    runtime::set_screenshot_editor_active(true);

    let opened = windows.screenshot_editor.upgrade().is_some_and(|editor| {
        editor.global::<OksydTheme>().set_force_dark(true);
        editor.set_screenshot_image(image);
        editor.set_source_width(width);
        editor.set_source_height(height);
        editor.set_capture_mode(capture.is_some());
        editor.set_window_capture(capture == Some(CaptureTarget::Window));
        editor.invoke_reset_editor();
        match capture {
            Some(CaptureTarget::Area) => editor.invoke_begin_area_selection(),
            Some(CaptureTarget::Screen | CaptureTarget::Window) => editor.set_active_tool(0),
            None => editor.set_active_tool(8),
        }
        editor.window().set_fullscreen(true);
        match editor.show() {
            Ok(()) => true,
            Err(error) => {
                editor.window().set_fullscreen(false);
                crate::diagnostics::error("screenshot editor", &error.to_string());
                false
            }
        }
    });
    if opened {
        origin.status(windows, false, |i18n| i18n.invoke_screenshot_ready());
        return;
    }

    let finished = session.state.lock_recover().finish_editor(session_id);
    if let Some(editor) = windows.screenshot_editor.upgrade() {
        finish_editor_ui(&editor);
    } else {
        runtime::set_screenshot_editor_active(false);
    }
    if let Some(finished) = finished {
        restore_after_capture(windows, origin, finished);
        origin.status(windows, true, |i18n| {
            i18n.invoke_screenshot_capture_failed()
        });
    }
}

fn cancel_editor_session(windows: &UiHandles, session: &Session, editor: &ScreenshotEditorWindow) {
    let finished = session.state.lock_recover().cancel_editor();
    if let Some(finished) = finished {
        session.cancel_any_ocr();
        finish_editor_ui(editor);
        restore_origin(windows, finished);
    }
}

fn finish_editor_ui(editor: &ScreenshotEditorWindow) {
    // Hide before releasing fullscreen and the pixels to avoid exposing a
    // transient empty, windowed editor to the compositor.
    runtime::hide_window(editor.window());
    editor.window().set_fullscreen(false);
    editor.invoke_clear_editor_session();
    runtime::set_screenshot_editor_active(false);
}

fn finish_capture_session(session: &Session, session_id: SessionId) -> Option<FinishedSession> {
    let finished = session.state.lock_recover().finish_capture(session_id)?;
    runtime::set_screenshot_editor_active(false);
    Some(finished)
}

fn is_in_phase(session: &Session, session_id: SessionId, phase: LifecyclePhase) -> bool {
    session.state.lock_recover().is_in_phase(session_id, phase)
}

fn operation_is_current(session: &Session, ticket: OperationTicket) -> bool {
    session.state.lock_recover().operation_is_current(ticket)
}

fn preview_is_current(session: &Session, session_id: SessionId, view_epoch: u64) -> bool {
    session
        .state
        .lock_recover()
        .preview_is_current(session_id, view_epoch)
}

fn finish_operation(session: &Session, ticket: OperationTicket) -> bool {
    session.state.lock_recover().finish_operation(ticket)
}

fn commit_operation(
    session: &Session,
    ticket: OperationTicket,
    document: ScreenshotEditorDocument,
) -> bool {
    session
        .state
        .lock_recover()
        .commit_operation(ticket, document)
}

fn finish_operation_and_session(
    session: &Session,
    ticket: OperationTicket,
) -> Option<FinishedSession> {
    let finished = session
        .state
        .lock_recover()
        .finish_operation_and_session(ticket)?;
    runtime::set_screenshot_editor_active(false);
    Some(finished)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn capture_follows_the_invoking_window_across_failures_and_retries() {
        use crate::ui::{ClipboardWindow, LauncherWindow, MainWindow};

        let _runtime = slint_snapshot::SnapshotRuntime::new().unwrap();
        let main = MainWindow::new().unwrap();
        let launcher = LauncherWindow::new().unwrap();
        let clipboard = ClipboardWindow::new().unwrap();
        let weak = clipboard.as_weak();
        clipboard.on_dismiss(move || weak.upgrade().unwrap().hide().unwrap());
        let editor = ScreenshotEditorWindow::new().unwrap();
        let windows = UiHandles {
            main: main.as_weak(),
            launcher: launcher.as_weak(),
            clipboard: clipboard.as_weak(),
            screenshot_editor: editor.as_weak(),
        };
        let session = Arc::new(Session::default());
        wire(&editor, &windows, &session);

        // Like a fresh application start, only the main window has been
        // shown. The headless backend intentionally has no native handles.
        main.show().unwrap();
        assert!(!launcher.window().is_visible());
        assert!(
            CaptureOrigin::Main
                .parent(&windows)
                .unwrap_err()
                .is::<raw_window_handle::HandleError>()
        );
        assert!(
            !CaptureOrigin::Launcher
                .parent(&windows)
                .unwrap_err()
                .is::<raw_window_handle::HandleError>()
        );
        for _ in 0..2 {
            main.set_status_error(false);
            main.invoke_capture_area();
            assert!(main.get_status_error());
            assert!(!launcher.get_status_error());
            assert!(!launcher.window().is_visible());
            assert!(!main.get_busy());
            assert!(!runtime::screenshot_editor_active());
            assert!(session.state.lock().unwrap().active.is_none());
        }

        launcher.show().unwrap();
        for (origin, expected) in [
            (CaptureOrigin::Main, main.window()),
            (CaptureOrigin::Launcher, launcher.window()),
        ] {
            assert_eq!(
                origin.with_window(&windows, |w| std::ptr::eq(w, expected)),
                Some(true)
            );
        }
        main.hide().unwrap();
        main.set_status_error(false);
        start_capture(
            &windows,
            &session,
            CaptureOrigin::Launcher,
            CaptureTarget::Window,
            Duration::from_secs(3),
        );
        assert!(!main.get_status_error());
        assert!(launcher.get_status_error());
        assert!(!main.window().is_visible());
        assert!(!launcher.get_busy());
        assert!(!runtime::screenshot_editor_active());
        launcher.hide().unwrap();

        check_shortcut_capture(&windows, &session);
        check_capture_restoration(&windows, &session);
        check_capture_draft_protection(&windows, &session);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn check_shortcut_capture(windows: &UiHandles, session: &Arc<Session>) {
        let main = windows.main.upgrade().unwrap();
        let clipboard = windows.clipboard.upgrade().unwrap();
        let editor = windows.screenshot_editor.upgrade().unwrap();
        let origin = CaptureOrigin::Shortcut;
        assert!(origin.parent(windows).unwrap().is_none());
        assert_eq!(capture_delay(windows, Duration::ZERO), Duration::ZERO);

        main.set_settings_recording_shortcut(true);
        main.invoke_capture_area_shortcut();
        assert!(!runtime::screenshot_editor_active());
        assert!(!main.get_status_error());
        main.set_settings_recording_shortcut(false);

        clipboard.show().unwrap();
        assert!(!capture_delay(windows, Duration::ZERO).is_zero());
        clipboard.set_busy(true);
        assert!(begin_capture_session(windows, session, origin).is_none());
        clipboard.set_busy(false);
        let id = begin_capture_session(windows, session, origin).unwrap();
        assert!(hide_for_capture(windows, session, id, origin));
        assert!(!clipboard.window().is_visible());
        let document = ScreenshotEditorDocument::for_capture(
            ScreenshotDocument::from_pixels(image::RgbaImage::new(800, 600)),
            CaptureTarget::Area,
        );
        let pixels = document.slint_pixel_buffer();
        show_editor(
            windows,
            session,
            id,
            document,
            pixels,
            origin,
            Some(CaptureTarget::Area),
        );
        assert!(editor.window().is_visible());
        assert!(editor.get_capture_mode());
        main.invoke_capture_area_shortcut();
        assert!(is_in_phase(session, id, LifecyclePhase::Editing));
        let close = || {
            editor
                .window()
                .dispatch_event(slint::platform::WindowEvent::CloseRequested);
        };
        let (ticket, _) = session
            .state
            .lock_recover()
            .begin_operation(OperationKind::Save)
            .unwrap();
        close();
        assert!(editor.window().is_visible());
        assert!(finish_operation(session, ticket));
        close();
        assert!(!runtime::screenshot_editor_active());
        assert!(!editor.window().is_visible());
        assert!(!main.window().is_visible());
        assert!(!windows.launcher.upgrade().unwrap().window().is_visible());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn check_capture_restoration(windows: &UiHandles, session: &Session) {
        let main = windows.main.upgrade().unwrap();
        let launcher = windows.launcher.upgrade().unwrap();
        for (origin, main_visible) in [
            (CaptureOrigin::Main, true),
            (CaptureOrigin::Launcher, true),
            (CaptureOrigin::Launcher, false),
            (CaptureOrigin::Shortcut, true),
            (CaptureOrigin::Shortcut, false),
        ] {
            if main_visible {
                main.show().unwrap();
            }
            if origin == CaptureOrigin::Launcher {
                launcher.show().unwrap();
            }
            let id = begin_capture_session(windows, session, origin).unwrap();
            assert!(hide_for_capture(windows, session, id, origin));
            assert!(!main.window().is_visible());
            assert!(!launcher.window().is_visible());
            let finished = finish_capture_session(session, id).unwrap();
            restore_after_capture(windows, origin, finished);
            assert_eq!(main.window().is_visible(), main_visible);
            assert_eq!(
                launcher.window().is_visible(),
                origin == CaptureOrigin::Launcher
            );
            main.hide().unwrap();
            launcher.hide().unwrap();
        }

        // Completing an edit restores the workspace, not the quick launcher.
        main.show().unwrap();
        launcher.show().unwrap();
        let origin = CaptureOrigin::Launcher;
        let id = begin_capture_session(windows, session, origin).unwrap();
        assert!(hide_for_capture(windows, session, id, origin));
        let finished = finish_capture_session(session, id).unwrap();
        finished.restore_with_status(windows, |i18n| i18n.invoke_screenshot_copied());
        assert!(main.window().is_visible());
        assert!(!launcher.window().is_visible());
        assert_eq!(
            main.get_status_text(),
            main.global::<I18n>().invoke_screenshot_copied()
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn check_capture_draft_protection(windows: &UiHandles, session: &Session) {
        let main = windows.main.upgrade().unwrap();
        let launcher = windows.launcher.upgrade().unwrap();
        let origin = CaptureOrigin::Main;
        launcher.show().unwrap();
        launcher.set_busy(true);
        assert!(begin_capture_session(windows, session, origin).is_none());
        assert!(launcher.get_busy());
        launcher.set_busy(false);
        let id = begin_capture_session(windows, session, origin).unwrap();
        launcher.set_show_totp_form(true);
        assert!(!hide_for_capture(windows, session, id, origin));
        assert!(launcher.get_show_totp_form());
        assert!(main.window().is_visible());
        assert!(launcher.window().is_visible());
        assert!(!runtime::screenshot_editor_active());
        assert!(session.state.lock().unwrap().active.is_none());

        launcher.set_show_totp_form(false);
        main.set_show_totp_form(true);
        assert!(begin_capture_session(windows, session, CaptureOrigin::Launcher).is_none());
        assert!(main.get_show_totp_form());
        main.hide().unwrap();
        launcher.hide().unwrap();
    }

    fn editing_state<T>(document: T, restore_main: bool) -> (SessionState<T>, SessionId) {
        let mut state = SessionState::default();
        let session_id = state
            .begin_capture(restore_main, LifecyclePhase::CapturePending)
            .expect("capture should start");
        assert!(state.mark_origin_hidden(session_id));
        assert!(state.open_editor(session_id, document));
        (state, session_id)
    }

    #[test]
    fn capture_reentry_is_rejected_in_every_active_phase() {
        let mut state = SessionState::<i32>::default();
        let session_id = state
            .begin_capture(false, LifecyclePhase::Authorizing)
            .expect("authorization should start");
        assert!(
            state
                .begin_capture(false, LifecyclePhase::Authorizing)
                .is_none()
        );

        assert!(state.mark_capture_pending(session_id));
        assert!(
            state
                .begin_capture(false, LifecyclePhase::CapturePending)
                .is_none()
        );
        assert!(state.open_editor(session_id, 7));
        assert!(
            state
                .begin_capture(false, LifecyclePhase::CapturePending)
                .is_none()
        );

        let _ = state
            .begin_operation(OperationKind::Save)
            .expect("editor operation should start");
        assert!(
            state
                .begin_capture(false, LifecyclePhase::CapturePending)
                .is_none()
        );
    }

    #[test]
    fn stale_capture_completion_cannot_replace_a_new_document() {
        let mut state = SessionState::default();
        let first = state
            .begin_capture(false, LifecyclePhase::CapturePending)
            .expect("first capture should start");
        assert!(state.finish_capture(first).is_some());

        let second = state
            .begin_capture(false, LifecyclePhase::CapturePending)
            .expect("second capture should start");
        assert!(!state.open_editor(first, 1));
        assert!(state.open_editor(second, 2));
        assert_eq!(state.editing_document(), Some(&2));
    }

    #[test]
    fn stale_operation_cannot_overwrite_or_finish_a_new_session() {
        let (mut state, _) = editing_state(10, true);
        let (old_ticket, snapshot) = state
            .begin_operation(OperationKind::Edit)
            .expect("edit should start");
        assert_eq!(snapshot, 10);
        assert!(state.cancel_editor().is_some());

        let new_session = state
            .begin_capture(false, LifecyclePhase::CapturePending)
            .expect("new capture should start");
        assert!(state.open_editor(new_session, 20));
        assert!(!state.commit_operation(old_ticket, 99));
        assert!(state.finish_operation_and_session(old_ticket).is_none());
        assert_eq!(state.editing_document(), Some(&20));
    }

    #[test]
    fn failed_edit_scheduling_restores_the_editor_and_its_undo_history() {
        let _runtime = slint_snapshot::SnapshotRuntime::new().unwrap();
        let editor = ScreenshotEditorWindow::new().unwrap();
        let source = ScreenshotDocument::from_pixels(image::RgbaImage::new(120, 90));
        let mut document = ScreenshotEditorDocument::new(source);
        assert!(document.apply(AnnotationTool::Arrow, 0.2, 0.2, 0.6, 0.6));
        let first = document.crop(document.selection());
        let (state, _) = editing_state(document, false);
        let session = Arc::new(Session {
            state: Mutex::new(state),
            ..Session::default()
        });
        // The snapshot backend has no event loop proxy. Scheduling must fail
        // after the worker has taken ownership, without losing the document.
        start_edit(&editor.as_weak(), &session, EditRequest::Undo);
        assert!(!editor.get_busy());
        assert!(editor.get_can_undo());
        assert!(editor.get_status_error());
        let mut state = session.state.lock_recover();
        let document = state.editing_document_mut().unwrap();
        assert_eq!(document.crop(document.selection()), first);
        assert!(document.undo());
        assert!(document.redo());
        assert_eq!(document.crop(document.selection()), first);
    }

    #[test]
    fn edit_worker_owns_the_document_until_it_returns_it() {
        let (mut state, _) = editing_state(Arc::new(42), false);
        let (ticket, mut document) = state.begin_operation(OperationKind::Edit).unwrap();
        *Arc::get_mut(&mut document).expect("edit should not retain a duplicate") = 43;
        assert!(!state.finish_operation(ticket));
        assert!(state.commit_operation(ticket, document));
        assert_eq!(state.editing_document().map(Arc::as_ref), Some(&43));
    }

    #[test]
    fn editor_jobs_are_mutually_exclusive_and_keep_the_canonical_document() {
        let (mut state, _) = editing_state(42, false);
        let (ticket, snapshot) = state
            .begin_operation(OperationKind::Save)
            .expect("save should start");
        assert_eq!(snapshot, 42);
        assert!(state.begin_operation(OperationKind::Copy).is_none());
        assert_eq!(
            state
                .active
                .as_ref()
                .and_then(|active| active.document.as_ref()),
            Some(&42)
        );

        assert!(state.finish_operation(ticket));
        assert_eq!(state.editing_document(), Some(&42));
    }

    #[test]
    fn cancellation_invalidates_jobs_and_consumes_origin_once() {
        let (mut state, _) = editing_state(5, true);
        let (ticket, _) = state
            .begin_operation(OperationKind::Ocr)
            .expect("OCR should start");
        let finished = state.cancel_editor().expect("editor should close");
        assert_eq!(
            finished,
            FinishedSession {
                restore_main: true,
                origin_hidden: true,
            }
        );
        assert!(!state.operation_is_current(ticket));
        assert!(state.cancel_editor().is_none());
    }

    #[test]
    fn external_side_effects_defer_window_manager_close() {
        let (mut state, _) = editing_state(5, false);
        assert!(!state.editor_close_is_blocked());
        let (ticket, _) = state
            .begin_operation(OperationKind::Save)
            .expect("save should start");
        assert!(state.editor_close_is_blocked());
        assert!(state.finish_operation(ticket));
        assert!(!state.editor_close_is_blocked());
    }

    #[test]
    fn local_analysis_can_be_cancelled_without_discarding_the_editor() {
        let (mut state, _) = editing_state(5, false);
        let (ticket, snapshot) = state
            .begin_operation(OperationKind::Ocr)
            .expect("OCR should start");
        assert_eq!(snapshot, 5);
        assert!(!state.editor_close_is_blocked());

        assert_eq!(state.cancel_busy_operation(), Some(ticket));
        assert_eq!(state.editing_document(), Some(&5));
        assert!(!state.operation_is_current(ticket));
        assert_eq!(state.cancel_busy_operation(), None);

        let (save_ticket, _) = state
            .begin_operation(OperationKind::Save)
            .expect("save should start");
        assert_eq!(state.cancel_busy_operation(), None);
        assert!(state.operation_is_current(save_ticket));
    }

    #[test]
    fn analysis_failure_releases_only_the_current_operation_in_either_phase() {
        let (mut state, _) = editing_state(5, false);
        for kind in [OperationKind::Ocr, OperationKind::Qr] {
            let (cancelled, _) = state.begin_operation(kind).unwrap();
            assert_eq!(state.cancel_busy_operation(), Some(cancelled));
            let (before, _) = state.begin_operation(kind).unwrap();
            assert!(!state.finish_analysis(cancelled));
            assert!(state.finish_analysis(before));
            let (after, _) = state.begin_operation(kind).unwrap();
            state.begin_analysis_commit(after).unwrap();
            assert!(!state.finish_analysis(before));
            assert!(state.finish_analysis(after));
            assert_eq!(state.editing_document(), Some(&5));
        }
    }

    #[test]
    fn analysis_side_effect_commit_closes_the_cancellation_race() {
        let (mut state, _) = editing_state(5, false);
        let (ticket, _) = state
            .begin_operation(OperationKind::Ocr)
            .expect("OCR should start");
        let commit_ticket = state
            .begin_analysis_commit(ticket)
            .expect("a current analysis may enter its external commit");

        assert_eq!(commit_ticket.kind, OperationKind::AnalysisCommit);
        assert_eq!(state.cancel_busy_operation(), None);
        assert!(state.editor_close_is_blocked());
        assert!(state.finish_operation(commit_ticket));
        assert!(!state.editor_close_is_blocked());
    }

    #[test]
    fn preview_ticket_is_scoped_to_the_session_and_document_epoch() {
        let (mut state, session_id) = editing_state(8, false);
        let (_, view_epoch, _) = state.preview_context().expect("preview should start");
        assert!(state.preview_is_current(session_id, view_epoch));

        let (ticket, _) = state
            .begin_operation(OperationKind::Edit)
            .expect("edit should start");
        assert!(!state.preview_is_current(session_id, view_epoch));
        assert!(state.commit_operation(ticket, 9));
        assert!(!state.preview_is_current(session_id, view_epoch));
        assert_eq!(state.editing_document(), Some(&9));
    }

    #[test]
    fn preview_id_matches_the_atomic_sequence_across_wraparound() {
        let sequence = AtomicU64::new(u64::MAX);
        assert_eq!(next_preview_id(&sequence), 0);
        assert_eq!(sequence.load(Ordering::Acquire), 0);
        assert_eq!(next_preview_id(&sequence), 1);
    }

    #[test]
    fn exhausted_counters_fail_closed_without_corrupting_state() {
        let mut capture_state = SessionState::<i32> {
            generation: u64::MAX,
            ..SessionState::default()
        };
        assert!(
            capture_state
                .begin_capture(false, LifecyclePhase::CapturePending)
                .is_none()
        );
        assert!(capture_state.active.is_none());

        let (mut operation_state, _) = editing_state(3, false);
        operation_state.operation_sequence = u64::MAX;
        assert!(
            operation_state
                .begin_operation(OperationKind::Edit)
                .is_none()
        );
        assert_eq!(operation_state.editing_document(), Some(&3));
    }

    fn brush_draft() -> BrushDraft {
        let screenshot =
            crate::screenshots::ScreenshotDocument::from_pixels(image::RgbaImage::new(1_000, 600));
        BrushDraft::new(
            SessionId(1),
            1,
            1,
            ScreenshotEditorDocument::new(screenshot),
            AnnotationStyle::default(),
        )
    }

    #[test]
    fn brush_draft_samples_by_display_distance() {
        let mut draft = brush_draft();
        draft.push(0.2, 0.2, 1_000.0, 600.0);
        draft.push(0.200_1, 0.200_1, 1_000.0, 600.0);
        draft.push(0.21, 0.21, 1_000.0, 600.0);
        draft.push(f32::NAN, 0.5, 1_000.0, 600.0);

        assert_eq!(draft.points, vec![(0.2, 0.2), (0.21, 0.21)]);
    }

    #[test]
    fn brush_draft_compacts_long_gestures_without_losing_endpoints() {
        let mut draft = brush_draft();
        let point_count = MAX_RAW_BRUSH_POINTS * 3;
        let denominator = f32::from(u16::try_from(point_count - 1).unwrap());
        for index in 0..point_count {
            let progress = f32::from(u16::try_from(index).unwrap()) / denominator;
            draft.push(progress, 0.5, 50_000.0, 600.0);
        }

        assert!(draft.points.len() <= MAX_RAW_BRUSH_POINTS);
        assert_eq!(draft.points.first(), Some(&(0.0, 0.5)));
        assert_eq!(draft.points.last(), Some(&(1.0, 0.5)));
        assert!(draft.sampling_distance > 1.25);
    }

    #[test]
    fn brush_commit_keeps_the_drawing_tool_active() {
        let request = EditRequest::ApplyBrush {
            style: AnnotationStyle::default(),
            points: vec![(0.2, 0.3), (0.4, 0.5)],
        };

        assert!(matches!(
            edit_selection_followup(&request, false),
            SelectionFollowup::None
        ));
    }

    #[test]
    fn pending_brush_frames_coalesce_to_the_final_commit() {
        let (sender, receiver) = mpsc::channel();
        sender
            .send(BrushRenderRequest {
                purpose: BrushRenderPurpose::Live,
                draft: brush_draft(),
            })
            .unwrap();
        sender
            .send(BrushRenderRequest {
                purpose: BrushRenderPurpose::Commit,
                draft: brush_draft(),
            })
            .unwrap();

        let first = receiver.recv().unwrap();
        let newest = coalesce_brush_render_requests(&receiver, first);
        assert!(matches!(newest.purpose, BrushRenderPurpose::Commit));
    }
}
