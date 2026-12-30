use std::error::Error;
use std::path::PathBuf;

pub(crate) const RUNNER: &str = "cargo run --example preview --";

#[must_use]
pub(crate) fn usage() -> String {
    format!(
        "\
Usage:
  {RUNNER} list
  {RUNNER} render <SCENARIO> [OPTIONS]
  {RUNNER} render-all [OPTIONS]
  {RUNNER} export-icons

Render options:
  --theme <light|dark>       Color theme (default: light)
  --locale <en|zh_CN|de_DE>  Bundled locale (default: en)
  --element <ID>             Capture the visible part of one control by accessible-id
  --output <PATH>            PNG path for one scenario

Render-all options:
  --theme <light|dark>       Color theme (default: light)
  --locale <en|zh_CN|de_DE>  Bundled locale (default: en)
  --output-dir <PATH>        Output directory
"
    )
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Theme {
    Light,
    Dark,
}

impl Theme {
    #[must_use]
    pub(crate) fn is_dark(self) -> bool {
        matches!(self, Self::Dark)
    }

    #[must_use]
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum Locale {
    English,
    SimplifiedChinese,
    German,
}

impl Locale {
    #[must_use]
    pub(crate) fn id(self) -> &'static str {
        match self {
            Self::English => "en",
            Self::SimplifiedChinese => "zh_CN",
            Self::German => "de_DE",
        }
    }
}

pub(crate) struct RenderCommand {
    pub(crate) scenario: String,
    pub(crate) theme: Theme,
    pub(crate) locale: Locale,
    pub(crate) element: Option<String>,
    pub(crate) output: Option<PathBuf>,
}

pub(crate) struct RenderAllCommand {
    pub(crate) theme: Theme,
    pub(crate) locale: Locale,
    pub(crate) output_dir: Option<PathBuf>,
}

pub(crate) enum Command {
    Help,
    List,
    Render(RenderCommand),
    RenderAll(RenderAllCommand),
    ExportIcons,
}

/// Parses a command from the current process arguments.
///
/// # Errors
///
/// Returns an error when a command, option, theme, or locale is invalid or a
/// required value is missing.
pub(crate) fn parse() -> Result<Command, Box<dyn Error>> {
    parse_from(std::env::args().skip(1))
}

fn parse_from(arguments: impl IntoIterator<Item = String>) -> Result<Command, Box<dyn Error>> {
    let mut arguments = arguments.into_iter();
    let Some(command) = arguments.next() else {
        return Ok(Command::Help);
    };
    match command.as_str() {
        "help" | "--help" | "-h" => Ok(Command::Help),
        "list" => reject_trailing(arguments).map(|()| Command::List),
        "export-icons" => reject_trailing(arguments).map(|()| Command::ExportIcons),
        "render" => parse_render(arguments).map(Command::Render),
        "render-all" => parse_render_all(arguments).map(Command::RenderAll),
        _ => Err(format!("unknown command: {command}\n\n{}", usage()).into()),
    }
}

fn parse_render(
    mut arguments: impl Iterator<Item = String>,
) -> Result<RenderCommand, Box<dyn Error>> {
    let scenario = arguments
        .next()
        .ok_or("render requires a scenario; run the preview runner with `list`")?;
    let mut theme = Theme::Light;
    let mut locale = Locale::English;
    let mut element = None;
    let mut output = None;
    while let Some(option) = arguments.next() {
        match option.as_str() {
            "--theme" => theme = parse_theme(&next_value(&mut arguments, "--theme")?)?,
            "--locale" => locale = parse_locale(&next_value(&mut arguments, "--locale")?)?,
            "--element" => element = Some(next_value(&mut arguments, "--element")?),
            "--output" => output = Some(PathBuf::from(next_value(&mut arguments, "--output")?)),
            _ => return Err(format!("unknown render option: {option}").into()),
        }
    }
    Ok(RenderCommand {
        scenario,
        theme,
        locale,
        element,
        output,
    })
}

fn parse_render_all(
    mut arguments: impl Iterator<Item = String>,
) -> Result<RenderAllCommand, Box<dyn Error>> {
    let mut theme = Theme::Light;
    let mut locale = Locale::English;
    let mut output_dir = None;
    while let Some(option) = arguments.next() {
        match option.as_str() {
            "--theme" => theme = parse_theme(&next_value(&mut arguments, "--theme")?)?,
            "--locale" => locale = parse_locale(&next_value(&mut arguments, "--locale")?)?,
            "--output-dir" => {
                output_dir = Some(PathBuf::from(next_value(&mut arguments, "--output-dir")?));
            }
            _ => return Err(format!("unknown render-all option: {option}").into()),
        }
    }
    Ok(RenderAllCommand {
        theme,
        locale,
        output_dir,
    })
}

fn next_value(
    arguments: &mut impl Iterator<Item = String>,
    option: &str,
) -> Result<String, Box<dyn Error>> {
    arguments
        .next()
        .ok_or_else(|| format!("{option} requires a value").into())
}

fn parse_theme(value: &str) -> Result<Theme, Box<dyn Error>> {
    match value {
        "light" => Ok(Theme::Light),
        "dark" => Ok(Theme::Dark),
        _ => Err(format!("unsupported theme {value:?}; expected light or dark").into()),
    }
}

fn parse_locale(value: &str) -> Result<Locale, Box<dyn Error>> {
    match value {
        "en" => Ok(Locale::English),
        "zh_CN" => Ok(Locale::SimplifiedChinese),
        "de_DE" => Ok(Locale::German),
        _ => Err(format!("unsupported locale {value:?}; expected en, zh_CN, or de_DE").into()),
    }
}

fn reject_trailing(mut arguments: impl Iterator<Item = String>) -> Result<(), Box<dyn Error>> {
    if let Some(argument) = arguments.next() {
        Err(format!("unexpected argument: {argument}").into())
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{Command, Locale, Theme, parse_from};

    #[test]
    fn parses_a_named_render_request() {
        let command = parse_from(
            [
                "render",
                "main-apps",
                "--theme",
                "dark",
                "--locale",
                "zh_CN",
                "--element",
                "application-search",
                "--output",
                "/tmp/main.png",
            ]
            .map(str::to_owned),
        )
        .unwrap();
        let Command::Render(command) = command else {
            panic!("expected a render command");
        };
        assert_eq!(command.scenario, "main-apps");
        assert_eq!(command.theme, Theme::Dark);
        assert_eq!(command.locale, Locale::SimplifiedChinese);
        assert_eq!(command.element.as_deref(), Some("application-search"));
        assert_eq!(command.output.unwrap().to_string_lossy(), "/tmp/main.png");
    }

    #[test]
    fn parses_render_all_with_project_locales() {
        let command = parse_from(
            [
                "render-all",
                "--theme",
                "light",
                "--locale",
                "de_DE",
                "--output-dir",
                "/tmp/previews",
            ]
            .map(str::to_owned),
        )
        .unwrap();
        let Command::RenderAll(command) = command else {
            panic!("expected a render-all command");
        };
        assert_eq!(command.theme, Theme::Light);
        assert_eq!(command.locale, Locale::German);
        assert_eq!(
            command.output_dir.unwrap().to_string_lossy(),
            "/tmp/previews"
        );
    }

    #[test]
    fn rejects_unknown_options_locales_and_trailing_arguments() {
        assert!(parse_from(["render", "main-apps", "--unknown"].map(str::to_owned)).is_err());
        assert!(parse_from(["render", "main-apps", "--element"].map(str::to_owned)).is_err());
        assert!(
            parse_from(["render", "main-apps", "--locale", "fr_FR"].map(str::to_owned)).is_err()
        );
        assert!(parse_from(["list", "unexpected"].map(str::to_owned)).is_err());
        assert!(parse_from(["export-icons", "unexpected"].map(str::to_owned)).is_err());
    }
}
