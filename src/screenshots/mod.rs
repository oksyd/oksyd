//! Screenshot capture, immutable editing and export.
//!
//! The module deliberately keeps desktop authorization outside Slint. The UI
//! receives a frozen image and normalized crop coordinates; pixel conversion,
//! clipboard ownership and file encoding remain in Rust.

mod text;

use text::{draw_step, draw_text_box, sanitize_annotation_text, step_radius};

use std::{
    borrow::Cow,
    fmt,
    io::{BufWriter, Cursor, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::{Arc, OnceLock},
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use image::{Rgba, RgbaImage};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const IMPORT_PREVIEW_MAX_EDGE: u32 = 1_920;
const MAX_ANNOTATIONS: usize = 256;
const MAX_EDIT_HISTORY: usize = 512;
const MAX_BRUSH_POINTS: usize = 4_096;
const MAX_IMAGE_EDGE: u32 = 32_768;
// Keep the worst-case privacy-effect export around a 512 MiB pixel working
// set: immutable source + full render + bounded effect input/output. This
// still admits one 8K frame or four horizontal 4K displays.
const MAX_IMAGE_ALLOCATION: u64 = 128 * 1024 * 1024;
const OCR_MAX_EDGE: u32 = 4_096;
const OCR_MAX_OUTPUT_BYTES: u64 = 2 * 1024 * 1024;
const OCR_TIMEOUT: Duration = Duration::from_secs(30);

pub(crate) use crate::process::CancellationToken as OcrCancellationToken;

/// A target understood by the desktop screenshot portal.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureTarget {
    Screen,
    Area,
    Window,
}

/// A stable UI-facing category for a desktop capture failure.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureFailureKind {
    DesktopIntegration,
    PermissionDenied,
    PortalUnavailable,
    InvalidImage,
}

/// A semantic failure category paired with the full English diagnostic chain.
#[derive(Debug)]
pub struct CaptureFailure {
    kind: CaptureFailureKind,
    details: anyhow::Error,
}

impl CaptureFailure {
    #[must_use]
    pub fn kind(&self) -> CaptureFailureKind {
        self.kind
    }

    #[must_use]
    pub fn details(&self) -> &anyhow::Error {
        &self.details
    }

    fn new(kind: CaptureFailureKind, details: anyhow::Error) -> Self {
        Self { kind, details }
    }
}

impl fmt::Display for CaptureFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.details.fmt(formatter)
    }
}

impl std::error::Error for CaptureFailure {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.details.source()
    }
}

/// A live window handle retained only until the native parent is exported.
#[cfg(all(unix, not(target_os = "macos")))]
#[derive(Clone)]
pub struct CaptureParent {
    // The raw pointers borrow the native window. A Slint component can
    // outlive its Wayland surface, especially after hide(), so retain the
    // actual handle provider until the asynchronous export has finished.
    _owner: slint::WindowHandle,
    window: raw_window_handle::RawWindowHandle,
    display: raw_window_handle::RawDisplayHandle,
}

#[cfg(all(unix, not(target_os = "macos")))]
impl fmt::Debug for CaptureParent {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CaptureParent")
            .finish_non_exhaustive()
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
impl CaptureParent {
    /// Reads the native handles while the Slint window is visible and focused.
    ///
    /// # Errors
    ///
    /// Returns an error for a hidden window or a backend that cannot expose
    /// native window handles.
    pub fn from_window(window: &slint::Window) -> Result<Self> {
        use raw_window_handle::{HasDisplayHandle, HasWindowHandle};

        if !window.is_visible() {
            bail!("the screenshot parent window is not visible");
        }
        let handle = window.window_handle();
        let native_window = handle
            .window_handle()
            .context("failed to obtain the screenshot parent window handle")?
            .as_raw();
        let native_display = handle
            .display_handle()
            .context("failed to obtain the screenshot parent display handle")?
            .as_raw();
        Ok(Self {
            _owner: handle,
            window: native_window,
            display: native_display,
        })
    }

    async fn identifier(self) -> Option<ashpd::WindowIdentifier> {
        ashpd::WindowIdentifier::from_raw_handle(&self.window, Some(&self.display)).await
    }
}

/// Portal resources prepared before hiding any visible oksyd windows.
///
/// Keeping both the portal connection and exported parent identifier alive
/// lets oksyd hide its own surfaces before issuing the one real screenshot
/// request. No throwaway authorization screenshot is required.
#[cfg(all(unix, not(target_os = "macos")))]
pub struct PreparedCapture {
    proxy: ashpd::desktop::screenshot::ScreenshotProxy,
    identifier: Option<ashpd::WindowIdentifier>,
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
#[derive(Clone, Copy, Debug)]
pub struct CaptureParent;

#[cfg(not(all(unix, not(target_os = "macos"))))]
impl CaptureParent {
    pub fn from_window(_window: &slint::Window) -> Result<Self> {
        Ok(Self)
    }
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
pub struct PreparedCapture;

/// Localized labels for the native save dialog.
pub struct SaveDialogLabels {
    pub title: String,
    pub accept: String,
    pub png_filter: String,
}

/// A crop rectangle expressed independently of UI or source pixel density.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Selection {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
}

impl Selection {
    /// Clip to the image. Invalid or empty regions must never be promoted
    /// to full-screen exports; use `Selection::FULL` explicitly for those.
    #[must_use]
    pub fn normalized(x: f32, y: f32, width: f32, height: f32) -> Option<Self> {
        if ![x, y, width, height].into_iter().all(f32::is_finite) {
            return None;
        }
        let left = x.clamp(0.0, 1.0);
        let top = y.clamp(0.0, 1.0);
        let width = (x + width).min(1.0) - left;
        let height = (y + height).min(1.0) - top;
        (width > f32::EPSILON && height > f32::EPSILON).then_some(Self {
            x: left,
            y: top,
            width,
            height,
        })
    }

    pub const FULL: Self = Self {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    };

    #[must_use]
    pub fn coordinates(self) -> (f32, f32, f32, f32) {
        (self.x, self.y, self.width, self.height)
    }

    fn clamp_point(self, x: f32, y: f32) -> Point {
        Point::normalized(
            finite_unit(x).clamp(self.x, self.x + self.width),
            finite_unit(y).clamp(self.y, self.y + self.height),
        )
    }

    fn pixel_bounds(self, width: u32, height: u32) -> (u32, u32, u32, u32) {
        let left = floor_pixel(self.x, width);
        let top = floor_pixel(self.y, height);
        let right = ceil_pixel(self.x + self.width, width);
        let bottom = ceil_pixel(self.y + self.height, height);
        let left = left.min(width.saturating_sub(1));
        let top = top.min(height.saturating_sub(1));
        let right = right.clamp(left + 1, width);
        let bottom = bottom.clamp(top + 1, height);
        (left, top, right - left, bottom - top)
    }
}

/// One decoded screenshot. The original pixels never change while the editor
/// is open, so repeated crops and exports cannot accumulate quality loss.
#[derive(Clone)]
pub struct ScreenshotDocument {
    pixels: Arc<RgbaImage>,
}

fn checked_rgba_len(width: u32, height: u32) -> Result<u64> {
    if width == 0 || height == 0 || width > MAX_IMAGE_EDGE || height > MAX_IMAGE_EDGE {
        bail!("the image dimensions are outside the supported range");
    }
    (u64::from(width) * u64::from(height))
        .checked_mul(4)
        .filter(|bytes| *bytes <= MAX_IMAGE_ALLOCATION)
        .context("the image exceeds the editor's RGBA size limit")
}

impl ScreenshotDocument {
    /// Decodes a local image selected by the user or returned by the portal.
    ///
    /// # Errors
    ///
    /// Returns an error if the image cannot be read or decoded.
    pub fn open(path: &Path) -> Result<Self> {
        let mut reader = image::ImageReader::open(path)
            .with_context(|| format!("failed to open screenshot {}", path.display()))?
            .with_guessed_format()
            .context("failed to determine the screenshot image format")?;
        let mut limits = image::Limits::default();
        limits.max_image_width = Some(MAX_IMAGE_EDGE);
        limits.max_image_height = Some(MAX_IMAGE_EDGE);
        limits.max_alloc = Some(MAX_IMAGE_ALLOCATION);
        reader.limits(limits);
        let image = reader.decode().context("failed to decode the image")?;
        // The decoder limits the source channels. Converting grayscale or RGB
        // to the editor's RGBA format can require a much larger allocation.
        checked_rgba_len(image.width(), image.height())?;
        Ok(Self::from_pixels(image.into_rgba8()))
    }

    pub(crate) fn from_pixels(pixels: RgbaImage) -> Self {
        Self {
            pixels: Arc::new(pixels),
        }
    }

    /// Builds an immutable image document from tightly packed RGBA pixels.
    ///
    /// # Errors
    ///
    /// Returns an error when the dimensions are empty, exceed the editor
    /// limits, overflow, or do not match the byte buffer.
    pub fn from_rgba(width: usize, height: usize, bytes: &[u8]) -> Result<Self> {
        let width = u32::try_from(width).context("the image width is too large")?;
        let height = u32::try_from(height).context("the image height is too large")?;
        if checked_rgba_len(width, height)? != bytes.len() as u64 {
            bail!("the image pixel buffer has an invalid size");
        }
        let pixels = RgbaImage::from_raw(width, height, bytes.to_vec())
            .context("the image pixel buffer is malformed")?;
        Ok(Self::from_pixels(pixels))
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.pixels.width()
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.pixels.height()
    }

    /// Converts the immutable source into Slint's shared RGBA representation.
    #[must_use]
    pub fn slint_image(&self) -> Image {
        rgba_to_slint(&self.pixels)
    }

    #[must_use]
    pub fn crop(&self, selection: Selection) -> RgbaImage {
        crop_pixels(&self.pixels, selection)
    }

    /// Copies the selected pixels as an image without creating a persistent
    /// screenshot file.
    ///
    /// # Errors
    ///
    /// Returns an error when the desktop clipboard is unavailable.
    pub fn copy(&self, selection: Selection) -> Result<()> {
        copy_pixels(self.crop(selection))
    }

    /// Encodes the selected pixels as PNG at a path explicitly selected by the
    /// user.
    ///
    /// # Errors
    ///
    /// Returns an error when PNG encoding or the destination write fails.
    pub fn save_png(&self, selection: Selection, path: &Path) -> Result<()> {
        save_pixels(&self.crop(selection), path)
    }
}

/// A non-destructive annotation tool exposed by the editor.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AnnotationTool {
    Rectangle,
    Arrow,
    Brush,
    Highlight,
    Blur,
    Pixelate,
    Step,
    Text,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct AnnotationStyle {
    color: AnnotationColor,
    weight: u8,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum AnnotationColor {
    Brand,
    Red,
    Yellow,
}

impl AnnotationStyle {
    #[must_use]
    pub fn from_ui(color: i32, weight: i32) -> Self {
        Self {
            color: match color {
                1 => AnnotationColor::Red,
                2 => AnnotationColor::Yellow,
                _ => AnnotationColor::Brand,
            },
            weight: u8::try_from(weight).unwrap_or(1).clamp(0, 2),
        }
    }

    fn rgba(self) -> Rgba<u8> {
        match self.color {
            AnnotationColor::Brand => Rgba([190, 194, 255, 255]),
            AnnotationColor::Red => Rgba([255, 92, 108, 255]),
            AnnotationColor::Yellow => Rgba([255, 218, 92, 255]),
        }
    }

    fn brush(self, pixels: &RgbaImage, render_scale: f32) -> u32 {
        let base = scaled_pixels(
            dimension_as_f32(pixels.width().min(pixels.height())) / 420.0,
            2.0 * render_scale,
        );
        base.saturating_mul(u32::from(self.weight) + 1)
    }

    fn ui_color(self) -> i32 {
        match self.color {
            AnnotationColor::Brand => 0,
            AnnotationColor::Red => 1,
            AnnotationColor::Yellow => 2,
        }
    }
}

impl Default for AnnotationStyle {
    fn default() -> Self {
        Self {
            color: AnnotationColor::Brand,
            weight: 1,
        }
    }
}

impl AnnotationTool {
    #[must_use]
    pub fn from_ui_index(index: i32) -> Option<Self> {
        match index {
            1 => Some(Self::Rectangle),
            2 => Some(Self::Arrow),
            3 => Some(Self::Highlight),
            4 => Some(Self::Blur),
            5 => Some(Self::Pixelate),
            6 => Some(Self::Step),
            7 => Some(Self::Text),
            9 => Some(Self::Brush),
            _ => None,
        }
    }

    fn ui_index(self) -> i32 {
        match self {
            Self::Rectangle => 1,
            Self::Arrow => 2,
            Self::Brush => 9,
            Self::Highlight => 3,
            Self::Blur => 4,
            Self::Pixelate => 5,
            Self::Step => 6,
            Self::Text => 7,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Point {
    x: f32,
    y: f32,
}

impl Point {
    fn normalized(x: f32, y: f32) -> Self {
        Self {
            x: finite_unit(x),
            y: finite_unit(y),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
enum AnnotationContent {
    None,
    Step(u16),
    Text(String),
    Stroke(Arc<[Point]>),
}

#[derive(Clone, Debug, PartialEq)]
struct Annotation {
    tool: AnnotationTool,
    start: Point,
    end: Point,
    content: AnnotationContent,
    style: AnnotationStyle,
}

#[derive(Clone, Debug)]
enum EditorEdit {
    Insert {
        index: usize,
        annotation: Annotation,
    },
    Remove {
        index: usize,
        annotation: Annotation,
    },
    Replace {
        index: usize,
        before: Annotation,
        after: Annotation,
    },
    Crop {
        before: Selection,
        after: Selection,
    },
}

/// Geometry and editable presentation state for one semantic annotation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct AnnotationObject {
    pub index: usize,
    pub tool: i32,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub color: i32,
    pub weight: i32,
    pub supports_color: bool,
    pub supports_weight: bool,
    pub resizable: bool,
}

/// Images used to preview an annotation transform without re-rendering the
/// complete screenshot on every pointer move.
pub struct AnnotationDragPreview {
    pub base: SharedPixelBuffer<Rgba8Pixel>,
    pub layer: SharedPixelBuffer<Rgba8Pixel>,
    pub overlay: SharedPixelBuffer<Rgba8Pixel>,
    pub layer_visible: bool,
    pub layer_x: f32,
    pub layer_y: f32,
    pub layer_width: f32,
    pub layer_height: f32,
}

/// A bounded, already-rendered draft for effects that Slint cannot represent
/// faithfully with vector primitives.
pub struct AnnotationEffectPreview {
    pub pixels: SharedPixelBuffer<Rgba8Pixel>,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// The editor stores semantic annotations over immutable source pixels.
/// A frozen desktop needs one image pixel per screen pixel. Only imported
/// files and clipboard images use a bounded preview in the zoomable workspace.
#[derive(Clone)]
pub struct ScreenshotEditorDocument {
    source: ScreenshotDocument,
    preview_source: Arc<RgbaImage>,
    preview: OnceLock<Arc<RgbaImage>>,
    annotations: Vec<Annotation>,
    selection: Selection,
    awaiting_initial_area: bool,
    undo_history: Vec<EditorEdit>,
    redo_history: Vec<EditorEdit>,
}

impl ScreenshotEditorDocument {
    /// Keeps a live capture at native resolution, including during edits.
    /// The first area gesture defines the capture, not an undoable crop.
    #[must_use]
    pub fn for_capture(source: ScreenshotDocument, target: CaptureTarget) -> Self {
        let preview = Arc::clone(&source.pixels);
        Self {
            awaiting_initial_area: target == CaptureTarget::Area,
            ..Self::with_preview(source, preview)
        }
    }

    #[must_use]
    pub fn new(source: ScreenshotDocument) -> Self {
        let preview_source = if source.width().max(source.height()) <= IMPORT_PREVIEW_MAX_EDGE {
            Arc::clone(&source.pixels)
        } else {
            let (width, height) = import_preview_dimensions(source.width(), source.height());
            Arc::new(image::imageops::thumbnail(
                source.pixels.as_ref(),
                width,
                height,
            ))
        };
        Self::with_preview(source, preview_source)
    }

    fn with_preview(source: ScreenshotDocument, preview_source: Arc<RgbaImage>) -> Self {
        // Picking and copying a region needs no writable copy of the desktop.
        // The edit worker detaches the buffer on the first pixel change.
        let preview = Arc::clone(&preview_source);
        Self {
            source,
            preview_source,
            preview: preview.into(),
            annotations: Vec::new(),
            selection: Selection::FULL,
            awaiting_initial_area: false,
            undo_history: Vec::new(),
            redo_history: Vec::new(),
        }
    }

    #[must_use]
    pub fn width(&self) -> u32 {
        self.source.width()
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        self.source.height()
    }

    #[must_use]
    pub fn can_undo(&self) -> bool {
        !self.undo_history.is_empty()
    }

    #[must_use]
    pub fn can_redo(&self) -> bool {
        !self.redo_history.is_empty()
    }

    #[must_use]
    pub fn next_undo_changes_pixels(&self) -> bool {
        self.undo_history
            .last()
            .is_some_and(EditorEdit::changes_pixels)
    }

    #[must_use]
    pub fn next_redo_changes_pixels(&self) -> bool {
        self.redo_history
            .last()
            .is_some_and(EditorEdit::changes_pixels)
    }

    #[must_use]
    pub fn selection(&self) -> Selection {
        self.selection
    }

    /// Commits a crop change into the same chronological history as
    /// annotations, so Undo always reverses the user's most recent action.
    pub fn commit_selection(&mut self, selection: Selection) -> bool {
        if std::mem::take(&mut self.awaiting_initial_area) {
            self.selection = selection;
            return true;
        }
        if self.selection == selection {
            return false;
        }
        let before = self.selection;
        self.selection = selection;
        self.record_edit(EditorEdit::Crop {
            before,
            after: selection,
        });
        true
    }

    /// Adds a semantic annotation. Returns false for an accidental click with
    /// no useful gesture.
    pub fn apply(
        &mut self,
        tool: AnnotationTool,
        start_x: f32,
        start_y: f32,
        end_x: f32,
        end_y: f32,
    ) -> bool {
        self.apply_styled(
            tool,
            AnnotationStyle::default(),
            start_x,
            start_y,
            end_x,
            end_y,
        )
    }

    /// Adds a semantic annotation with the selected presentation style.
    pub fn apply_styled(
        &mut self,
        tool: AnnotationTool,
        style: AnnotationStyle,
        start_x: f32,
        start_y: f32,
        end_x: f32,
        end_y: f32,
    ) -> bool {
        if matches!(tool, AnnotationTool::Text | AnnotationTool::Brush) {
            return false;
        }
        if self.annotations.len() >= MAX_ANNOTATIONS {
            return false;
        }
        let start = self.selection.clamp_point(start_x, start_y);
        let end = self.selection.clamp_point(end_x, end_y);
        let distance = (end.x - start.x).hypot(end.y - start.y);
        if tool != AnnotationTool::Step && distance < 0.004 {
            return false;
        }
        let content = if tool == AnnotationTool::Step {
            let number = self
                .annotations
                .iter()
                .filter_map(|annotation| match annotation.content {
                    AnnotationContent::Step(number) => Some(number),
                    _ => None,
                })
                .max()
                .unwrap_or(0)
                .saturating_add(1);
            AnnotationContent::Step(number)
        } else {
            AnnotationContent::None
        };
        let annotation = Annotation {
            tool,
            start,
            end,
            content,
            style,
        };
        let index = self.annotations.len();
        self.append_to_preview(&annotation);
        self.annotations.push(annotation.clone());
        self.record_edit(EditorEdit::Insert { index, annotation });
        true
    }

    /// Adds a pressure-independent freehand stroke. The input is sampled in
    /// display space by the UI controller, then normalized, smoothed and
    /// simplified here before it enters the non-destructive edit history.
    pub fn apply_brush_stroke(&mut self, style: AnnotationStyle, points: &[(f32, f32)]) -> bool {
        if self.annotations.len() >= MAX_ANNOTATIONS {
            return false;
        }
        let points = prepare_brush_points(
            points,
            self.selection,
            self.preview_source.width(),
            self.preview_source.height(),
        );
        let Some((start, end)) = stroke_bounds(&points) else {
            return false;
        };
        let annotation = Annotation {
            tool: AnnotationTool::Brush,
            start,
            end,
            content: AnnotationContent::Stroke(points.into()),
            style,
        };
        let index = self.annotations.len();
        self.append_to_preview(&annotation);
        self.annotations.push(annotation.clone());
        self.record_edit(EditorEdit::Insert { index, annotation });
        true
    }

    /// Adds a bounded text annotation to the selected box.
    pub fn apply_text(
        &mut self,
        text: &str,
        start_x: f32,
        start_y: f32,
        end_x: f32,
        end_y: f32,
    ) -> bool {
        self.apply_text_styled(
            text,
            AnnotationStyle::default(),
            start_x,
            start_y,
            end_x,
            end_y,
        )
    }

    /// Adds a bounded text annotation with the selected presentation style.
    pub fn apply_text_styled(
        &mut self,
        text: &str,
        style: AnnotationStyle,
        start_x: f32,
        start_y: f32,
        end_x: f32,
        end_y: f32,
    ) -> bool {
        if self.annotations.len() >= MAX_ANNOTATIONS {
            return false;
        }
        let text = sanitize_annotation_text(text);
        if text.is_empty() {
            return false;
        }
        let start = self.selection.clamp_point(start_x, start_y);
        let end = self.selection.clamp_point(end_x, end_y);
        if (end.x - start.x).hypot(end.y - start.y) < 0.004 {
            return false;
        }
        let annotation = Annotation {
            tool: AnnotationTool::Text,
            start,
            end,
            content: AnnotationContent::Text(text),
            style,
        };
        let index = self.annotations.len();
        self.append_to_preview(&annotation);
        self.annotations.push(annotation.clone());
        self.record_edit(EditorEdit::Insert { index, annotation });
        true
    }

    pub fn undo(&mut self) -> bool {
        let Some(edit) = self.undo_history.pop() else {
            return false;
        };
        self.revert_edit(&edit);
        self.redo_history.push(edit);
        if self
            .redo_history
            .last()
            .is_some_and(EditorEdit::changes_pixels)
        {
            self.rebuild_preview();
        }
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(edit) = self.redo_history.pop() else {
            return false;
        };
        let changes_pixels = edit.changes_pixels();
        self.apply_edit(&edit);
        self.undo_history.push(edit);
        if changes_pixels {
            self.rebuild_preview();
        }
        true
    }

    /// Returns the topmost annotation under a normalized image point.
    #[must_use]
    pub fn annotation_at(
        &self,
        x: f32,
        y: f32,
        display_width: f32,
        display_height: f32,
    ) -> Option<AnnotationObject> {
        let point = Point::normalized(x, y);
        let display_width = finite_positive(display_width);
        let display_height = finite_positive(display_height);
        self.annotations
            .iter()
            .enumerate()
            .rev()
            .find_map(|(index, annotation)| {
                let object = self.annotation_object(index, annotation);
                let preview_width = dimension_as_f32(self.preview_source.width().max(1));
                let preview_height = dimension_as_f32(self.preview_source.height().max(1));
                let display_scale = (display_width / preview_width)
                    .min(display_height / preview_height)
                    .max(f32::MIN_POSITIVE);
                let display_brush = dimension_as_f32(
                    annotation
                        .style
                        .brush(&self.preview_source, self.preview_render_scale()),
                ) * display_scale;
                annotation_hit_test(
                    annotation,
                    object,
                    point,
                    display_width,
                    display_height,
                    display_brush,
                )
                .then_some(object)
            })
    }

    #[must_use]
    pub fn annotation_text(&self, index: usize) -> Option<&str> {
        self.annotations
            .get(index)
            .and_then(|annotation| match &annotation.content {
                AnnotationContent::Text(text) => Some(text.as_str()),
                AnnotationContent::None
                | AnnotationContent::Step(_)
                | AnnotationContent::Stroke(_) => None,
            })
    }

    /// Renders a bounded transparent freehand layer for low-latency live
    /// feedback. The same normalized preparation and brush sizing are used by
    /// the committed annotation, so the preview cannot diverge from export.
    #[must_use]
    pub fn annotation_brush_preview(
        &self,
        style: AnnotationStyle,
        points: &[(f32, f32)],
    ) -> Option<AnnotationEffectPreview> {
        let points = prepare_brush_points(
            points,
            self.selection,
            self.preview_source.width(),
            self.preview_source.height(),
        );
        let pixel_points = points
            .iter()
            .map(|point| {
                pixel_point(
                    *point,
                    self.preview_source.width(),
                    self.preview_source.height(),
                )
            })
            .collect::<Vec<_>>();
        let brush = style.brush(&self.preview_source, self.preview_render_scale());
        let (left, top, width, height) = stroke_pixel_bounds(
            &pixel_points,
            self.preview_source.width(),
            self.preview_source.height(),
            brush,
        )?;
        let mut layer = RgbaImage::from_pixel(width, height, Rgba([0, 0, 0, 0]));
        let local_points = pixel_points
            .into_iter()
            .map(|point| {
                (
                    point.0 - i32::try_from(left).unwrap_or(i32::MAX),
                    point.1 - i32::try_from(top).unwrap_or(i32::MAX),
                )
            })
            .collect::<Vec<_>>();
        draw_brush_stroke(&mut layer, &local_points, brush, style.rgba());
        let image_width = dimension_as_f32(self.preview_source.width().max(1));
        let image_height = dimension_as_f32(self.preview_source.height().max(1));
        Some(AnnotationEffectPreview {
            pixels: rgba_to_slint_buffer(&layer),
            x: dimension_as_f32(left) / image_width,
            y: dimension_as_f32(top) / image_height,
            width: dimension_as_f32(width) / image_width,
            height: dimension_as_f32(height) / image_height,
        })
    }

    /// Produces a stable base and a movable local layer for direct-manipulation
    /// feedback. The expensive full preview is prepared once when dragging
    /// starts; pointer movement only transforms the small layer in Slint.
    #[must_use]
    pub fn annotation_drag_preview(&self, index: usize) -> Option<AnnotationDragPreview> {
        let annotation = self.annotations.get(index)?;
        let object = self.annotation_object(index, annotation);
        let render_scale = self.preview_render_scale();

        let later_annotations = &self.annotations[index + 1..];
        let can_compose_layers = !matches!(
            annotation.tool,
            AnnotationTool::Blur | AnnotationTool::Pixelate
        ) && later_annotations.iter().all(|candidate| {
            !matches!(
                candidate.tool,
                AnnotationTool::Blur | AnnotationTool::Pixelate
            )
        });

        let mut background = Arc::clone(&self.preview_source);
        for earlier in &self.annotations[..index] {
            render_annotation(Arc::make_mut(&mut background), earlier, render_scale);
        }
        if !can_compose_layers {
            for later in later_annotations {
                render_annotation(Arc::make_mut(&mut background), later, render_scale);
            }
            return Some(AnnotationDragPreview {
                base: rgba_to_slint_buffer(&background),
                layer: SharedPixelBuffer::new(1, 1),
                overlay: SharedPixelBuffer::new(1, 1),
                layer_visible: false,
                layer_x: object.x,
                layer_y: object.y,
                layer_width: object.width,
                layer_height: object.height,
            });
        }

        let (columns, rows) = background.dimensions();
        let base = rgba_to_slint_buffer(&background);
        drop(background);
        // The common case is dragging the most recent annotation. A single
        // transparent pixel suffices when nothing lies above that layer.
        let overlay = if later_annotations.is_empty() {
            SharedPixelBuffer::new(1, 1)
        } else {
            let mut pixels = RgbaImage::new(columns, rows);
            for later in later_annotations {
                render_annotation(&mut pixels, later, render_scale);
            }
            rgba_to_slint_buffer(&pixels)
        };

        let mut with_annotation = RgbaImage::new(columns, rows);
        render_annotation(&mut with_annotation, annotation, render_scale);
        let padding = annotation
            .style
            .brush(&with_annotation, render_scale)
            .saturating_mul(10);
        let (left, top, width, height) = padded_object_pixel_bounds(
            object,
            with_annotation.width(),
            with_annotation.height(),
            padding,
        );
        let layer =
            image::imageops::crop_imm(&with_annotation, left, top, width, height).to_image();
        let image_width =
            f32::from(u16::try_from(with_annotation.width().max(1)).unwrap_or(u16::MAX));
        let image_height =
            f32::from(u16::try_from(with_annotation.height().max(1)).unwrap_or(u16::MAX));
        Some(AnnotationDragPreview {
            base,
            layer: rgba_to_slint_buffer(&layer),
            overlay,
            layer_visible: true,
            layer_x: f32::from(u16::try_from(left).unwrap_or(u16::MAX)) / image_width,
            layer_y: f32::from(u16::try_from(top).unwrap_or(u16::MAX)) / image_height,
            layer_width: f32::from(u16::try_from(width).unwrap_or(u16::MAX)) / image_width,
            layer_height: f32::from(u16::try_from(height).unwrap_or(u16::MAX)) / image_height,
        })
    }

    /// Renders only the changing region for blur and pixelation previews.
    ///
    /// The editor calls this at a frame-limited cadence while dragging. Work is
    /// bounded to the affected rectangle rather than the whole image.
    #[must_use]
    pub fn annotation_effect_preview(
        &self,
        tool: AnnotationTool,
        start_x: f32,
        start_y: f32,
        end_x: f32,
        end_y: f32,
    ) -> Option<AnnotationEffectPreview> {
        if !matches!(tool, AnnotationTool::Blur | AnnotationTool::Pixelate) {
            return None;
        }
        let start = self.selection.clamp_point(start_x, start_y);
        let end = self.selection.clamp_point(end_x, end_y);
        let left = start.x.min(end.x);
        let top = start.y.min(end.y);
        let width = (end.x - start.x).abs();
        let height = (end.y - start.y).abs();
        if width < 0.004 || height < 0.004 {
            return None;
        }

        let bounds = Selection::normalized(left, top, width, height)?;
        let image_width = self.preview_source.width().max(1);
        let image_height = self.preview_source.height().max(1);
        let (pixel_x, pixel_y, pixel_width, pixel_height) =
            bounds.pixel_bounds(image_width, image_height);
        let mut pixels = image::imageops::crop_imm(
            self.preview().as_ref(),
            pixel_x,
            pixel_y,
            pixel_width,
            pixel_height,
        )
        .to_image();
        let end = (
            i32::try_from(pixel_width.saturating_sub(1)).unwrap_or(i32::MAX),
            i32::try_from(pixel_height.saturating_sub(1)).unwrap_or(i32::MAX),
        );
        let render_scale = self.preview_render_scale();
        match tool {
            AnnotationTool::Blur => blur_region(&mut pixels, (0, 0), end, render_scale),
            AnnotationTool::Pixelate => pixelate_region(&mut pixels, (0, 0), end, render_scale),
            AnnotationTool::Rectangle
            | AnnotationTool::Arrow
            | AnnotationTool::Brush
            | AnnotationTool::Highlight
            | AnnotationTool::Step
            | AnnotationTool::Text => return None,
        }

        let normalized_image_width = f32::from(u16::try_from(image_width).unwrap_or(u16::MAX));
        let normalized_image_height = f32::from(u16::try_from(image_height).unwrap_or(u16::MAX));
        Some(AnnotationEffectPreview {
            pixels: rgba_to_slint_buffer(&pixels),
            x: f32::from(u16::try_from(pixel_x).unwrap_or(u16::MAX)) / normalized_image_width,
            y: f32::from(u16::try_from(pixel_y).unwrap_or(u16::MAX)) / normalized_image_height,
            width: f32::from(u16::try_from(pixel_width).unwrap_or(u16::MAX))
                / normalized_image_width,
            height: f32::from(u16::try_from(pixel_height).unwrap_or(u16::MAX))
                / normalized_image_height,
        })
    }

    /// Returns the newest annotation for immediate post-creation adjustment.
    #[must_use]
    pub fn last_annotation(&self) -> Option<AnnotationObject> {
        let index = self.annotations.len().checked_sub(1)?;
        self.annotations
            .get(index)
            .map(|annotation| self.annotation_object(index, annotation))
    }

    #[must_use]
    pub fn annotation(&self, index: usize) -> Option<AnnotationObject> {
        self.annotations
            .get(index)
            .map(|annotation| self.annotation_object(index, annotation))
    }

    /// Repositions or resizes one annotation and records an undoable edit.
    pub fn transform_annotation(
        &mut self,
        index: usize,
        x: f32,
        y: f32,
        width: f32,
        height: f32,
    ) -> bool {
        let Some(before) = self.annotations.get(index).cloned() else {
            return false;
        };
        let bounds = constrain_annotation_bounds(
            normalized_annotation_bounds(x, y, width, height),
            self.selection,
        );
        let mut after = before.clone();
        transform_annotation_geometry(&mut after, self.annotation_object(index, &before), bounds);
        if before == after {
            return false;
        }
        self.annotations[index] = after.clone();
        self.record_edit(EditorEdit::Replace {
            index,
            before,
            after,
        });
        self.rebuild_preview();
        true
    }

    /// Applies a new style to one annotation when that tool supports styling.
    pub fn restyle_annotation(&mut self, index: usize, style: AnnotationStyle) -> bool {
        let Some(before) = self.annotations.get(index).cloned() else {
            return false;
        };
        if !annotation_supports_color(before.tool) {
            return false;
        }
        let mut after = before.clone();
        after.style.color = style.color;
        if annotation_supports_weight(after.tool) {
            after.style.weight = style.weight;
        }
        if before == after {
            return false;
        }
        self.annotations[index] = after.clone();
        self.record_edit(EditorEdit::Replace {
            index,
            before,
            after,
        });
        self.rebuild_preview();
        true
    }

    /// Replaces the content of an existing text annotation as one undoable
    /// edit. Empty text is rejected so an accidental confirmation cannot erase
    /// the annotation.
    pub fn edit_annotation_text(&mut self, index: usize, text: &str) -> bool {
        let Some(before) = self.annotations.get(index).cloned() else {
            return false;
        };
        if before.tool != AnnotationTool::Text {
            return false;
        }
        let text = sanitize_annotation_text(text);
        if text.is_empty() {
            return false;
        }
        let mut after = before.clone();
        after.content = AnnotationContent::Text(text);
        if before == after {
            return false;
        }
        self.annotations[index] = after.clone();
        self.record_edit(EditorEdit::Replace {
            index,
            before,
            after,
        });
        self.rebuild_preview();
        true
    }

    /// Deletes one annotation as an undoable edit.
    pub fn delete_annotation(&mut self, index: usize) -> bool {
        if index >= self.annotations.len() {
            return false;
        }
        let annotation = self.annotations.remove(index);
        self.record_edit(EditorEdit::Remove { index, annotation });
        self.rebuild_preview();
        true
    }

    #[must_use]
    pub fn slint_image(&self) -> Image {
        rgba_to_slint(self.preview())
    }

    /// When an imported image is larger than the editable preview, sample the
    /// original pixels under the cursor without copying the full image.
    /// After an edit the visible preview takes precedence: never reveal an
    /// unredacted source through a blur or a pixelated region.
    pub(crate) fn loupe_tile(&self, x: u32, y: u32) -> Option<RgbaImage> {
        let pixels = self.source.pixels.as_ref();
        if !self.annotations.is_empty()
            || self.preview_source.dimensions() == pixels.dimensions()
            || x >= pixels.width()
            || y >= pixels.height()
        {
            return None;
        }
        Some(RgbaImage::from_fn(17, 11, |column, row| {
            let Some(x) = (x + column).checked_sub(8) else {
                return Rgba([0; 4]);
            };
            let Some(y) = (y + row).checked_sub(5) else {
                return Rgba([0; 4]);
            };
            pixels
                .get_pixel_checked(x, y)
                .copied()
                .unwrap_or(Rgba([0; 4]))
        }))
    }

    /// Produces a thread-safe pixel buffer that can cross into Slint's event
    /// loop before it is wrapped in an [`Image`].
    #[must_use]
    pub fn slint_pixel_buffer(&self) -> SharedPixelBuffer<Rgba8Pixel> {
        rgba_to_slint_buffer(self.preview())
    }

    #[must_use]
    pub fn crop(&self, selection: Selection) -> RgbaImage {
        if self.preview_source.dimensions() == self.source.pixels.dimensions() {
            return crop_pixels(self.preview(), selection);
        }
        if self.annotations.is_empty() {
            return self.source.crop(selection);
        }
        let pixels = self.render_full_resolution();
        if selection == Selection::FULL {
            return pixels;
        }
        crop_pixels(&pixels, selection)
    }

    /// Copies the rendered crop to the image clipboard.
    ///
    /// # Errors
    ///
    /// Returns an error when the desktop clipboard is unavailable.
    pub fn copy(&self, selection: Selection) -> Result<()> {
        copy_pixels(self.crop(selection))
    }

    /// Saves the rendered crop as PNG.
    ///
    /// # Errors
    ///
    /// Returns an error when encoding or writing fails.
    pub fn save_png(&self, selection: Selection, path: &Path) -> Result<()> {
        save_pixels(&self.crop(selection), path)
    }

    /// Decodes every valid QR code in the selected source pixels.
    ///
    /// Existing annotations are intentionally ignored so an arrow or a
    /// highlight cannot corrupt the machine-readable payload.
    #[must_use]
    pub fn scan_qr(&self, selection: Selection) -> Vec<String> {
        decode_qr_codes(&self.source.crop(selection))
    }

    /// Runs the locally installed Tesseract executable against the selected
    /// source pixels. No screenshot or recognized text leaves the machine.
    ///
    /// # Errors
    ///
    /// Returns an error when Tesseract is unavailable, times out, fails, or
    /// produces no text.
    pub fn recognize_text(&self, selection: Selection) -> Result<String> {
        self.recognize_text_cancellable(selection, &OcrCancellationToken::new())
    }

    pub(crate) fn recognize_text_cancellable(
        &self,
        selection: Selection,
        cancellation: &OcrCancellationToken,
    ) -> Result<String> {
        recognize_text_locally(self.source.crop(selection), cancellation)
    }

    fn annotation_object(&self, index: usize, annotation: &Annotation) -> AnnotationObject {
        let (mut left, mut right) = ordered_float(annotation.start.x, annotation.end.x);
        let (mut top, mut bottom) = ordered_float(annotation.start.y, annotation.end.y);
        let preview_width = dimension_as_f32(self.preview_source.width().max(1));
        let preview_height = dimension_as_f32(self.preview_source.height().max(1));
        match annotation.tool {
            AnnotationTool::Step => {
                let radius = dimension_as_f32(step_radius(
                    self.preview_source.width(),
                    self.preview_source.height(),
                    self.preview_render_scale(),
                ));
                let radius_x = radius / preview_width;
                let radius_y = radius / preview_height;
                left = annotation.end.x - radius_x;
                right = annotation.end.x + radius_x;
                top = annotation.end.y - radius_y;
                bottom = annotation.end.y + radius_y;
            }
            AnnotationTool::Arrow => {
                let maximum_x =
                    dimension_as_f32(self.preview_source.width().saturating_sub(1).max(1));
                let maximum_y =
                    dimension_as_f32(self.preview_source.height().saturating_sub(1).max(1));
                let geometry = arrow_geometry(
                    (
                        annotation.start.x * maximum_x,
                        annotation.start.y * maximum_y,
                    ),
                    (annotation.end.x * maximum_x, annotation.end.y * maximum_y),
                    dimension_as_f32(
                        annotation
                            .style
                            .brush(&self.preview_source, self.preview_render_scale()),
                    ),
                );
                let points = [
                    geometry.start,
                    geometry.end,
                    geometry.left_wing,
                    geometry.right_wing,
                ];
                left = points
                    .iter()
                    .map(|point| point.0 / maximum_x)
                    .fold(f32::INFINITY, f32::min);
                right = points
                    .iter()
                    .map(|point| point.0 / maximum_x)
                    .fold(f32::NEG_INFINITY, f32::max);
                top = points
                    .iter()
                    .map(|point| point.1 / maximum_y)
                    .fold(f32::INFINITY, f32::min);
                bottom = points
                    .iter()
                    .map(|point| point.1 / maximum_y)
                    .fold(f32::NEG_INFINITY, f32::max);
            }
            AnnotationTool::Rectangle
            | AnnotationTool::Brush
            | AnnotationTool::Highlight
            | AnnotationTool::Blur
            | AnnotationTool::Pixelate
            | AnnotationTool::Text => {}
        }
        let minimum_x = 0.006;
        let minimum_y = 0.006;
        if right - left < minimum_x {
            let center = f32::midpoint(left, right);
            left = center - minimum_x / 2.0;
            right = center + minimum_x / 2.0;
        }
        if bottom - top < minimum_y {
            let center = f32::midpoint(top, bottom);
            top = center - minimum_y / 2.0;
            bottom = center + minimum_y / 2.0;
        }
        left = left.clamp(0.0, 1.0);
        top = top.clamp(0.0, 1.0);
        right = right.clamp(left, 1.0);
        bottom = bottom.clamp(top, 1.0);
        AnnotationObject {
            index,
            tool: annotation.tool.ui_index(),
            x: left,
            y: top,
            width: right - left,
            height: bottom - top,
            color: annotation.style.ui_color(),
            weight: i32::from(annotation.style.weight),
            supports_color: annotation_supports_color(annotation.tool),
            supports_weight: annotation_supports_weight(annotation.tool),
            resizable: annotation.tool != AnnotationTool::Step
                && !matches!(
                    &annotation.content,
                    AnnotationContent::Stroke(points) if points.len() < 2
                ),
        }
    }

    fn apply_edit(&mut self, edit: &EditorEdit) {
        match edit {
            EditorEdit::Insert { index, annotation } => {
                self.annotations.insert(*index, annotation.clone());
            }
            EditorEdit::Remove { index, .. } => {
                self.annotations.remove(*index);
            }
            EditorEdit::Replace { index, after, .. } => {
                self.annotations[*index] = after.clone();
            }
            EditorEdit::Crop { after, .. } => {
                self.selection = *after;
            }
        }
    }

    fn record_edit(&mut self, edit: EditorEdit) {
        if self.undo_history.len() >= MAX_EDIT_HISTORY {
            self.undo_history.remove(0);
        }
        self.undo_history.push(edit);
        self.redo_history.clear();
    }

    fn revert_edit(&mut self, edit: &EditorEdit) {
        match edit {
            EditorEdit::Insert { index, .. } => {
                self.annotations.remove(*index);
            }
            EditorEdit::Remove { index, annotation } => {
                self.annotations.insert(*index, annotation.clone());
            }
            EditorEdit::Replace { index, before, .. } => {
                self.annotations[*index] = before.clone();
            }
            EditorEdit::Crop { before, .. } => {
                self.selection = *before;
            }
        }
    }

    /// Keep the last committed edits, but leave the worker sole owner of
    /// the mutable pixel cache. Only a failed edit needs to replay them.
    pub(crate) fn edit_checkpoint(&self) -> Self {
        Self {
            preview: OnceLock::new(),
            ..self.clone()
        }
    }

    fn preview(&self) -> &Arc<RgbaImage> {
        self.preview.get_or_init(|| self.render_preview())
    }

    fn append_to_preview(&mut self, annotation: &Annotation) {
        let scale = self.preview_render_scale();
        if let Some(preview) = self.preview.get_mut() {
            render_annotation(Arc::make_mut(preview), annotation, scale);
        }
    }

    fn rebuild_preview(&mut self) {
        self.preview = self.render_preview().into();
    }

    fn render_preview(&self) -> Arc<RgbaImage> {
        if self.annotations.is_empty() {
            return Arc::clone(&self.preview_source);
        }
        let mut pixels = self.preview_source.as_ref().clone();
        let render_scale = self.preview_render_scale();
        for annotation in &self.annotations {
            render_annotation(&mut pixels, annotation, render_scale);
        }
        Arc::new(pixels)
    }

    fn render_full_resolution(&self) -> RgbaImage {
        let mut pixels = self.source.pixels.as_ref().clone();
        for annotation in &self.annotations {
            render_annotation(&mut pixels, annotation, 1.0);
        }
        pixels
    }

    fn preview_render_scale(&self) -> f32 {
        render_scale(
            self.preview_source.width(),
            self.preview_source.height(),
            self.source.width(),
            self.source.height(),
        )
    }
}

fn annotation_supports_color(tool: AnnotationTool) -> bool {
    matches!(
        tool,
        AnnotationTool::Rectangle
            | AnnotationTool::Arrow
            | AnnotationTool::Brush
            | AnnotationTool::Highlight
            | AnnotationTool::Step
            | AnnotationTool::Text
    )
}

fn annotation_supports_weight(tool: AnnotationTool) -> bool {
    matches!(
        tool,
        AnnotationTool::Rectangle | AnnotationTool::Arrow | AnnotationTool::Brush
    )
}

impl EditorEdit {
    fn changes_pixels(&self) -> bool {
        !matches!(self, Self::Crop { .. })
    }
}

fn normalized_annotation_bounds(x: f32, y: f32, width: f32, height: f32) -> AnnotationObject {
    let x = finite_unit(x);
    let y = finite_unit(y);
    let width = if width.is_finite() {
        width.max(0.004).min(1.0 - x)
    } else {
        0.004_f32.min(1.0 - x)
    };
    let height = if height.is_finite() {
        height.max(0.004).min(1.0 - y)
    } else {
        0.004_f32.min(1.0 - y)
    };
    AnnotationObject {
        index: 0,
        tool: 0,
        x,
        y,
        width,
        height,
        color: 0,
        weight: 0,
        supports_color: false,
        supports_weight: false,
        resizable: true,
    }
}

fn constrain_annotation_bounds(
    mut bounds: AnnotationObject,
    selection: Selection,
) -> AnnotationObject {
    bounds.width = bounds.width.min(selection.width);
    bounds.height = bounds.height.min(selection.height);
    // Compute travel first: (origin + size) - size can round below origin.
    bounds.x = bounds
        .x
        .clamp(selection.x, selection.x + (selection.width - bounds.width));
    bounds.y = bounds.y.clamp(
        selection.y,
        selection.y + (selection.height - bounds.height),
    );
    bounds
}

fn transform_annotation_geometry(
    annotation: &mut Annotation,
    before: AnnotationObject,
    after: AnnotationObject,
) {
    if annotation.tool == AnnotationTool::Step {
        let center = Point::normalized(after.x + after.width / 2.0, after.y + after.height / 2.0);
        annotation.start = center;
        annotation.end = center;
        return;
    }
    if let AnnotationContent::Stroke(points) = &mut annotation.content {
        for point in Arc::make_mut(points) {
            *point = transform_point(*point, before, after);
        }
        if let Some((start, end)) = stroke_bounds(points) {
            annotation.start = start;
            annotation.end = end;
        }
        return;
    }
    annotation.start = transform_point(annotation.start, before, after);
    annotation.end = transform_point(annotation.end, before, after);
}

fn transform_point(point: Point, before: AnnotationObject, after: AnnotationObject) -> Point {
    let relative_x = if before.width <= f32::EPSILON {
        0.5
    } else {
        (point.x - before.x) / before.width
    };
    let relative_y = if before.height <= f32::EPSILON {
        0.5
    } else {
        (point.y - before.y) / before.height
    };
    Point::normalized(
        after.x + relative_x * after.width,
        after.y + relative_y * after.height,
    )
}

fn annotation_hit_test(
    annotation: &Annotation,
    object: AnnotationObject,
    point: Point,
    display_width: f32,
    display_height: f32,
    display_brush: f32,
) -> bool {
    const HIT_TOLERANCE_PX: f32 = 8.0;
    let point_x = point.x * display_width;
    let point_y = point.y * display_height;
    let left = object.x * display_width;
    let right = (object.x + object.width) * display_width;
    let top = object.y * display_height;
    let bottom = (object.y + object.height) * display_height;
    if point_x < left - HIT_TOLERANCE_PX
        || point_x > right + HIT_TOLERANCE_PX
        || point_y < top - HIT_TOLERANCE_PX
        || point_y > bottom + HIT_TOLERANCE_PX
    {
        return false;
    }

    match annotation.tool {
        AnnotationTool::Arrow => {
            let start = (
                annotation.start.x * display_width,
                annotation.start.y * display_height,
            );
            let end = (
                annotation.end.x * display_width,
                annotation.end.y * display_height,
            );
            let geometry = arrow_geometry(start, end, display_brush);
            let tolerance = HIT_TOLERANCE_PX + display_brush;
            [
                (geometry.start, geometry.end),
                (geometry.end, geometry.left_wing),
                (geometry.end, geometry.right_wing),
            ]
            .into_iter()
            .any(|(start, end)| {
                point_to_segment_distance((point_x, point_y), start, end) <= tolerance
            })
        }
        AnnotationTool::Brush => {
            let AnnotationContent::Stroke(points) = &annotation.content else {
                return false;
            };
            let tolerance = HIT_TOLERANCE_PX + display_brush;
            if let [stroke_point] = points.as_ref() {
                let stroke_point = (
                    stroke_point.x * display_width,
                    stroke_point.y * display_height,
                );
                return (point_x - stroke_point.0).hypot(point_y - stroke_point.1) <= tolerance;
            }
            points.windows(2).any(|segment| {
                let start = (segment[0].x * display_width, segment[0].y * display_height);
                let end = (segment[1].x * display_width, segment[1].y * display_height);
                point_to_segment_distance((point_x, point_y), start, end) <= tolerance
            })
        }
        AnnotationTool::Step => {
            let center_x = f32::midpoint(left, right);
            let center_y = f32::midpoint(top, bottom);
            let radius_x = ((right - left) / 2.0 + HIT_TOLERANCE_PX).max(1.0);
            let radius_y = ((bottom - top) / 2.0 + HIT_TOLERANCE_PX).max(1.0);
            ((point_x - center_x) / radius_x).powi(2) + ((point_y - center_y) / radius_y).powi(2)
                <= 1.0
        }
        AnnotationTool::Rectangle
        | AnnotationTool::Highlight
        | AnnotationTool::Blur
        | AnnotationTool::Pixelate
        | AnnotationTool::Text => true,
    }
}

fn point_to_segment_distance(point: (f32, f32), start: (f32, f32), end: (f32, f32)) -> f32 {
    let segment_x = end.0 - start.0;
    let segment_y = end.1 - start.1;
    let length_squared = segment_x.mul_add(segment_x, segment_y * segment_y);
    if length_squared <= f32::EPSILON {
        return (point.0 - start.0).hypot(point.1 - start.1);
    }
    let projection = ((point.0 - start.0).mul_add(segment_x, (point.1 - start.1) * segment_y)
        / length_squared)
        .clamp(0.0, 1.0);
    let nearest_x = segment_x.mul_add(projection, start.0);
    let nearest_y = segment_y.mul_add(projection, start.1);
    (point.0 - nearest_x).hypot(point.1 - nearest_y)
}

fn prepare_brush_points(
    raw_points: &[(f32, f32)],
    selection: Selection,
    display_width: u32,
    display_height: u32,
) -> Vec<Point> {
    let input_stride = raw_points.len().div_ceil(MAX_BRUSH_POINTS * 2).max(1);
    let mut points = Vec::with_capacity(raw_points.len().min(MAX_BRUSH_POINTS * 2));
    for (index, &(x, y)) in raw_points.iter().enumerate() {
        if index % input_stride != 0 && index + 1 != raw_points.len() {
            continue;
        }
        let point = selection.clamp_point(x, y);
        let duplicate = points.last().is_some_and(|previous: &Point| {
            let delta_x = (previous.x - point.x) * dimension_as_f32(display_width);
            let delta_y = (previous.y - point.y) * dimension_as_f32(display_height);
            delta_x.hypot(delta_y) < 0.35
        });
        if !duplicate {
            points.push(point);
        }
    }
    if points.len() < 3 {
        return points;
    }
    let smoothed = smooth_brush_points(&points);
    let mut simplified = simplify_brush_points(&smoothed, display_width, display_height, 0.65);
    if simplified.len() > MAX_BRUSH_POINTS {
        simplified = evenly_sample_points(&simplified, MAX_BRUSH_POINTS);
    }
    simplified
}

fn smooth_brush_points(points: &[Point]) -> Vec<Point> {
    let [first, .., last] = points else {
        return points.to_vec();
    };
    let mut smoothed = Vec::with_capacity(points.len());
    smoothed.push(*first);
    for window in points.windows(3) {
        smoothed.push(Point::normalized(
            (window[0].x + window[1].x * 14.0 + window[2].x) / 16.0,
            (window[0].y + window[1].y * 14.0 + window[2].y) / 16.0,
        ));
    }
    smoothed.push(*last);
    smoothed
}

fn simplify_brush_points(
    points: &[Point],
    display_width: u32,
    display_height: u32,
    tolerance: f32,
) -> Vec<Point> {
    if points.len() < 3 {
        return points.to_vec();
    }
    let width = dimension_as_f32(display_width);
    let height = dimension_as_f32(display_height);
    let display_point = |point: Point| (point.x * width, point.y * height);
    let mut retained = vec![false; points.len()];
    retained[0] = true;
    retained[points.len() - 1] = true;
    let mut segments = vec![(0, points.len() - 1)];
    while let Some((start_index, end_index)) = segments.pop() {
        if end_index <= start_index + 1 {
            continue;
        }
        let start = display_point(points[start_index]);
        let end = display_point(points[end_index]);
        let candidate = (start_index + 1..end_index)
            .map(|index| {
                (
                    index,
                    point_to_segment_distance(display_point(points[index]), start, end),
                )
            })
            .max_by(|left, right| left.1.total_cmp(&right.1));
        let Some((index, distance)) = candidate else {
            continue;
        };
        if distance > tolerance {
            retained[index] = true;
            segments.push((start_index, index));
            segments.push((index, end_index));
        }
    }
    points
        .iter()
        .zip(retained)
        .filter_map(|(point, retained)| retained.then_some(*point))
        .collect()
}

fn evenly_sample_points(points: &[Point], maximum: usize) -> Vec<Point> {
    if points.len() <= maximum {
        return points.to_vec();
    }
    (0..maximum)
        .map(|index| {
            let source_index = index * (points.len() - 1) / (maximum - 1);
            points[source_index]
        })
        .collect()
}

fn stroke_bounds(points: &[Point]) -> Option<(Point, Point)> {
    let first = *points.first()?;
    let (left, top, right, bottom) = points.iter().skip(1).fold(
        (first.x, first.y, first.x, first.y),
        |(left, top, right, bottom), point| {
            (
                left.min(point.x),
                top.min(point.y),
                right.max(point.x),
                bottom.max(point.y),
            )
        },
    );
    Some((
        Point::normalized(left, top),
        Point::normalized(right, bottom),
    ))
}

fn stroke_pixel_bounds(
    points: &[(i32, i32)],
    image_width: u32,
    image_height: u32,
    brush: u32,
) -> Option<(u32, u32, u32, u32)> {
    let first = *points.first()?;
    let (minimum_x, minimum_y, maximum_x, maximum_y) = points.iter().skip(1).fold(
        (first.0, first.1, first.0, first.1),
        |(minimum_x, minimum_y, maximum_x, maximum_y), point| {
            (
                minimum_x.min(point.0),
                minimum_y.min(point.1),
                maximum_x.max(point.0),
                maximum_y.max(point.1),
            )
        },
    );
    let padding = i32::try_from(brush.saturating_add(1)).unwrap_or(i32::MAX);
    let image_right = i32::try_from(image_width.saturating_sub(1)).unwrap_or(i32::MAX);
    let image_bottom = i32::try_from(image_height.saturating_sub(1)).unwrap_or(i32::MAX);
    let left = u32::try_from(minimum_x.saturating_sub(padding).max(0)).ok()?;
    let top = u32::try_from(minimum_y.saturating_sub(padding).max(0)).ok()?;
    let right = u32::try_from(maximum_x.saturating_add(padding).min(image_right)).ok()?;
    let bottom = u32::try_from(maximum_y.saturating_add(padding).min(image_bottom)).ok()?;
    Some((left, top, right - left + 1, bottom - top + 1))
}

fn padded_object_pixel_bounds(
    object: AnnotationObject,
    image_width: u32,
    image_height: u32,
    padding: u32,
) -> (u32, u32, u32, u32) {
    let left = floor_pixel(object.x, image_width).saturating_sub(padding);
    let top = floor_pixel(object.y, image_height).saturating_sub(padding);
    let right = ceil_pixel(object.x + object.width, image_width)
        .saturating_add(padding)
        .min(image_width);
    let bottom = ceil_pixel(object.y + object.height, image_height)
        .saturating_add(padding)
        .min(image_height);
    (
        left,
        top,
        right.saturating_sub(left).max(1),
        bottom.saturating_sub(top).max(1),
    )
}

fn finite_positive(value: f32) -> f32 {
    if value.is_finite() && value > 0.0 {
        value
    } else {
        1.0
    }
}

fn ordered_float(left: f32, right: f32) -> (f32, f32) {
    (left.min(right), left.max(right))
}

fn crop_pixels(pixels: &RgbaImage, selection: Selection) -> RgbaImage {
    if selection == Selection::FULL {
        return pixels.clone();
    }
    let (x, y, width, height) = selection.pixel_bounds(pixels.width(), pixels.height());
    image::imageops::crop_imm(pixels, x, y, width, height).to_image()
}

fn import_preview_dimensions(width: u32, height: u32) -> (u32, u32) {
    let longest_edge = width.max(height);
    if longest_edge <= IMPORT_PREVIEW_MAX_EDGE {
        return (width, height);
    }

    let scale = |edge: u32| {
        let scaled = (u64::from(edge) * u64::from(IMPORT_PREVIEW_MAX_EDGE)
            + u64::from(longest_edge) / 2)
            / u64::from(longest_edge);
        u32::try_from(scaled)
            .unwrap_or(IMPORT_PREVIEW_MAX_EDGE)
            .max(1)
    };
    (scale(width), scale(height))
}

pub(crate) fn rgba_to_slint(pixels: &RgbaImage) -> Image {
    Image::from_rgba8(rgba_to_slint_buffer(pixels))
}

fn rgba_to_slint_buffer(pixels: &RgbaImage) -> SharedPixelBuffer<Rgba8Pixel> {
    SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        pixels.as_raw(),
        pixels.width(),
        pixels.height(),
    )
}

fn copy_pixels(pixels: RgbaImage) -> Result<()> {
    let width = usize::try_from(pixels.width()).context("screenshot width is unsupported")?;
    let height = usize::try_from(pixels.height()).context("screenshot height is unsupported")?;
    let mut clipboard =
        arboard::Clipboard::new().context("failed to connect to the desktop clipboard")?;
    clipboard
        .set_image(arboard::ImageData {
            width,
            height,
            bytes: Cow::Owned(pixels.into_raw()),
        })
        .context("failed to copy the screenshot image")
}

fn save_pixels(pixels: &RgbaImage, path: &Path) -> Result<()> {
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut file = tempfile::Builder::new()
        .prefix(".oksyd-screenshot-")
        .suffix(".png.tmp")
        .tempfile_in(parent)
        .with_context(|| format!("failed to open screenshot destination {}", path.display()))?;
    {
        let mut writer = BufWriter::new(file.as_file_mut());
        pixels
            .write_to(&mut writer, image::ImageFormat::Png)
            .with_context(|| format!("failed to encode screenshot {}", path.display()))?;
        writer
            .flush()
            .with_context(|| format!("failed to flush screenshot {}", path.display()))?;
    }
    file.as_file()
        .sync_all()
        .with_context(|| format!("failed to sync screenshot {}", path.display()))?;
    file.persist(path)
        .map(drop)
        .map_err(|error| error.error)
        .with_context(|| format!("failed to commit screenshot {}", path.display()))
}

fn finite_unit(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(0.0, 1.0)
    } else {
        0.0
    }
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the normalized input and dimension bound the result to the u32 pixel range"
)]
fn floor_pixel(normalized: f32, dimension: u32) -> u32 {
    pixel_edge(normalized, dimension).floor() as u32
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the normalized input and dimension bound the result to the u32 pixel range"
)]
fn ceil_pixel(normalized: f32, dimension: u32) -> u32 {
    pixel_edge(normalized, dimension).ceil() as u32
}

// Normalizing and adding a width can shift an integer edge by two f32
// rounding steps. Snap only that noise; real fractional edges round outward.
fn pixel_edge(normalized: f32, dimension: u32) -> f64 {
    let edge = f64::from(normalized) * f64::from(dimension);
    if (edge - edge.round()).abs() <= 2.0 * f64::from(f32::EPSILON) * f64::from(dimension) {
        edge.round()
    } else {
        edge
    }
}

fn render_annotation(pixels: &mut RgbaImage, annotation: &Annotation, render_scale: f32) {
    let start = pixel_point(annotation.start, pixels.width(), pixels.height());
    let end = pixel_point(annotation.end, pixels.width(), pixels.height());
    let brush = annotation.style.brush(pixels, render_scale);
    let color = annotation.style.rgba();
    match annotation.tool {
        AnnotationTool::Rectangle => {
            draw_rectangle(pixels, start, end, brush, color);
        }
        AnnotationTool::Arrow => {
            draw_arrow(pixels, start, end, brush, color);
        }
        AnnotationTool::Brush => {
            if let AnnotationContent::Stroke(points) = &annotation.content {
                let points = points
                    .iter()
                    .map(|point| pixel_point(*point, pixels.width(), pixels.height()))
                    .collect::<Vec<_>>();
                draw_brush_stroke(pixels, &points, brush, color);
            }
        }
        AnnotationTool::Highlight => {
            fill_highlight(pixels, start, end, color);
        }
        AnnotationTool::Blur => {
            blur_region(pixels, start, end, render_scale);
        }
        AnnotationTool::Pixelate => {
            pixelate_region(pixels, start, end, render_scale);
        }
        AnnotationTool::Step => {
            if let AnnotationContent::Step(number) = annotation.content {
                draw_step(pixels, end, number, color, render_scale);
            }
        }
        AnnotationTool::Text => {
            if let AnnotationContent::Text(text) = &annotation.content {
                draw_text_box(pixels, start, end, text, color, render_scale);
            }
        }
    }
}

fn pixel_point(point: Point, width: u32, height: u32) -> (i32, i32) {
    let max_x = i32::try_from(width.saturating_sub(1)).unwrap_or(i32::MAX);
    let max_y = i32::try_from(height.saturating_sub(1)).unwrap_or(i32::MAX);
    (
        normalized_to_coordinate(point.x, max_x),
        normalized_to_coordinate(point.y, max_y),
    )
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "the normalized input and i32 maximum bound the rounded coordinate to i32"
)]
fn normalized_to_coordinate(normalized: f32, maximum: i32) -> i32 {
    (f64::from(normalized) * f64::from(maximum)).round() as i32
}

fn draw_rectangle(
    pixels: &mut RgbaImage,
    start: (i32, i32),
    end: (i32, i32),
    brush: u32,
    color: Rgba<u8>,
) {
    let (left, right) = ordered(start.0, end.0);
    let (top, bottom) = ordered(start.1, end.1);
    draw_line(pixels, (left, top), (right, top), brush, color);
    draw_line(pixels, (right, top), (right, bottom), brush, color);
    draw_line(pixels, (right, bottom), (left, bottom), brush, color);
    draw_line(pixels, (left, bottom), (left, top), brush, color);
}

#[derive(Clone, Copy)]
struct ArrowGeometry {
    start: (f32, f32),
    end: (f32, f32),
    left_wing: (f32, f32),
    right_wing: (f32, f32),
}

fn arrow_geometry(start: (f32, f32), end: (f32, f32), brush: f32) -> ArrowGeometry {
    let delta_x = end.0 - start.0;
    let delta_y = end.1 - start.1;
    let length = delta_x.hypot(delta_y);
    if length <= f32::EPSILON {
        return ArrowGeometry {
            start,
            end,
            left_wing: end,
            right_wing: end,
        };
    }
    let unit_x = delta_x / length;
    let unit_y = delta_y / length;
    let head = (length * 0.22).clamp(brush * 4.0, brush * 9.0);
    let wing = head * 0.48;
    let base_x = end.0 - unit_x * head;
    let base_y = end.1 - unit_y * head;
    ArrowGeometry {
        start,
        end,
        left_wing: (base_x + unit_y * wing, base_y - unit_x * wing),
        right_wing: (base_x - unit_y * wing, base_y + unit_x * wing),
    }
}

fn draw_arrow(
    pixels: &mut RgbaImage,
    start: (i32, i32),
    end: (i32, i32),
    brush: u32,
    color: Rgba<u8>,
) {
    let geometry = arrow_geometry(
        (coordinate_as_f32(start.0), coordinate_as_f32(start.1)),
        (coordinate_as_f32(end.0), coordinate_as_f32(end.1)),
        dimension_as_f32(brush),
    );
    draw_line(pixels, start, end, brush, color);
    draw_line(
        pixels,
        end,
        (
            arrowhead_coordinate(geometry.left_wing.0),
            arrowhead_coordinate(geometry.left_wing.1),
        ),
        brush,
        color,
    );
    draw_line(
        pixels,
        end,
        (
            arrowhead_coordinate(geometry.right_wing.0),
            arrowhead_coordinate(geometry.right_wing.1),
        ),
        brush,
        color,
    );
}

#[allow(
    clippy::cast_possible_truncation,
    reason = "arrowhead points are derived from bounded image coordinates and clamped lengths"
)]
fn arrowhead_coordinate(value: f32) -> i32 {
    value.round() as i32
}

fn draw_line(
    pixels: &mut RgbaImage,
    start: (i32, i32),
    end: (i32, i32),
    brush: u32,
    color: Rgba<u8>,
) {
    let (mut x, mut y) = start;
    let delta_x = (end.0 - start.0).abs();
    let step_x = if start.0 < end.0 { 1 } else { -1 };
    let delta_y = -(end.1 - start.1).abs();
    let step_y = if start.1 < end.1 { 1 } else { -1 };
    let mut error = delta_x + delta_y;
    loop {
        draw_disc(pixels, x, y, brush, color);
        if (x, y) == end {
            break;
        }
        let doubled_error = error * 2;
        if doubled_error >= delta_y {
            error += delta_y;
            x += step_x;
        }
        if doubled_error <= delta_x {
            error += delta_x;
            y += step_y;
        }
    }
}

fn draw_brush_stroke(pixels: &mut RgbaImage, points: &[(i32, i32)], brush: u32, color: Rgba<u8>) {
    let Some(&first) = points.first() else {
        return;
    };
    draw_disc(pixels, first.0, first.1, brush, color);
    for segment in points.windows(2) {
        draw_line(pixels, segment[0], segment[1], brush, color);
    }
}

fn draw_disc(pixels: &mut RgbaImage, center_x: i32, center_y: i32, radius: u32, color: Rgba<u8>) {
    let radius = i32::try_from(radius).unwrap_or(i32::MAX);
    for y in center_y - radius..=center_y + radius {
        for x in center_x - radius..=center_x + radius {
            if (x - center_x).pow(2) + (y - center_y).pow(2) > radius.pow(2) {
                continue;
            }
            if let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y))
                && x < pixels.width()
                && y < pixels.height()
            {
                pixels.put_pixel(x, y, color);
            }
        }
    }
}

fn fill_highlight(pixels: &mut RgbaImage, start: (i32, i32), end: (i32, i32), color: Rgba<u8>) {
    let (left, right) = ordered(start.0, end.0);
    let (top, bottom) = ordered(start.1, end.1);
    let left = u32::try_from(left.max(0)).unwrap_or_default();
    let top = u32::try_from(top.max(0)).unwrap_or_default();
    let right = u32::try_from(right)
        .unwrap_or_default()
        .min(pixels.width().saturating_sub(1));
    let bottom = u32::try_from(bottom)
        .unwrap_or_default()
        .min(pixels.height().saturating_sub(1));
    for y in top..=bottom {
        for x in left..=right {
            let pixel = pixels.get_pixel_mut(x, y);
            blend(pixel, color, 0.32);
        }
    }
}

fn blur_region(pixels: &mut RgbaImage, start: (i32, i32), end: (i32, i32), render_scale: f32) {
    let (left, right) = ordered(start.0, end.0);
    let (top, bottom) = ordered(start.1, end.1);
    let left = u32::try_from(left.max(0))
        .unwrap_or_default()
        .min(pixels.width().saturating_sub(1));
    let top = u32::try_from(top.max(0))
        .unwrap_or_default()
        .min(pixels.height().saturating_sub(1));
    let right = u32::try_from(right)
        .unwrap_or_default()
        .clamp(left, pixels.width().saturating_sub(1));
    let bottom = u32::try_from(bottom)
        .unwrap_or_default()
        .clamp(top, pixels.height().saturating_sub(1));
    let width = right - left + 1;
    let height = bottom - top + 1;
    let region = image::imageops::crop_imm(pixels, left, top, width, height).to_image();
    let blur_size = u16::try_from(width.min(height)).unwrap_or(u16::MAX);
    let sigma = (f32::from(blur_size) / 28.0).max(3.0 * render_scale);
    let blurred = image::imageops::fast_blur(&region, sigma);
    image::imageops::replace(pixels, &blurred, i64::from(left), i64::from(top));
}

fn pixelate_region(pixels: &mut RgbaImage, start: (i32, i32), end: (i32, i32), render_scale: f32) {
    let (left, right) = ordered(start.0, end.0);
    let (top, bottom) = ordered(start.1, end.1);
    let left = u32::try_from(left.max(0))
        .unwrap_or_default()
        .min(pixels.width().saturating_sub(1));
    let top = u32::try_from(top.max(0))
        .unwrap_or_default()
        .min(pixels.height().saturating_sub(1));
    let right = u32::try_from(right)
        .unwrap_or_default()
        .clamp(left, pixels.width().saturating_sub(1));
    let bottom = u32::try_from(bottom)
        .unwrap_or_default()
        .clamp(top, pixels.height().saturating_sub(1));
    let width = right - left + 1;
    let height = bottom - top + 1;
    let block = scaled_pixels(
        dimension_as_f32(width.min(height)) / 24.0,
        6.0 * render_scale,
    );
    let reduced_width = width.div_ceil(block).max(1);
    let reduced_height = height.div_ceil(block).max(1);
    let region = image::imageops::crop_imm(pixels, left, top, width, height).to_image();
    let reduced = image::imageops::resize(
        &region,
        reduced_width,
        reduced_height,
        image::imageops::FilterType::Triangle,
    );
    let pixelated = image::imageops::resize(
        &reduced,
        width,
        height,
        image::imageops::FilterType::Nearest,
    );
    image::imageops::replace(pixels, &pixelated, i64::from(left), i64::from(top));
}

fn decode_qr_codes(pixels: &RgbaImage) -> Vec<String> {
    let grayscale = image::DynamicImage::ImageRgba8(pixels.clone()).into_luma8();
    let mut prepared = rqrr::PreparedImage::prepare(grayscale);
    let mut payloads = prepared
        .detect_grids()
        .into_iter()
        .filter_map(|grid| grid.decode().ok().map(|(_, payload)| payload))
        .filter(|payload| !payload.is_empty())
        .collect::<Vec<_>>();
    payloads.sort_unstable();
    payloads.dedup();
    payloads
}

fn recognize_text_locally(
    mut pixels: RgbaImage,
    cancellation: &OcrCancellationToken,
) -> Result<String> {
    if cancellation.is_cancelled() {
        bail!("Tesseract OCR was cancelled");
    }
    if pixels.width().max(pixels.height()) > OCR_MAX_EDGE {
        let longest = pixels.width().max(pixels.height());
        let scaled = |edge: u32| {
            u32::try_from((u64::from(edge) * u64::from(OCR_MAX_EDGE)) / u64::from(longest.max(1)))
                .unwrap_or(OCR_MAX_EDGE)
                .max(1)
        };
        pixels =
            image::imageops::thumbnail(&pixels, scaled(pixels.width()), scaled(pixels.height()));
    }
    let mut png = Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(pixels)
        .write_to(&mut png, image::ImageFormat::Png)
        .context("failed to encode the OCR input")?;
    if cancellation.is_cancelled() {
        bail!("Tesseract OCR was cancelled");
    }

    let mut output = Vec::new();
    let outcome = crate::process::run(
        Command::new("tesseract").args(["stdin", "stdout", "--psm", "6"]),
        Some(png.into_inner()),
        OCR_TIMEOUT,
        cancellation,
        |event| {
            if let crate::process::Event::Stdout(bytes) = event {
                if output.len().saturating_add(bytes.len()) as u64 > OCR_MAX_OUTPUT_BYTES {
                    bail!("Tesseract OCR returned too much text");
                }
                output.extend_from_slice(bytes);
            }
            Ok(())
        },
    )
    .context("failed to run Tesseract OCR")?;
    match outcome.termination {
        crate::process::Termination::Cancelled => bail!("Tesseract OCR was cancelled"),
        crate::process::Termination::TimedOut => bail!("Tesseract OCR timed out"),
        crate::process::Termination::Exited
            if !outcome.status.is_some_and(|status| status.success()) =>
        {
            bail!("Tesseract OCR exited unsuccessfully");
        }
        crate::process::Termination::Exited => {}
    }
    let text = String::from_utf8(output)
        .context("Tesseract OCR returned invalid UTF-8")?
        .trim()
        .to_owned();
    if text.is_empty() {
        bail!("Tesseract OCR found no text");
    }
    Ok(text)
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "the clamped alpha is deliberately quantized into the inclusive 0..=256 range"
)]
fn blend(destination: &mut Rgba<u8>, source: Rgba<u8>, alpha: f32) {
    let source_alpha = f32::from(source[3]) / 255.0 * alpha.clamp(0.0, 1.0);
    let destination_alpha = f32::from(destination[3]) / 255.0;
    let output_alpha = source_alpha + destination_alpha * (1.0 - source_alpha);
    if output_alpha <= f32::EPSILON {
        *destination = Rgba([0, 0, 0, 0]);
        return;
    }
    for channel in 0..3 {
        let source_channel = f32::from(source[channel]) / 255.0;
        let destination_channel = f32::from(destination[channel]) / 255.0;
        let output = (source_channel * source_alpha
            + destination_channel * destination_alpha * (1.0 - source_alpha))
            / output_alpha;
        destination[channel] = (output * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    destination[3] = (output_alpha * 255.0).round().clamp(0.0, 255.0) as u8;
}

fn render_scale(
    output_width: u32,
    output_height: u32,
    source_width: u32,
    source_height: u32,
) -> f32 {
    let width_scale = dimension_as_f32(output_width) / dimension_as_f32(source_width.max(1));
    let height_scale = dimension_as_f32(output_height) / dimension_as_f32(source_height.max(1));
    width_scale.min(height_scale).clamp(f32::MIN_POSITIVE, 1.0)
}

fn dimension_as_f32(dimension: u32) -> f32 {
    f32::from(u16::try_from(dimension).unwrap_or(u16::MAX))
}

fn coordinate_as_f32(coordinate: i32) -> f32 {
    f32::from(
        i16::try_from(coordinate).unwrap_or(if coordinate.is_negative() {
            i16::MIN
        } else {
            i16::MAX
        }),
    )
}

#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "render extents are finite, non-negative, and bounded by the decoded image limit"
)]
fn scaled_pixels(proportional: f32, minimum: f32) -> u32 {
    proportional.max(minimum).round().max(1.0) as u32
}

fn ordered(left: i32, right: i32) -> (i32, i32) {
    (left.min(right), left.max(right))
}

/// Prepares a single Portal capture. A desktop shortcut has no parent window.
///
/// This only registers the desktop identity, opens the Portal connection and
/// exports the native parent identifier. It does not request or capture any
/// screen pixels.
///
/// # Errors
///
/// Returns a categorized error when desktop integration is incomplete, the
/// Portal is unavailable, or the parent window cannot be exported.
#[cfg(all(unix, not(target_os = "macos")))]
pub async fn prepare_capture(
    parent: impl Into<Option<CaptureParent>>,
) -> Result<PreparedCapture, CaptureFailure> {
    use ashpd::desktop::screenshot::ScreenshotProxy;

    // Export first and release the native window before waiting on D-Bus.
    // Holding it longer would keep a dismissed Wayland launcher on screen.
    let identifier = match parent.into() {
        Some(parent) => Some(parent.identifier().await.ok_or_else(|| {
            CaptureFailure::new(
                CaptureFailureKind::PortalUnavailable,
                anyhow!("failed to export the screenshot parent window to the desktop portal"),
            )
        })?),
        None => None,
    };
    register_portal_identity().await?;
    let proxy = ScreenshotProxy::new().await.map_err(|error| {
        CaptureFailure::new(
            CaptureFailureKind::PortalUnavailable,
            anyhow::Error::new(error).context("failed to connect to the desktop screenshot portal"),
        )
    })?;
    Ok(PreparedCapture { proxy, identifier })
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
pub async fn prepare_capture(
    _parent: impl Into<Option<CaptureParent>>,
) -> Result<PreparedCapture, CaptureFailure> {
    Err(CaptureFailure::new(
        CaptureFailureKind::PortalUnavailable,
        anyhow!("screenshots are not supported on this platform yet"),
    ))
}

/// Captures a screenshot through the supported desktop security boundary.
///
/// `Ok(None)` means that the user cancelled the portal interaction.
///
/// # Errors
///
/// Returns an error when the portal is unavailable or its result cannot be
/// decoded.
#[cfg(all(unix, not(target_os = "macos")))]
pub async fn capture(
    prepared: PreparedCapture,
    target: CaptureTarget,
) -> Result<Option<ScreenshotDocument>, CaptureFailure> {
    use ashpd::{
        Error as PortalError,
        desktop::{
            ResponseError,
            screenshot::{AvailableTargets, ScreenshotOptions},
        },
    };

    let PreparedCapture { proxy, identifier } = prepared;
    // Area capture deliberately starts from a frozen full-screen image so
    // oksyd owns the crop interaction instead of invoking GNOME's region UI.
    let interactive = proxy.version() < 3 && target == CaptureTarget::Window;
    let mut options = ScreenshotOptions::default()
        .set_modal(identifier.is_some())
        .set_interactive(interactive);
    if proxy.version() >= 3 {
        let portal_target = match target {
            CaptureTarget::Screen | CaptureTarget::Area => AvailableTargets::SCREEN,
            CaptureTarget::Window => AvailableTargets::WINDOW,
        };
        options = options.set_target(portal_target);
    }

    let request = proxy
        .screenshot(identifier.as_ref(), options)
        .await
        .map_err(|error| {
            CaptureFailure::new(
                CaptureFailureKind::PortalUnavailable,
                anyhow::Error::new(error)
                    .context("failed to request a screenshot from the desktop portal"),
            )
        })?;
    let response = match request.response() {
        Ok(response) => response,
        Err(PortalError::Response(ResponseError::Cancelled)) => return Ok(None),
        Err(error) => {
            return Err(CaptureFailure::new(
                CaptureFailureKind::PermissionDenied,
                anyhow::Error::new(error).context("the desktop screenshot portal rejected capture"),
            ));
        }
    };
    let path = file_uri_to_path(response.uri().as_str())
        .map_err(|error| CaptureFailure::new(CaptureFailureKind::InvalidImage, error))?;
    let portal_image = std::mem::DropGuard::new(path, |path| remove_portal_image(&path));
    ScreenshotDocument::open(&portal_image)
        .map(Some)
        .map_err(|error| CaptureFailure::new(CaptureFailureKind::InvalidImage, error))
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
pub async fn capture(
    _prepared: PreparedCapture,
    _target: CaptureTarget,
) -> Result<Option<ScreenshotDocument>, CaptureFailure> {
    Err(CaptureFailure::new(
        CaptureFailureKind::PortalUnavailable,
        anyhow!("screenshots are not supported on this platform yet"),
    ))
}

#[cfg(all(unix, not(target_os = "macos")))]
async fn register_portal_identity() -> Result<(), CaptureFailure> {
    crate::platform::portal::ensure_host_app_registered()
        .await
        .map_err(|error| {
            CaptureFailure::new(
                CaptureFailureKind::DesktopIntegration,
                error.context("install the oksyd desktop integration before using screenshots"),
            )
        })
}

#[cfg(all(unix, not(target_os = "macos")))]
fn remove_portal_image(path: &Path) {
    if let Err(error) = std::fs::remove_file(path)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        crate::diagnostics::warn("screenshot temporary cleanup", &error.to_string());
    }
}

/// Opens the platform save dialog and returns a writable destination.
///
/// `Ok(None)` means that the user closed the dialog.
///
/// # Errors
///
/// Returns an error when the portal is unavailable or returns a non-file URI.
#[cfg(all(unix, not(target_os = "macos")))]
pub async fn choose_save_path(labels: &SaveDialogLabels) -> Result<Option<PathBuf>> {
    use ashpd::{
        Error as PortalError,
        desktop::{
            ResponseError,
            file_chooser::{FileFilter, SelectedFiles},
        },
    };

    let request = SelectedFiles::save_file()
        .title(labels.title.as_str())
        .accept_label(labels.accept.as_str())
        .current_name("oksyd-screenshot.png")
        .modal(false)
        .filter(
            FileFilter::new(&labels.png_filter)
                .mimetype("image/png")
                .glob("*.png"),
        )
        .send()
        .await
        .context("failed to open the desktop save dialog")?;
    let response = match request.response() {
        Ok(response) => response,
        Err(PortalError::Response(ResponseError::Cancelled)) => return Ok(None),
        Err(error) => return Err(error).context("the desktop save dialog failed"),
    };
    let uri = response
        .uris()
        .first()
        .ok_or_else(|| anyhow!("the desktop save dialog returned no destination"))?;
    file_uri_to_path(uri.as_str()).map(Some)
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
pub async fn choose_save_path(_labels: &SaveDialogLabels) -> Result<Option<PathBuf>> {
    bail!("saving screenshots is not supported on this platform yet")
}

fn file_uri_to_path(uri: &str) -> Result<PathBuf> {
    let url = url::Url::parse(uri).context("the desktop portal returned an invalid URI")?;
    url.to_file_path()
        .map_err(|()| anyhow!("the desktop portal returned a non-file URI: {uri}"))
}

#[cfg(test)]
mod tests {
    use std::{
        fs,
        time::{SystemTime, UNIX_EPOCH},
    };

    use image::{Rgba, RgbaImage};

    use super::{
        AnnotationContent, AnnotationStyle, AnnotationTool, MAX_ANNOTATIONS, MAX_BRUSH_POINTS,
        ScreenshotDocument, ScreenshotEditorDocument, Selection, blend, dimension_as_f32,
        floor_pixel, pixelate_region, step_radius,
    };

    #[test]
    fn image_limits_cover_the_expanded_rgba_pixels() {
        assert_eq!(
            super::checked_rgba_len(8192, 4096).unwrap(),
            super::MAX_IMAGE_ALLOCATION
        );
        assert!(super::checked_rgba_len(8192, 4097).is_err());
        assert!(super::checked_rgba_len(u32::MAX, u32::MAX).is_err());
        assert!(ScreenshotDocument::from_rgba(0, 1, &[]).is_err());
        assert!(ScreenshotDocument::from_rgba(1, 1, &[0; 3]).is_err());
        assert!(ScreenshotDocument::from_rgba(1, 1, &[0; 4]).is_ok());
    }

    #[test]
    fn selection_is_clamped_to_the_source() {
        let selection = Selection::normalized(0.8, 0.7, 0.8, 0.9).unwrap();
        assert!((selection.x - 0.8).abs() < f32::EPSILON);
        assert!((selection.y - 0.7).abs() < f32::EPSILON);
        assert!((selection.width - 0.2).abs() < 0.000_001);
        assert!((selection.height - 0.3).abs() < 0.000_001);
    }

    #[test]
    fn invalid_selections_never_fall_back_to_the_whole_image() {
        assert!(Selection::normalized(0.4, 0.4, 0.0, 0.0).is_none());
        assert!(Selection::normalized(f32::NAN, 0.0, 0.4, 0.4).is_none());
        assert!(Selection::normalized(1.1, 0.0, 0.4, 0.4).is_none());
    }

    #[test]
    fn integer_pixel_boundaries_survive_normalization() {
        let crop = Selection::normalized(0.3, 0.7, 0.1, 0.1).unwrap();
        assert_eq!(crop.pixel_bounds(1920, 1080), (576, 756, 192, 108));
        assert_eq!(crop.pixel_bounds(3840, 2160), (1152, 1512, 384, 216));
    }

    #[test]
    fn crop_uses_outward_pixel_rounding() {
        let pixels = RgbaImage::from_pixel(10, 8, Rgba([1, 2, 3, 255]));
        let document = ScreenshotDocument::from_pixels(pixels);
        let crop = document.crop(Selection::normalized(0.15, 0.2, 0.5, 0.5).unwrap());
        assert_eq!(crop.dimensions(), (6, 5));
    }

    #[test]
    fn file_uri_is_decoded_to_a_native_path() {
        assert_eq!(
            super::file_uri_to_path("file:///tmp/oksyd%20shot.png").unwrap(),
            std::path::PathBuf::from("/tmp/oksyd shot.png")
        );
    }

    #[test]
    fn png_export_commits_atomically_without_replacing_an_invalid_target() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "oksyd-screenshot-export-{}-{nonce}",
            std::process::id()
        ));
        fs::create_dir_all(&root).unwrap();
        let valid_target = root.join("capture.png");
        let invalid_target = root.join("existing-directory");
        fs::create_dir(&invalid_target).unwrap();
        let pixels = RgbaImage::from_pixel(3, 2, Rgba([8, 10, 12, 255]));
        let document = ScreenshotDocument::from_pixels(pixels.clone());

        document.save_png(Selection::FULL, &valid_target).unwrap();
        assert_eq!(image::open(&valid_target).unwrap().into_rgba8(), pixels);
        assert!(document.save_png(Selection::FULL, &invalid_target).is_err());
        assert!(invalid_target.is_dir());
        assert_eq!(fs::read_dir(&root).unwrap().count(), 2);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn annotations_are_non_destructive_and_support_undo_redo() {
        let pixels = RgbaImage::from_pixel(100, 80, Rgba([8, 10, 12, 255]));
        let source = ScreenshotDocument::from_pixels(pixels.clone());
        let mut editor = ScreenshotEditorDocument::new(source);

        assert!(editor.apply(AnnotationTool::Rectangle, 0.1, 0.1, 0.8, 0.7));
        assert_ne!(editor.crop(Selection::FULL), pixels);
        assert!(editor.can_undo());
        assert!(!editor.can_redo());

        assert!(editor.undo());
        assert_eq!(editor.crop(Selection::FULL), pixels);
        assert!(editor.can_redo());

        assert!(editor.redo());
        assert_ne!(editor.crop(Selection::FULL), pixels);
    }

    #[test]
    fn annotation_style_controls_color_and_weight() {
        let pixels = RgbaImage::from_pixel(120, 90, Rgba([8, 10, 12, 255]));
        let mut thin =
            ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels.clone()));
        let mut bold = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        assert!(thin.apply_styled(
            AnnotationTool::Rectangle,
            AnnotationStyle::from_ui(1, 0),
            0.1,
            0.1,
            0.8,
            0.7,
        ));
        assert!(bold.apply_styled(
            AnnotationTool::Rectangle,
            AnnotationStyle::from_ui(1, 2),
            0.1,
            0.1,
            0.8,
            0.7,
        ));

        let red_pixels = |image: &RgbaImage| {
            image
                .pixels()
                .filter(|pixel| **pixel == Rgba([255, 92, 108, 255]))
                .count()
        };
        assert!(red_pixels(&bold.crop(Selection::FULL)) > red_pixels(&thin.crop(Selection::FULL)));
    }

    #[test]
    fn brush_strokes_are_semantic_selectable_and_undoable() {
        let pixels = RgbaImage::from_pixel(400, 240, Rgba([8, 10, 12, 255]));
        let mut editor =
            ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels.clone()));
        let points = [
            (0.15, 0.25),
            (0.25, 0.18),
            (0.38, 0.34),
            (0.52, 0.62),
            (0.7, 0.42),
            (0.82, 0.58),
        ];
        assert!(editor.apply_brush_stroke(AnnotationStyle::from_ui(1, 1), &points));
        assert_ne!(editor.crop(Selection::FULL), pixels);
        assert!(editor.annotation_at(0.52, 0.62, 400.0, 240.0).is_some());
        assert!(editor.annotation_at(0.2, 0.6, 400.0, 240.0).is_none());

        let object = editor.last_annotation().unwrap();
        assert_eq!(object.tool, AnnotationTool::Brush.ui_index());
        assert!(object.supports_color);
        assert!(object.supports_weight);
        assert!(object.resizable);
        assert!(editor.undo());
        assert_eq!(editor.crop(Selection::FULL), pixels);
        assert!(editor.redo());
        assert!(editor.annotation_at(0.52, 0.62, 400.0, 240.0).is_some());
    }

    #[test]
    fn brush_preview_matches_the_committed_stroke_pixels() {
        let pixels = RgbaImage::from_pixel(480, 270, Rgba([8, 10, 12, 255]));
        let mut editor =
            ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels.clone()));
        let style = AnnotationStyle::from_ui(2, 2);
        let points = [
            (0.2, 0.25),
            (0.32, 0.16),
            (0.44, 0.38),
            (0.58, 0.7),
            (0.74, 0.48),
        ];
        let preview = editor.annotation_brush_preview(style, &points).unwrap();
        assert!(preview.pixels.width() < pixels.width());
        assert!(preview.pixels.height() < pixels.height());
        assert!(editor.apply_brush_stroke(style, &points));
        let committed = editor.slint_pixel_buffer();
        let left = floor_pixel(
            preview.x + 0.5 / dimension_as_f32(committed.width()),
            committed.width(),
        );
        let top = floor_pixel(
            preview.y + 0.5 / dimension_as_f32(committed.height()),
            committed.height(),
        );
        for (index, pixel) in preview.pixels.as_slice().iter().enumerate() {
            if pixel.a == 0 {
                continue;
            }
            let index = u32::try_from(index).unwrap();
            let x = left + index % preview.pixels.width();
            let y = top + index / preview.pixels.width();
            let committed_index = usize::try_from(y * committed.width() + x).unwrap();
            assert_eq!(committed.as_slice()[committed_index], *pixel);
        }
    }

    #[test]
    fn a_brush_click_creates_a_movable_dot_without_fake_resize_handles() {
        let pixels = RgbaImage::from_pixel(200, 120, Rgba([8, 10, 12, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        assert!(editor.apply_brush_stroke(AnnotationStyle::default(), &[(0.5, 0.5)]));
        let object = editor.last_annotation().unwrap();
        assert!(!object.resizable);
        assert!(editor.annotation_at(0.5, 0.5, 200.0, 120.0).is_some());
        assert!(editor.transform_annotation(
            object.index,
            object.x + 0.1,
            object.y + 0.1,
            object.width,
            object.height,
        ));
        assert!(editor.annotation_at(0.6, 0.6, 200.0, 120.0).is_some());
    }

    #[test]
    fn brush_input_is_simplified_and_bounded_before_history_storage() {
        let pixels = RgbaImage::from_pixel(1_000, 600, Rgba([8, 10, 12, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        let points = (0..20_000)
            .map(|index| {
                let x = f32::from(u16::try_from(index).unwrap()) / 19_999.0;
                let y = 0.5 + f32::from(u16::try_from(index % 7).unwrap()) / 10_000.0;
                (x, y)
            })
            .collect::<Vec<_>>();
        assert!(editor.apply_brush_stroke(AnnotationStyle::default(), &points));
        let AnnotationContent::Stroke(points) = &editor.annotations[0].content else {
            panic!("brush annotation did not store a stroke");
        };
        assert!(points.len() <= MAX_BRUSH_POINTS);
        assert!(points.len() < 1_000);
    }

    #[test]
    fn rollback_keeps_committed_pixels_and_history_without_sharing_the_writable_cache() {
        let source = ScreenshotDocument::from_pixels(RgbaImage::new(120, 90));
        let mut editor = ScreenshotEditorDocument::new(source);
        assert!(editor.apply(AnnotationTool::Rectangle, 0.1, 0.1, 0.4, 0.4));
        let first = editor.crop(editor.selection());
        let pixels = editor.preview().as_ptr();
        let mut checkpoint = editor.edit_checkpoint();
        assert!(checkpoint.preview.get().is_none());
        assert!(editor.apply(AnnotationTool::Arrow, 0.6, 0.6, 0.9, 0.9));
        assert_eq!(pixels, editor.preview().as_ptr());
        assert_ne!(editor.crop(editor.selection()), first);
        assert_eq!(checkpoint.crop(checkpoint.selection()), first);
        assert!(checkpoint.undo());
        assert!(checkpoint.redo());
        assert_eq!(checkpoint.crop(checkpoint.selection()), first);
    }

    #[test]
    fn annotations_can_be_selected_transformed_deleted_and_undone() {
        let pixels = RgbaImage::from_pixel(120, 90, Rgba([8, 10, 12, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        assert!(editor.apply(AnnotationTool::Rectangle, 0.1, 0.1, 0.4, 0.4));

        let object = editor.annotation_at(0.2, 0.2, 120.0, 90.0).unwrap();
        assert_eq!(object.index, 0);
        assert_eq!(editor.last_annotation(), Some(object));
        assert!(editor.transform_annotation(object.index, 0.5, 0.5, 0.3, 0.3));
        assert!(editor.annotation_at(0.6, 0.6, 120.0, 90.0).is_some());
        assert!(editor.annotation_at(0.2, 0.2, 120.0, 90.0).is_none());

        assert!(editor.delete_annotation(0));
        assert!(editor.annotation_at(0.6, 0.6, 120.0, 90.0).is_none());
        assert!(editor.undo());
        assert!(editor.annotation_at(0.6, 0.6, 120.0, 90.0).is_some());
        assert!(editor.undo());
        assert!(editor.annotation_at(0.2, 0.2, 120.0, 90.0).is_some());
    }

    #[test]
    fn initial_area_is_the_undo_boundary_but_later_resizes_are_reversible() {
        let pixels = RgbaImage::new(200, 120);
        let mut editor = ScreenshotEditorDocument::for_capture(
            ScreenshotDocument::from_pixels(pixels),
            super::CaptureTarget::Area,
        );
        let area = Selection::normalized(0.1, 0.1, 0.7, 0.7).unwrap();
        assert!(editor.commit_selection(area));
        assert!(!editor.can_undo());
        assert!(editor.apply(AnnotationTool::Arrow, 0.2, 0.2, 0.5, 0.5));
        assert!(editor.commit_selection(Selection::FULL));
        assert!(editor.undo());
        assert!(editor.undo());
        assert_eq!(editor.selection(), area);
        assert!(!editor.undo());
        assert!(editor.redo());
        assert_eq!(editor.selection(), area);
    }

    #[test]
    fn crop_and_annotation_share_one_chronological_history() {
        let pixels = RgbaImage::from_pixel(120, 90, Rgba([8, 10, 12, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        let crop = Selection::normalized(0.1, 0.1, 0.7, 0.7).unwrap();

        assert!(editor.commit_selection(crop));
        assert!(editor.apply(AnnotationTool::Rectangle, 0.2, 0.2, 0.5, 0.5));
        assert!(editor.next_undo_changes_pixels());

        assert!(editor.undo());
        assert_eq!(editor.selection(), crop);
        assert!(!editor.next_undo_changes_pixels());

        assert!(editor.undo());
        assert_eq!(editor.selection(), Selection::FULL);
        assert!(!editor.next_redo_changes_pixels());

        assert!(editor.redo());
        assert_eq!(editor.selection(), crop);
        assert!(editor.next_redo_changes_pixels());
    }

    #[test]
    fn resizing_an_annotation_to_fill_an_offset_crop_keeps_valid_bounds() {
        let pixels = RgbaImage::from_pixel(200, 120, Rgba([8, 10, 12, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        let crop = Selection::normalized(0.1, 0.1, 0.4, 0.4).unwrap();
        assert!(editor.commit_selection(crop));
        assert!(editor.apply(AnnotationTool::Rectangle, 0.15, 0.15, 0.3, 0.3));
        let original = editor.annotation(0).unwrap();
        assert!(editor.transform_annotation(0, 0.1, 0.1, 0.4, 0.4));
        let filled = editor.annotation(0).unwrap();
        assert_eq!(
            (filled.x, filled.y, filled.width, filled.height),
            crop.coordinates()
        );
        assert!(editor.undo());
        assert_eq!(editor.annotation(0), Some(original));
        assert!(editor.redo());
        assert_eq!(editor.annotation(0), Some(filled));
    }

    #[test]
    fn annotations_are_constrained_to_the_committed_crop() {
        let pixels = RgbaImage::from_pixel(200, 120, Rgba([8, 10, 12, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        let crop = Selection::normalized(0.2, 0.2, 0.5, 0.5).unwrap();
        assert!(editor.commit_selection(crop));

        assert!(editor.apply(AnnotationTool::Arrow, 0.0, 0.0, 1.0, 1.0));
        let object = editor.last_annotation().unwrap();
        assert!((object.x - 0.2).abs() < 0.000_001);
        assert!((object.y - 0.2).abs() < 0.000_001);
        assert!((object.width - 0.5).abs() < 0.000_001);
        assert!((object.height - 0.5).abs() < 0.000_001);

        assert!(editor.transform_annotation(0, 0.0, 0.0, 0.2, 0.2));
        let transformed = editor.last_annotation().unwrap();
        assert!((transformed.x - 0.2).abs() < 0.000_001);
        assert!((transformed.y - 0.2).abs() < 0.000_001);
    }

    #[test]
    fn arrow_hit_testing_follows_the_line_in_display_pixels() {
        let pixels = RgbaImage::from_pixel(200, 200, Rgba([8, 10, 12, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        assert!(editor.apply(AnnotationTool::Arrow, 0.1, 0.1, 0.9, 0.9));

        assert!(editor.annotation_at(0.5, 0.5, 200.0, 200.0).is_some());
        assert!(editor.annotation_at(0.15, 0.85, 200.0, 200.0).is_none());
    }

    #[test]
    fn arrow_wings_are_inside_the_selection_bounds_and_hit_target() {
        let pixels = RgbaImage::from_pixel(400, 200, Rgba([8, 10, 12, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        assert!(editor.apply(AnnotationTool::Arrow, 0.1, 0.5, 0.9, 0.5));

        let object = editor.last_annotation().unwrap();
        assert!(object.y < 0.45);
        assert!(object.y + object.height > 0.55);
        assert!(editor.annotation_at(0.81, 0.414, 400.0, 200.0).is_some());
    }

    #[test]
    fn step_bounds_use_the_same_scale_aware_radius_as_rendering() {
        assert_eq!(step_radius(1_920, 1_920, 0.8), 40);
        let pixels = RgbaImage::from_pixel(2_400, 2_400, Rgba([8, 10, 12, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        assert!(editor.apply(AnnotationTool::Step, 0.5, 0.5, 0.5, 0.5));

        let object = editor.last_annotation().unwrap();
        let expected_diameter = 80.0 / 1_920.0;
        assert!((object.width - expected_diameter).abs() < 0.000_001);
        assert!((object.height - expected_diameter).abs() < 0.000_001);
    }

    #[test]
    fn annotation_hit_tolerance_is_stable_in_display_pixels() {
        let pixels = RgbaImage::from_pixel(200, 200, Rgba([8, 10, 12, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        assert!(editor.apply(AnnotationTool::Rectangle, 0.1, 0.1, 0.9, 0.9));

        assert!(editor.annotation_at(0.5, 0.07, 200.0, 200.0).is_some());
        assert!(editor.annotation_at(0.5, 0.07, 1_000.0, 1_000.0).is_none());
    }

    #[test]
    fn loupe_uses_native_pixels_and_never_exposes_the_original_after_redaction() {
        let mut pixels = RgbaImage::new(3840, 80);
        let marker = Rgba([10, 20, 30, 255]);
        pixels.put_pixel(0, 0, marker);
        pixels.put_pixel(3839, 79, marker);
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        for (x, y) in [(0, 0), (3839, 79)] {
            let tile = editor.loupe_tile(x, y).unwrap();
            assert_eq!(tile.dimensions(), (17, 11));
            assert_eq!(*tile.get_pixel(8, 5), marker);
            assert_eq!(tile.pixels().filter(|pixel| **pixel == marker).count(), 1);
        }
        assert!(editor.loupe_tile(3840, 80).is_none());
        assert!(editor.apply(AnnotationTool::Pixelate, 0., 0., 0.5, 0.5));
        assert!(editor.loupe_tile(0, 0).is_none());
        assert!(editor.undo());
        assert_eq!(*editor.loupe_tile(0, 0).unwrap().get_pixel(8, 5), marker);
    }

    #[test]
    fn text_content_can_be_edited_and_undone() {
        let pixels = RgbaImage::from_pixel(240, 160, Rgba([8, 10, 12, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        assert!(editor.apply_text("Before", 0.1, 0.1, 0.7, 0.4));

        assert!(editor.edit_annotation_text(0, "After"));
        assert_eq!(editor.annotation_text(0), Some("After"));
        assert!(!editor.edit_annotation_text(0, "After"));

        assert!(editor.undo());
        assert_eq!(editor.annotation_text(0), Some("Before"));
    }

    #[test]
    fn transform_preview_separates_the_selected_layer() {
        let pixels = RgbaImage::from_pixel(240, 160, Rgba([8, 10, 12, 255]));
        let source = ScreenshotDocument::from_pixels(pixels.clone());
        let mut editor = ScreenshotEditorDocument::new(source);
        assert!(editor.apply(AnnotationTool::Rectangle, 0.2, 0.2, 0.7, 0.7));

        let preview = editor.annotation_drag_preview(0).unwrap();
        assert_eq!(preview.base.width(), pixels.width());
        assert_eq!(preview.base.height(), pixels.height());
        assert_ne!(preview.layer.width(), 0);
        assert_ne!(preview.layer.height(), 0);
        assert_eq!(preview.base.as_bytes(), pixels.as_raw());
    }

    #[test]
    fn transform_preview_preserves_transparency_and_later_layer_order() {
        let pixels = RgbaImage::from_pixel(320, 180, Rgba([8, 10, 12, 255]));
        let source = ScreenshotDocument::from_pixels(pixels.clone());
        let mut editor = ScreenshotEditorDocument::new(source);
        assert!(editor.apply_text("Move", 0.1, 0.1, 0.5, 0.35));
        assert!(editor.apply_styled(
            AnnotationTool::Rectangle,
            AnnotationStyle::from_ui(1, 1),
            0.55,
            0.45,
            0.9,
            0.85,
        ));

        let preview = editor.annotation_drag_preview(0).unwrap();
        assert!(preview.layer_visible);
        assert_eq!(preview.base.as_bytes(), pixels.as_raw());
        assert!(
            preview
                .layer
                .as_slice()
                .iter()
                .any(|pixel| pixel.a > 0 && pixel.a < 255)
        );
        assert!(
            preview
                .overlay
                .as_slice()
                .contains(&slint::Rgba8Pixel::new(255, 92, 108, 255))
        );
    }

    #[test]
    fn privacy_effects_use_an_honest_outline_only_transform_preview() {
        let pixels = RgbaImage::from_fn(320, 180, |x, y| {
            Rgba([
                u8::try_from(x % 255).unwrap(),
                u8::try_from(y % 255).unwrap(),
                u8::try_from((x + y) % 255).unwrap(),
                255,
            ])
        });
        let mut editor =
            ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels.clone()));
        assert!(editor.apply(AnnotationTool::Blur, 0.2, 0.2, 0.7, 0.7));

        let preview = editor.annotation_drag_preview(0).unwrap();
        assert!(!preview.layer_visible);
        assert_eq!(preview.base.as_bytes(), pixels.as_raw());
    }

    #[test]
    fn effect_draft_preview_matches_the_committed_pixels() {
        let pixels = RgbaImage::from_fn(320, 180, |x, y| {
            let checker = if (x / 8 + y / 8) % 2 == 0 { 36 } else { 196 };
            Rgba([
                checker,
                u8::try_from((x * 3 + y) % 255).unwrap(),
                u8::try_from((x + y * 2) % 255).unwrap(),
                255,
            ])
        });
        let editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels.clone()));
        let selection = Selection::normalized(0.2, 0.25, 0.55, 0.5).unwrap();
        let (x, y, width, height) =
            selection.pixel_bounds(editor.preview().width(), editor.preview().height());
        let original_region = image::imageops::crop_imm(&pixels, x, y, width, height).to_image();

        for tool in [AnnotationTool::Blur, AnnotationTool::Pixelate] {
            let draft = editor
                .annotation_effect_preview(tool, 0.2, 0.25, 0.75, 0.75)
                .unwrap();
            assert_eq!(draft.pixels.width(), width);
            assert_eq!(draft.pixels.height(), height);

            let mut committed = editor.clone();
            assert!(committed.apply(tool, 0.2, 0.25, 0.75, 0.75));
            let committed = committed.slint_pixel_buffer();
            let committed = RgbaImage::from_raw(
                committed.width(),
                committed.height(),
                committed.as_bytes().to_vec(),
            )
            .unwrap();
            let committed_region =
                image::imageops::crop_imm(&committed, x, y, width, height).to_image();
            assert_eq!(draft.pixels.as_bytes(), committed_region.as_raw());
            assert_ne!(draft.pixels.as_bytes(), original_region.as_raw());
        }
    }

    #[test]
    fn effect_draft_preview_rejects_placeholders_and_accidental_drags() {
        let pixels = RgbaImage::from_pixel(160, 90, Rgba([8, 10, 12, 255]));
        let editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));

        assert!(
            editor
                .annotation_effect_preview(AnnotationTool::Arrow, 0.1, 0.1, 0.8, 0.8)
                .is_none()
        );
        assert!(
            editor
                .annotation_effect_preview(AnnotationTool::Blur, 0.5, 0.5, 0.501, 0.501)
                .is_none()
        );
    }

    #[test]
    fn live_captures_keep_single_pixel_details_through_edits_and_png_export() {
        // Alternating one-pixel strokes expose resampling even on a solid
        // background with a few annotations.
        let pixels = RgbaImage::from_fn(3840, 128, |x, y| {
            let value = if (x + y) % 2 == 0 { 0 } else { 255 };
            Rgba([value, value, value, 255])
        });
        let source = ScreenshotDocument::from_pixels(pixels);
        let selection = Selection::normalized(0.25, 0.25, 0.5, 0.5).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("selection.png");
        for target in [
            super::CaptureTarget::Area,
            super::CaptureTarget::Screen,
            super::CaptureTarget::Window,
        ] {
            let mut editor = ScreenshotEditorDocument::for_capture(source.clone(), target);
            assert!(std::sync::Arc::ptr_eq(editor.preview(), &source.pixels));
            let initial = editor.slint_pixel_buffer();
            assert_eq!((initial.width(), initial.height()), (3840, 128));
            assert_eq!(initial.as_bytes(), source.pixels.as_raw());
            assert!(editor.commit_selection(selection));
            assert!(editor.apply(AnnotationTool::Arrow, 0.35, 0.4, 0.6, 0.55));
            let rendered = editor.render_full_resolution();
            assert_ne!(rendered, *source.pixels);
            assert_eq!(editor.slint_pixel_buffer().as_bytes(), rendered.as_raw());
            let expected = image::imageops::crop_imm(&rendered, 960, 32, 1920, 64).to_image();
            assert_eq!(editor.crop(selection), expected);
            editor.save_png(selection, &path).unwrap();
            assert_eq!(image::open(&path).unwrap().into_rgba8(), expected);
            assert!(editor.undo());
            assert!(std::sync::Arc::ptr_eq(editor.preview(), &source.pixels));
            assert_eq!(editor.slint_pixel_buffer().as_bytes(), initial.as_bytes());
        }
    }

    #[test]
    fn import_preview_is_bounded_without_reducing_export_resolution() {
        let pixels = RgbaImage::from_pixel(2_400, 1_350, Rgba([8, 10, 12, 255]));
        let mut editor =
            ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels.clone()));

        let preview = editor.slint_pixel_buffer();
        assert_eq!(preview.width(), 1_920);
        assert_eq!(preview.height(), 1_080);

        assert!(editor.apply(AnnotationTool::Arrow, 0.1, 0.1, 0.8, 0.7));
        let exported = editor.crop(Selection::FULL);
        assert_eq!(exported.dimensions(), pixels.dimensions());
        assert_ne!(exported, pixels);
    }

    #[test]
    fn redo_restores_the_incremental_preview_exactly() {
        let pixels = RgbaImage::from_pixel(320, 180, Rgba([8, 10, 12, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));

        assert!(editor.apply(AnnotationTool::Rectangle, 0.1, 0.1, 0.8, 0.7));
        assert!(editor.apply(AnnotationTool::Blur, 0.2, 0.2, 0.7, 0.6));
        let expected = editor.slint_pixel_buffer();

        assert!(editor.undo());
        assert!(editor.redo());
        let actual = editor.slint_pixel_buffer();

        assert_eq!(actual.width(), expected.width());
        assert_eq!(actual.height(), expected.height());
        assert_eq!(actual.as_bytes(), expected.as_bytes());
    }

    #[test]
    fn accidental_annotation_click_is_ignored() {
        let pixels = RgbaImage::from_pixel(20, 20, Rgba([0, 0, 0, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        assert!(!editor.apply(AnnotationTool::Arrow, 0.5, 0.5, 0.501, 0.501));
        assert!(!editor.can_undo());
    }

    #[test]
    fn pixelation_is_non_destructive_and_replayable() {
        let pixels = RgbaImage::from_fn(120, 80, |x, y| {
            Rgba([
                u8::try_from(x % 255).unwrap(),
                u8::try_from(y % 255).unwrap(),
                u8::try_from((x + y) % 255).unwrap(),
                255,
            ])
        });
        let mut editor =
            ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels.clone()));
        assert!(editor.apply(AnnotationTool::Pixelate, 0.1, 0.1, 0.9, 0.9));
        assert_ne!(editor.crop(Selection::FULL), pixels);
        assert!(editor.undo());
        assert_eq!(editor.crop(Selection::FULL), pixels);
        assert!(editor.redo());
        assert_ne!(editor.crop(Selection::FULL), pixels);
    }

    #[test]
    fn pixelation_strength_scales_with_preview_resolution() {
        let low = RgbaImage::from_fn(240, 240, |x, y| {
            Rgba([
                u8::try_from((x * 7 + y * 3) % 255).unwrap(),
                u8::try_from((x + y * 5) % 255).unwrap(),
                u8::try_from((x * 2 + y * 11) % 255).unwrap(),
                255,
            ])
        });
        let high = image::imageops::resize(&low, 960, 960, image::imageops::FilterType::Nearest);
        let mut low_effect = low;
        let mut high_effect = high;
        pixelate_region(&mut low_effect, (0, 0), (239, 239), 0.25);
        pixelate_region(&mut high_effect, (0, 0), (959, 959), 1.0);
        let high_downsampled =
            image::imageops::resize(&high_effect, 240, 240, image::imageops::FilterType::Nearest);

        let total_difference = low_effect
            .as_raw()
            .iter()
            .zip(high_downsampled.as_raw())
            .map(|(left, right)| u64::from(left.abs_diff(*right)))
            .sum::<u64>();
        let sample_count = u64::try_from(low_effect.as_raw().len()).unwrap();
        assert!(
            total_difference < sample_count,
            "mean channel difference exceeded one"
        );
    }

    #[test]
    fn alpha_blending_uses_source_over_on_transparent_layers() {
        let mut destination = Rgba([0, 0, 0, 0]);
        blend(&mut destination, Rgba([255, 92, 108, 255]), 0.5);
        assert_eq!(destination, Rgba([255, 92, 108, 128]));
    }

    #[test]
    fn annotation_history_is_bounded() {
        let pixels = RgbaImage::from_pixel(20, 20, Rgba([0, 0, 0, 255]));
        let mut editor = ScreenshotEditorDocument::new(ScreenshotDocument::from_pixels(pixels));
        for _ in 0..MAX_ANNOTATIONS {
            assert!(editor.apply(AnnotationTool::Rectangle, 0.1, 0.1, 0.8, 0.8));
        }
        assert!(!editor.apply(AnnotationTool::Rectangle, 0.2, 0.2, 0.7, 0.7));
    }
}
