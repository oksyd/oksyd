//! Shape and rasterize annotations at the target resolution for both preview and export.

use std::cell::RefCell;

use image::{Rgba, RgbaImage};
use parley::{
    Alignment, AlignmentOptions, FontContext, GenericFamily, Layout, LayoutContext, OverflowWrap,
    PositionedLayoutItem, StyleProperty,
};
use swash::{
    FontRef,
    scale::{Render, ScaleContext, Source, StrikeWith, image::Image},
    zeno::{Format, Vector},
};

use super::{blend, dimension_as_f32, draw_disc, ordered, scaled_pixels};

thread_local! {
    // Preview and export may run on different threads. Keep font discovery,
    // shaping scratch space and scaler caches off the hot path on each one.
    static TEXT: RefCell<TextRenderer> = RefCell::default();
}

#[derive(Default)]
struct TextRenderer {
    fonts: FontContext,
    layout: LayoutContext<()>,
    scale: ScaleContext,
    glyph: Image,
}

impl TextRenderer {
    fn shape(&mut self, text: &str, size: f32, width: Option<f32>) -> Layout<()> {
        let mut builder = self
            .layout
            .ranged_builder(&mut self.fonts, text, 1.0, false);
        builder.push_default(GenericFamily::SansSerif);
        builder.push_default(StyleProperty::FontSize(size));
        builder.push_default(OverflowWrap::Anywhere);
        let mut layout = builder.build(text);
        layout.break_all_lines(width);
        layout.align(Alignment::Start, AlignmentOptions::default());
        layout
    }

    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        reason = "glyph origins are bounded by the image dimensions"
    )]
    fn paint(
        &mut self,
        layout: &Layout<()>,
        target: &mut RgbaImage,
        origin: (f32, f32),
        color: Rgba<u8>,
        clip: Option<Bounds>,
    ) {
        let mut render = Render::new(&[
            Source::ColorBitmap(StrikeWith::BestFit),
            Source::Outline,
            Source::Bitmap(StrikeWith::BestFit),
        ]);
        render.format(Format::Alpha);
        for line in layout.lines() {
            let metrics = line.metrics();
            if clip.is_some_and(|bounds| {
                metrics.block_min_coord > 0.0
                    && origin.1 + metrics.block_max_coord > bounds.bottom as f32 + 1.0
            }) {
                break;
            }
            for item in line.items() {
                let PositionedLayoutItem::GlyphRun(glyphs) = item else {
                    continue;
                };
                let run = glyphs.run();
                let font = run.font();
                let Some(face) = FontRef::from_index(font.data.data(), font.index as usize) else {
                    continue;
                };
                let mut scaler = self
                    .scale
                    .builder_with_id(face, [font.data.id(), u64::from(font.index)])
                    .size(run.font_size())
                    .normalized_coords(run.normalized_coords().iter().map(|c| c.to_bits()))
                    .build();
                for glyph in glyphs.positioned_glyphs() {
                    let Ok(id) = u16::try_from(glyph.id) else {
                        continue;
                    };
                    let x = origin.0 + glyph.x;
                    let y = (origin.1 + glyph.y).round();
                    render.offset(Vector::new(x - x.floor(), 0.0));
                    self.glyph.clear();
                    if render.render_into(&mut scaler, id, &mut self.glyph) {
                        paint_glyph(
                            target,
                            &self.glyph,
                            (x.floor() as i32, y as i32),
                            color,
                            clip,
                        );
                    }
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
struct Bounds {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Bounds {
    fn contains(self, x: i32, y: i32) -> bool {
        (self.left..=self.right).contains(&x) && (self.top..=self.bottom).contains(&y)
    }
}

fn paint_glyph(
    target: &mut RgbaImage,
    glyph: &Image,
    origin: (i32, i32),
    color: Rgba<u8>,
    clip: Option<Bounds>,
) {
    let p = glyph.placement;
    if p.width == 0 {
        return;
    }
    let bitmap = glyph.content == swash::scale::image::Content::Color;
    let channels = if bitmap { 4 } else { 1 };
    let rows = glyph.data.chunks_exact(p.width as usize * channels);
    for (y, bytes) in (origin.1 - p.top..).zip(rows) {
        for (x, sample) in (origin.0 + p.left..).zip(bytes.chunks_exact(channels)) {
            if clip.is_some_and(|bounds| !bounds.contains(x, y)) {
                continue;
            }
            let (Ok(x), Ok(y)) = (u32::try_from(x), u32::try_from(y)) else {
                continue;
            };
            if let Some(pixel) = target.get_pixel_mut_checked(x, y) {
                if bitmap {
                    blend(
                        pixel,
                        Rgba([sample[0], sample[1], sample[2], sample[3]]),
                        1.0,
                    );
                } else {
                    blend(pixel, color, f32::from(sample[0]) / 255.0);
                }
            }
        }
    }
}

const MAX_ANNOTATION_TEXT_CHARS: usize = 160;

pub(super) fn sanitize_annotation_text(text: &str) -> String {
    text.chars()
        .filter(|character| !character.is_control() || *character == '\n')
        .take(MAX_ANNOTATION_TEXT_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

#[allow(
    clippy::cast_precision_loss,
    reason = "annotation raster coordinates and font sizes are bounded by image dimensions"
)]
pub(super) fn draw_step(
    pixels: &mut RgbaImage,
    anchor: (i32, i32),
    number: u16,
    color: Rgba<u8>,
    render_scale: f32,
) {
    let radius = step_radius(pixels.width(), pixels.height(), render_scale);
    draw_disc(pixels, anchor.0, anchor.1, radius, color);
    TEXT.with_borrow_mut(|renderer| {
        let text = number.to_string();
        let size = radius as f32 * 1.25;
        let mut layout = renderer.shape(&text, size, None);
        let available = radius as f32 * 1.65;
        if layout.width() > available {
            layout = renderer.shape(&text, size * available / layout.width(), None);
        }
        let origin = (
            anchor.0 as f32 - layout.width() / 2.0,
            anchor.1 as f32 - layout.height() / 2.0,
        );
        renderer.paint(&layout, pixels, origin, Rgba([16, 17, 24, 255]), None);
    });
}

pub(super) fn step_radius(width: u32, height: u32, render_scale: f32) -> u32 {
    scaled_pixels(
        dimension_as_f32(width.min(height)) / 48.0,
        14.0 * render_scale,
    )
}

// Reserve space for one line, not two. Increasing a box's height should
// reveal more lines without changing the size of an already fitting label.
fn label_size(short_edge: f32, inner_height: f32, scale: f32) -> f32 {
    (short_edge / 42.0)
        .min(inner_height / 1.45)
        .max(12.0 * scale)
}

#[allow(
    clippy::cast_precision_loss,
    reason = "text coordinates are bounded by the screenshot dimensions"
)]
pub(super) fn draw_text_box(
    pixels: &mut RgbaImage,
    start: (i32, i32),
    end: (i32, i32),
    text: &str,
    color: Rgba<u8>,
    render_scale: f32,
) {
    let (left, right) = ordered(start.0, end.0);
    let (top, bottom) = ordered(start.1, end.1);
    let width = (right - left).max(1) as f32;
    let height = (bottom - top).max(1) as f32;
    let short_edge = dimension_as_f32(pixels.width().min(pixels.height()));
    let padding = (short_edge / 360.0).max(3.0 * render_scale);
    let size = label_size(short_edge, height - padding * 2.0, render_scale);
    let clip = Bounds {
        left,
        top,
        right,
        bottom,
    };
    let origin = (left as f32 + padding, top as f32 + padding);
    TEXT.with_borrow_mut(|renderer| {
        let layout = renderer.shape(text, size, Some((width - padding * 2.0).max(1.0)));
        fill_translucent_rectangle(pixels, start, end, Rgba([16, 17, 24, 255]), 0.78);
        renderer.paint(&layout, pixels, origin, color, Some(clip));
    });
}

fn fill_translucent_rectangle(
    pixels: &mut RgbaImage,
    start: (i32, i32),
    end: (i32, i32),
    color: Rgba<u8>,
    alpha: f32,
) {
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
            blend(pixels.get_pixel_mut(x, y), color, alpha);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn label_size_is_stable_across_lines_and_preview_scales() {
        let size = label_size(900.0, 32.0, 1.0);
        assert!((size - label_size(900.0, 64.0, 1.0)).abs() < 0.01);
        assert!((size - 2.0 * label_size(450.0, 16.0, 0.5)).abs() < 0.01);
    }

    #[test]
    fn missing_system_fonts_leave_the_target_untouched() {
        use parley::fontique::{Collection, CollectionOptions, SourceCache};

        let mut renderer = TextRenderer {
            fonts: FontContext {
                collection: Collection::new(CollectionOptions {
                    system_fonts: false,
                    ..Default::default()
                }),
                source_cache: SourceCache::default(),
            },
            ..Default::default()
        };
        let layout = renderer.shape("No fonts", 16.0, Some(80.0));
        let mut target = RgbaImage::new(80, 48);
        renderer.paint(&layout, &mut target, (0.0, 0.0), Rgba([255; 4]), None);
        assert!(target.as_raw().iter().all(|byte| *byte == 0));
    }

    #[test]
    fn step_numbers_fit_inside_the_marker() {
        let background = Rgba([255, 218, 92, 255]);
        for number in [1, 10, 256] {
            let mut image = RgbaImage::new(64, 64);
            draw_step(&mut image, (32, 32), number, background, 1.0);
            for (x, y, pixel) in image.enumerate_pixels() {
                if x.abs_diff(32).pow(2) + y.abs_diff(32).pow(2) > 14 * 14 {
                    assert_eq!(pixel[3], 0, "step {number} leaked at {x},{y}");
                }
            }
        }
    }

    #[test]
    fn label_ink_is_confined_even_for_boxes_smaller_than_a_glyph() {
        let background = Rgba([90, 100, 120, 255]);
        let mut image = RgbaImage::from_pixel(100, 80, background);
        draw_text_box(&mut image, (40, 30), (45, 36), "Wide", Rgba([255; 4]), 1.0);
        for (x, y, pixel) in image.enumerate_pixels() {
            if !(40..=45).contains(&x) || !(30..=36).contains(&y) {
                assert_eq!(*pixel, background);
            }
        }
    }

    #[test]
    fn cjk_font_collections_render_distinct_glyphs_when_installed() {
        // The headless test host may have no desktop fonts at all.
        if !std::path::Path::new("/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc").is_file()
        {
            return;
        }
        let render = |text: &str| {
            let mut image = RgbaImage::new(640, 480);
            draw_text_box(&mut image, (10, 10), (115, 80), text, Rgba([255; 4]), 1.0);
            image
        };
        assert_ne!(render("\u{7532}"), render("\u{4e59}"));
    }
}
