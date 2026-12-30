mod cli;
mod icon_export;
mod scenarios;

use cli::{Command, RenderAllCommand, RenderCommand};
use slint_snapshot::SnapshotRuntime;
use slint_snapshot::runtime::{ClockMode, RuntimeError};
use std::error::Error;
use std::path::{Path, PathBuf};

fn main() -> Result<(), Box<dyn Error>> {
    match cli::parse()? {
        Command::Help => print!("{}", cli::usage()),
        Command::List => {
            for scenario in scenarios::SCENARIOS {
                println!("{}", scenario.id());
            }
        }
        Command::Render(command) => render_one(command)?,
        Command::RenderAll(command) => render_all(command)?,
        Command::ExportIcons => {
            let runtime = preview_runtime()?;
            icon_export::export(&runtime, &assets_dir().join("hicolor"))?;
        }
    }
    Ok(())
}

fn preview_runtime() -> Result<SnapshotRuntime, RuntimeError> {
    // Built-in widgets animate even when the application's reduced motion is on.
    SnapshotRuntime::builder()
        .clock_mode(ClockMode::Manual)
        .build()
}

fn render_one(command: RenderCommand) -> Result<(), Box<dyn Error>> {
    let scenario = scenarios::find_scenario(&command.scenario).ok_or_else(|| {
        format!(
            "unknown scenario {:?}; run `{} list`",
            command.scenario,
            cli::RUNNER
        )
    })?;
    let output = command.output.unwrap_or_else(|| {
        let id = scenario.id();
        let name = match &command.element {
            Some(element) => format!("{id}--{}.png", element.replace(['/', '\\'], "_")),
            None => format!("{id}.png"),
        };
        default_output_root(command.locale.id(), command.theme.id()).join(name)
    });
    let runtime = preview_runtime()?;
    scenarios::initialize_locale(command.locale)?;
    scenarios::render_scenario(
        &runtime,
        scenario,
        command.theme.is_dark(),
        command.element.as_deref(),
    )?
    .write_png(&output)?;
    println!("{}", output.display());
    Ok(())
}

fn render_all(command: RenderAllCommand) -> Result<(), Box<dyn Error>> {
    let output_dir = command
        .output_dir
        .unwrap_or_else(|| default_output_root(command.locale.id(), command.theme.id()));
    let runtime = preview_runtime()?;
    scenarios::initialize_locale(command.locale)?;
    for scenario in scenarios::SCENARIOS {
        let output = output_dir.join(format!("{}.png", scenario.id()));
        scenarios::render_scenario(&runtime, scenario, command.theme.is_dark(), None)?
            .write_png(&output)?;
        println!("{}", output.display());
    }
    Ok(())
}

fn default_output_root(locale: &str, theme: &str) -> PathBuf {
    project_root()
        .join("target")
        .join("ui-previews")
        .join(locale)
        .join(theme)
}

fn assets_dir() -> PathBuf {
    project_root().join("resources/assets")
}

fn project_root() -> &'static Path {
    Path::new(env!("CARGO_MANIFEST_DIR"))
}

#[test]
fn preview_exports_a_scaled_png_with_transparency() -> Result<(), Box<dyn Error>> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("launcher.png");
    render_one(RenderCommand {
        scenario: "launcher-hidpi".into(),
        theme: cli::Theme::Light,
        locale: cli::Locale::English,
        element: None,
        output: Some(path.clone()),
    })?;
    let pixels = image::open(path)?.into_rgba8();
    assert_eq!(pixels.dimensions(), (1040, 640));
    assert_eq!(pixels[(0, 0)][3], 0);
    assert_eq!(pixels[(520, 320)][3], 255);
    Ok(())
}

#[test]
fn preview_crops_the_requested_control_at_the_scenario_scale() -> Result<(), Box<dyn Error>> {
    let runtime = preview_runtime()?;
    scenarios::initialize_locale(cli::Locale::English)?;
    let search = |id| {
        let scenario = scenarios::find_scenario(id).unwrap();
        scenarios::render_scenario(&runtime, scenario, false, Some("launcher-search"))
    };
    let normal = search("launcher")?;
    let hidpi = search("launcher-hidpi")?;
    assert_eq!(hidpi.height(), normal.height() * 2);
    assert!(hidpi.width() < 1040);
    let error = search("clipboard").unwrap_err().to_string();
    assert!(error.contains("launcher-search") && error.contains("clipboard-panel-search"));
    Ok(())
}
