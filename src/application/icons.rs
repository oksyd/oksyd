use std::{
    cell::RefCell,
    collections::{HashMap, VecDeque},
    fs,
    io::{BufRead, Read, Seek},
    path::{Path, PathBuf},
    time::SystemTime,
};

use image::{ImageFormat, ImageReader};
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

const MAX_CACHE_ENTRIES: usize = 1_024;
const MAX_ENCODED_FILE_SIZE: u64 = 16 * 1024 * 1024;
const MAX_DECODED_EDGE: u32 = 4_096;
const MAX_DECODED_ALLOCATION: u64 = 64 * 1024 * 1024;
const MAX_RENDERED_EDGE: u32 = 512;
const MAX_SAMPLES: usize = 128;

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    length: u64,
    modified: Option<SystemTime>,
}

struct CachedIcon {
    stamp: FileStamp,
    image: Image,
}

struct BitmapSample {
    source: Image,
    pixels: u32,
    image: Image,
}

thread_local! {
    static CACHE: RefCell<HashMap<PathBuf, CachedIcon>> = RefCell::new(HashMap::new());
    static SAMPLES: RefCell<VecDeque<BitmapSample>> = const { RefCell::new(VecDeque::new()) };
}

pub(super) fn load(path: Option<&Path>) -> Image {
    let Some(path) = path else {
        return Image::default();
    };
    let Some(stamp) = file_stamp(path) else {
        return Image::default();
    };
    if let Some(image) = CACHE.with_borrow(|cache| {
        cache
            .get(path)
            .filter(|entry| entry.stamp == stamp)
            .map(|entry| entry.image.clone())
    }) {
        return image;
    }

    let image = decode_path(path).unwrap_or_default();
    CACHE.with_borrow_mut(|cache| {
        if cache.len() >= MAX_CACHE_ENTRIES {
            cache.clear();
        }
        cache.insert(
            path.to_path_buf(),
            CachedIcon {
                stamp,
                image: image.clone(),
            },
        );
    });
    image
}

pub(super) fn is_bitmap(path: &Path) -> bool {
    path.extension()
        .is_some_and(|suffix| !suffix.eq_ignore_ascii_case("svg"))
}

// ListView drops off-screen rows. Reuse the last few screens' thumbnails on
// reverse scroll. Slint bitmap equality compares shared storage, so reloading
// a changed file invalidates its samples even if its dimensions didn't change.
pub(super) fn fit_bitmap(icon: Image, pixels: i32) -> Image {
    let size = icon.size();
    let edge = size.width.max(size.height);
    let Ok(target) = u32::try_from(pixels) else {
        return icon;
    };
    if target == 0 || edge <= target || edge > MAX_RENDERED_EDGE {
        return icon;
    }
    if let Some(image) = SAMPLES.with_borrow_mut(|samples| {
        let index = samples
            .iter()
            .position(|s| s.pixels == target && s.source == icon)?;
        let sample = samples.remove(index)?;
        let image = sample.image.clone();
        samples.push_front(sample);
        Some(image)
    }) {
        return image;
    }
    let Some(image) = sample_bitmap(&icon, target) else {
        return icon;
    };
    SAMPLES.with_borrow_mut(|samples| {
        if samples.len() == MAX_SAMPLES {
            samples.pop_back();
        }
        samples.push_front(BitmapSample {
            source: icon,
            pixels: target,
            image: image.clone(),
        });
    });
    image
}

fn sample_bitmap(icon: &Image, target: u32) -> Option<Image> {
    // Filter premultiplied channels so transparent edges don't bleed into the icon.
    // DynamicImage keeps the pixel loop in the optimized image crate even in dev.
    let data = icon.to_rgba8_premultiplied()?;
    let source = image::RgbaImage::from_raw(data.width(), data.height(), data.as_bytes().to_vec())?;
    let thumb = image::DynamicImage::ImageRgba8(source)
        .thumbnail(target, target)
        .into_rgba8();
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        thumb.as_raw(),
        thumb.width(),
        thumb.height(),
    );
    Some(Image::from_rgba8_premultiplied(buffer))
}

fn file_stamp(path: &Path) -> Option<FileStamp> {
    let metadata = fs::metadata(path).ok()?;
    (metadata.is_file() && (1..=MAX_ENCODED_FILE_SIZE).contains(&metadata.len())).then(|| {
        FileStamp {
            length: metadata.len(),
            modified: metadata.modified().ok(),
        }
    })
}

fn decode_path(path: &Path) -> Option<Image> {
    let extension = path.extension()?.to_str()?;
    if !is_bitmap(path) {
        return decode_svg_path(path);
    }
    let format = if extension.eq_ignore_ascii_case("png") {
        ImageFormat::Png
    } else if extension.eq_ignore_ascii_case("ico") {
        ImageFormat::Ico
    } else if extension.eq_ignore_ascii_case("jpg") || extension.eq_ignore_ascii_case("jpeg") {
        ImageFormat::Jpeg
    } else {
        return None;
    };
    decode_raster_path(path, format)
}

fn decode_svg_path(path: &Path) -> Option<Image> {
    let file = fs::File::open(path).ok()?;
    let mut source = Vec::new();
    file.take(MAX_ENCODED_FILE_SIZE + 1)
        .read_to_end(&mut source)
        .ok()?;
    if source.is_empty() || u64::try_from(source.len()).ok()? > MAX_ENCODED_FILE_SIZE {
        return None;
    }
    Image::load_from_svg_data(&source).ok()
}

fn decode_raster_path(path: &Path, format: ImageFormat) -> Option<Image> {
    let file = fs::File::open(path).ok()?;
    decode_raster(std::io::BufReader::new(file), format)
}

fn decode_raster<R: BufRead + Seek>(reader: R, format: ImageFormat) -> Option<Image> {
    let mut reader = ImageReader::with_format(reader, format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODED_EDGE);
    limits.max_image_height = Some(MAX_DECODED_EDGE);
    limits.max_alloc = Some(MAX_DECODED_ALLOCATION);
    reader.limits(limits);
    let pixels = reader.decode().ok()?.into_rgba8();
    if pixels.width() == 0 || pixels.height() == 0 {
        return None;
    }
    let pixels = if pixels.width() > MAX_RENDERED_EDGE || pixels.height() > MAX_RENDERED_EDGE {
        image::imageops::thumbnail(&pixels, MAX_RENDERED_EDGE, MAX_RENDERED_EDGE)
    } else {
        pixels
    };
    let buffer = SharedPixelBuffer::<Rgba8Pixel>::clone_from_slice(
        pixels.as_raw(),
        pixels.width(),
        pixels.height(),
    );
    Some(Image::from_rgba8(buffer))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use image::{ExtendedColorType, ImageEncoder, codecs::ico::IcoEncoder};

    use super::{decode_raster, load};

    #[test]
    fn bitmap_samples_are_shared_only_for_the_same_source_and_scale() {
        let bitmap = |value| {
            slint::Image::from_rgba8(
                slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    &[value, 0_u8, 0, 255].repeat(64),
                    8,
                    8,
                ),
            )
        };
        let source = bitmap(32);
        let small = super::fit_bitmap(source.clone(), 2);
        let large = super::fit_bitmap(source.clone(), 4);
        assert_eq!(large.size().width, 4);
        assert_eq!(super::fit_bitmap(source, 2), small);
        let changed = super::fit_bitmap(bitmap(96), 2);
        assert_eq!(changed.to_rgba8().unwrap().as_slice()[0].r, 96);
    }

    #[test]
    fn bitmap_sampling_preserves_aspect_and_alpha_at_device_size() {
        let source = slint::Image::from_rgba8(
            slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                &[255_u8, 0, 0, 255, 0, 0, 255, 0].repeat(4),
                4,
                2,
            ),
        );
        let sampled = super::fit_bitmap(source.clone(), 2);
        assert_eq!((sampled.size().width, sampled.size().height), (2, 1));
        for pixel in sampled.to_rgba8_premultiplied().unwrap().as_slice() {
            assert!(matches!(pixel.a, 127 | 128));
            assert_eq!((pixel.r, pixel.g, pixel.b), (pixel.a, 0, 0));
        }
        // Neither a scaled-up request nor an unlaid-out tile resamples.
        for size in [0, 4, 8] {
            assert_eq!(super::fit_bitmap(source.clone(), size), source);
        }
    }

    #[test]
    fn decodes_ico_into_a_slint_image() {
        let pixels = [
            0x13, 0x48, 0xdc, 0xff, 0xf8, 0xfa, 0xfc, 0xff, 0x05, 0x05, 0x05, 0xff, 0x8b, 0x91,
            0x9d, 0xff,
        ];
        let mut encoded = Vec::new();
        IcoEncoder::new(&mut encoded)
            .write_image(&pixels, 2, 2, ExtendedColorType::Rgba8)
            .unwrap();

        let image = decode_raster(Cursor::new(encoded), image::ImageFormat::Ico).unwrap();
        assert_eq!(image.size().width, 2);
        assert_eq!(image.size().height, 2);
    }

    #[test]
    fn loads_svg_without_using_slints_path_error_reporting() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("icon.svg");
        std::fs::write(
            &path,
            r#"<svg xmlns="http://www.w3.org/2000/svg" width="32" height="24"><rect width="32" height="24"/></svg>"#,
        )
        .unwrap();

        let image = load(Some(&path));
        assert_eq!(image.size().width, 32);
        assert_eq!(image.size().height, 24);
    }

    #[test]
    fn rejects_empty_and_malformed_svg_files() {
        let directory = tempfile::tempdir().unwrap();
        let empty = directory.path().join("empty.svg");
        let malformed = directory.path().join("malformed.svg");
        std::fs::write(&empty, []).unwrap();
        std::fs::write(&malformed, "this is not an svg").unwrap();

        assert_eq!(load(Some(&empty)).size().width, 0);
        assert_eq!(load(Some(&malformed)).size().width, 0);
    }
}
