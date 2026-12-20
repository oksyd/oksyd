//! Reproducibly exports the checked-in hicolor raster icon set.
//!
//! Run `cargo run --example preview -- export-icons` after changing either
//! brand SVG.

use slint::{ComponentHandle, Image};
use slint_snapshot::SnapshotRuntime;
use std::error::Error;
use std::path::{Path, PathBuf};

slint::slint! {
    #[edition = "1.19"]
    export component IconSurface inherits Window {
        in property <image> source-image;
        in property <length> export-size: 512px;

        width: root.export-size;
        height: root.export-size;
        background: transparent;

        Image {
            width: parent.width;
            height: parent.height;
            source: root.source-image;
            image-fit: contain;
        }
    }
}

pub fn export(runtime: &SnapshotRuntime, output_root: &Path) -> Result<(), Box<dyn Error>> {
    let assets = crate::assets_dir();

    for size in [16_u16, 24, 32, 48, 64, 128, 256] {
        let source = if size <= 24 {
            assets.join("io.oksyd.Oksyd-small.svg")
        } else {
            assets.join("io.oksyd.Oksyd.svg")
        };
        let output = raster_path(output_root, size);
        export_icon(runtime, &source, &output, size)?;
        println!("{}", output.display());
    }
    Ok(())
}

fn raster_path(root: &Path, size: u16) -> PathBuf {
    root.join(format!("{size}x{size}"))
        .join("apps")
        .join("io.oksyd.Oksyd.png")
}

fn export_icon(
    runtime: &SnapshotRuntime,
    source: &Path,
    output: &Path,
    size: u16,
) -> Result<(), Box<dyn Error>> {
    let ui = IconSurface::new()?;
    ui.set_source_image(Image::load_from_path(source)?);
    ui.set_export_size(f32::from(size));
    let size = u32::from(size);
    runtime.set_size(ui.window(), (size, size), 1.0)?;
    runtime.render(ui.window())?.write_png(output)?;
    Ok(())
}

#[test]
fn exports_every_desktop_icon_size() -> Result<(), Box<dyn Error>> {
    let output = tempfile::tempdir()?;
    export(&crate::preview_runtime()?, output.path())?;
    for size in [16, 24, 32, 48, 64, 128, 256] {
        let path = output
            .path()
            .join(format!("{size}x{size}/apps/io.oksyd.Oksyd.png"));
        assert_eq!(image::image_dimensions(path)?, (size, size));
    }
    Ok(())
}
