#![cfg_attr(
    not(test),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented,
        clippy::print_stdout,
        clippy::print_stderr
    )
)]

use anyhow::{Context, Result};
use oksyd::{
    APP_ID,
    application::Controller,
    diagnostics,
    i18n::{self, LanguagePreference, NativeText, Preferences, native_text},
    platform::instance::{ActivationTarget, InstanceRole, SingleInstance},
    ui::{I18n, LauncherWindow, MainWindow, OksydTheme, ScreenshotEditorWindow, runtime},
};
use slint::ComponentHandle;
use std::{
    io::{self, Write},
    time::Duration,
};

#[derive(Clone, Copy)]
enum StartupMode {
    Main,
    Launcher,
    Clipboard,
    Background,
}

fn main() -> Result<()> {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--version" || arg == "-V")
    {
        writeln!(io::stdout().lock(), "oksyd {}", env!("CARGO_PKG_VERSION"))?;
        return Ok(());
    }
    diagnostics::run("desktop", start)
}

fn start() -> Result<()> {
    let (preferences, preferences_warning) =
        Preferences::load_resilient().context("failed to load preferences")?;
    i18n::record_resolved_language(preferences.language());
    if run_maintenance_command().context("maintenance command failed")? {
        if let Some(warning) = preferences_warning {
            diagnostics::warn("preferences", &format!("{warning:#}"));
        }
        return Ok(());
    }
    run_desktop(preferences, preferences_warning)
}

fn run_desktop(preferences: Preferences, preferences_warning: Option<anyhow::Error>) -> Result<()> {
    let initial_theme = preferences.theme().ui_index();
    let startup_mode = startup_mode();
    let requested_activation = match startup_mode {
        StartupMode::Main => Some(ActivationTarget::Main),
        StartupMode::Launcher => Some(ActivationTarget::Launcher),
        StartupMode::Clipboard => Some(ActivationTarget::Clipboard),
        StartupMode::Background => None,
    };
    let mut instance = match SingleInstance::acquire(APP_ID, requested_activation)
        .context("failed to acquire the desktop instance")?
    {
        InstanceRole::Primary(instance) => instance,
        InstanceRole::Secondary => {
            diagnostics::info("lifecycle", "secondary instance");
            return Ok(());
        }
    };
    diagnostics::info("lifecycle", "primary instance");

    let main_window =
        runtime::create_main_window().context("failed to create the oksyd application window")?;
    match preferences.language() {
        LanguagePreference::System => {
            i18n::record_resolved_language(LanguagePreference::System);
        }
        language => i18n::activate(language).context("failed to activate the language")?,
    }
    let launcher = LauncherWindow::new().context("failed to create the oksyd quick launcher")?;
    let screenshot_editor =
        ScreenshotEditorWindow::new().context("failed to create the oksyd screenshot editor")?;
    main_window.global::<OksydTheme>().set_mode(initial_theme);
    launcher.global::<OksydTheme>().set_mode(initial_theme);
    screenshot_editor
        .global::<OksydTheme>()
        .set_mode(initial_theme);
    #[cfg(all(unix, not(target_os = "macos")))]
    slint::set_xdg_app_id(APP_ID).context("failed to set the desktop application ID")?;

    instance
        .start_listener(&main_window, &launcher)
        .context("failed to start the instance listener")?;
    let controller = Controller::install(&main_window, &launcher, &screenshot_editor, preferences)
        .context("failed to initialize application services")?;
    report_preferences_warning(&main_window, preferences_warning);

    #[cfg(all(unix, not(target_os = "macos")))]
    let tray = match oksyd::platform::tray::TrayService::install(&main_window, &launcher) {
        Ok(tray) => Some(tray),
        Err(error) => {
            diagnostics::error("system tray setup", &format!("{error:#}"));
            main_window.set_tray_connected(false);
            main_window.set_tray_error(true);
            main_window.set_tray_status(main_window.global::<I18n>().invoke_tray_unavailable());
            None
        }
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    if let Some(refresh_tray) = tray
        .as_ref()
        .and_then(oksyd::platform::tray::TrayService::localization_refresher)
    {
        controller.set_language_change_hook(refresh_tray);
    }

    show_startup_window(startup_mode, &main_window, &launcher)?;
    diagnostics::info("lifecycle", "desktop event loop started");
    slint::run_event_loop_until_quit().context("the Slint event loop exited unexpectedly")?;

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let restart = main_window
        .global::<oksyd::ui::Updates>()
        .get_restart_requested();
    #[cfg(all(unix, not(target_os = "macos")))]
    drop(tray);
    drop(controller);
    drop((screenshot_editor, launcher, main_window));
    drop(instance);

    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    if restart {
        use std::{os::unix::process::CommandExt, process::Command};

        // Replace this process only after releasing its desktop services and
        // instance lock. The previous executable may already be unlinked.
        diagnostics::info("lifecycle", "restarting after update");
        return Err(Command::new("/usr/bin/oksyd").exec())
            .context("failed to restart oksyd after update");
    }
    Ok(())
}

fn report_preferences_warning(main: &MainWindow, warning: Option<anyhow::Error>) {
    let Some(warning) = warning else {
        return;
    };
    diagnostics::warn("preferences", &format!("{warning:#}"));
    main.invoke_present_status(main.global::<I18n>().invoke_preferences_recovered(), true);
}

fn show_startup_window(
    startup_mode: StartupMode,
    main_window: &MainWindow,
    launcher: &LauncherWindow,
) -> Result<()> {
    match startup_mode {
        StartupMode::Main => {
            main_window.invoke_prepare_entrance();
            main_window
                .show()
                .context("failed to show the oksyd application window")?;
            let weak = main_window.as_weak();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(main_window) = weak.upgrade() {
                    main_window.invoke_play_entrance();
                }
            });
        }
        StartupMode::Launcher => {
            launcher.invoke_reset_for_show();
            launcher.invoke_prepare_entrance();
            launcher
                .show()
                .context("failed to show the oksyd quick launcher")?;
            launcher.invoke_focus_search();
            let weak = launcher.as_weak();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(launcher) = weak.upgrade() {
                    launcher.invoke_play_entrance();
                }
            });
        }
        StartupMode::Clipboard => {
            let main = main_window.as_weak();
            slint::Timer::single_shot(Duration::ZERO, move || {
                if let Some(main) = main.upgrade() {
                    main.invoke_open_clipboard(true);
                }
            });
        }
        StartupMode::Background => {}
    }
    Ok(())
}

fn run_maintenance_command() -> Result<bool> {
    let mut output = io::stdout().lock();
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    #[cfg(all(unix, not(target_os = "macos")))]
    if arguments
        .iter()
        .any(|argument| argument == "--install-desktop-integration")
    {
        diagnostics::info("lifecycle", "maintenance: install desktop integration");
        let status = oksyd::platform::desktop_integration::install_for_current_build()?;
        writeln!(
            output,
            "{}",
            native_text(NativeText::DesktopIntegrationInstalled)
        )?;
        print_desktop_integration_status(&mut output, &status)?;
        return Ok(true);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if arguments
        .iter()
        .any(|argument| argument == "--desktop-integration-status")
    {
        diagnostics::info("lifecycle", "maintenance: inspect desktop integration");
        let status = oksyd::platform::desktop_integration::status()?;
        print_desktop_integration_status(&mut output, &status)?;
        return Ok(true);
    }
    if arguments
        .iter()
        .any(|argument| argument == "--install-firefox-integration")
    {
        diagnostics::info("lifecycle", "maintenance: install Firefox integration");
        let status = oksyd::passkeys::firefox::install_for_current_build()?;
        writeln!(
            output,
            "{}: {}",
            native_text(NativeText::FirefoxIntegrationInstalled),
            status.manifest_path.display()
        )?;
        writeln!(
            output,
            "{}: {}",
            native_text(NativeText::NativeHost),
            status.native_host_path.display()
        )?;
        return Ok(true);
    }
    if arguments
        .iter()
        .any(|argument| argument == "--firefox-integration-status")
    {
        diagnostics::info("lifecycle", "maintenance: inspect Firefox integration");
        let status = oksyd::passkeys::firefox::status()?;
        writeln!(
            output,
            "{}: {} ({})",
            native_text(NativeText::NativeHost),
            status.native_host_path.display(),
            if status.native_host_available {
                native_text(NativeText::Available)
            } else {
                native_text(NativeText::Unavailable)
            }
        )?;
        writeln!(
            output,
            "{}: {} ({})",
            native_text(NativeText::FirefoxManifest),
            status.manifest_path.display(),
            if status.manifest_installed {
                native_text(NativeText::Installed)
            } else {
                native_text(NativeText::MissingOrOutdated)
            }
        )?;
        return Ok(true);
    }
    Ok(false)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn print_desktop_integration_status(
    output: &mut impl Write,
    status: &oksyd::platform::desktop_integration::Status,
) -> io::Result<()> {
    let state = |current| {
        if current {
            native_text(NativeText::Installed)
        } else {
            native_text(NativeText::MissingOrOutdated)
        }
    };
    writeln!(
        output,
        "{}: {} ({})",
        native_text(NativeText::DesktopEntry),
        status.desktop_entry_path.display(),
        state(status.desktop_entry_current)
    )?;
    writeln!(
        output,
        "{}: {} ({})",
        native_text(NativeText::ApplicationIcon),
        status.icon_path.display(),
        state(status.icon_current)
    )
}

fn startup_mode() -> StartupMode {
    let mut mode = StartupMode::Main;
    for argument in std::env::args_os().skip(1) {
        if argument == "--background" {
            return StartupMode::Background;
        }
        if argument == "--launcher" {
            mode = StartupMode::Launcher;
        } else if argument == "--clipboard" {
            mode = StartupMode::Clipboard;
        }
    }
    mode
}
