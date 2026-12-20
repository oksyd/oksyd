use anyhow::{Context, Result};
use oksyd::{
    APP_ID,
    application::Controller,
    diagnostics,
    i18n::{self, LanguagePreference, NativeText, Preferences, native_text},
    platform::{
        hotkey::HotkeyService,
        instance::{ActivationTarget, InstanceRole, SingleInstance},
    },
    ui::{I18n, LauncherWindow, MainWindow, OksydTheme, ScreenshotEditorWindow, runtime},
};
use slint::ComponentHandle;
use std::{cell::RefCell, rc::Rc, time::Duration};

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
        println!("oksyd {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if let Err(error) = diagnostics::init("desktop") {
        eprintln!("oksyd diagnostics initialization failed: {error:#}");
    }
    let (preferences, preferences_warning) = Preferences::load_resilient()?;
    i18n::record_resolved_language(preferences.language());
    if run_maintenance_command()? {
        if let Some(warning) = preferences_warning {
            diagnostics::warn("preferences", &format!("{warning:#}"));
        }
        return Ok(());
    }
    run_desktop(preferences, preferences_warning)
}

fn run_desktop(preferences: Preferences, preferences_warning: Option<anyhow::Error>) -> Result<()> {
    let initial_hotkey = preferences.shortcuts();
    let initial_theme = preferences.theme().ui_index();
    let startup_mode = startup_mode();
    let requested_activation = match startup_mode {
        StartupMode::Main => Some(ActivationTarget::Main),
        StartupMode::Launcher => Some(ActivationTarget::Launcher),
        StartupMode::Clipboard => Some(ActivationTarget::Clipboard),
        StartupMode::Background => None,
    };
    let mut instance = match SingleInstance::acquire(APP_ID, requested_activation)? {
        InstanceRole::Primary(instance) => instance,
        InstanceRole::Secondary => return Ok(()),
    };

    let main_window =
        runtime::create_main_window().context("failed to create the oksyd application window")?;
    match preferences.language() {
        LanguagePreference::System => {
            i18n::record_resolved_language(LanguagePreference::System);
        }
        language => i18n::activate(language)?,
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

    instance.start_listener(&main_window, &launcher)?;
    let controller = Controller::install(&main_window, &launcher, &screenshot_editor, preferences)?;
    report_preferences_warning(&main_window, preferences_warning);
    let hotkey = match HotkeyService::install(&main_window, &launcher, initial_hotkey) {
        Ok(hotkey) => hotkey,
        Err(error) => {
            diagnostics::error("global shortcut setup", &format!("{error:#}"));
            main_window.set_hotkey_error(true);
            main_window.set_clipboard_shortcut_error(true);
            main_window.set_hotkey_status(main_window.global::<I18n>().invoke_hotkey_unavailable());
            launcher
                .invoke_present_status(launcher.global::<I18n>().invoke_hotkey_unavailable(), true);
            HotkeyService::default()
        }
    };
    let hotkey = Rc::new(RefCell::new(hotkey));
    let hotkey_main = main_window.as_weak();
    let hotkey_launcher = launcher.as_weak();
    let hotkey_slot = Rc::clone(&hotkey);
    controller.set_hotkey_change_hook(Box::new(move |preference| {
        let main = hotkey_main
            .upgrade()
            .context("the main window is unavailable")?;
        let launcher = hotkey_launcher
            .upgrade()
            .context("the quick launcher is unavailable")?;
        hotkey_slot
            .borrow_mut()
            .replace(&main, &launcher, preference)
    }));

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
    slint::run_event_loop_until_quit().context("the Slint event loop exited unexpectedly")?;

    #[cfg(all(unix, not(target_os = "macos")))]
    drop(tray);
    drop(hotkey);
    drop(controller);
    drop(instance);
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
    let arguments = std::env::args_os().skip(1).collect::<Vec<_>>();
    #[cfg(all(unix, not(target_os = "macos")))]
    if arguments
        .iter()
        .any(|argument| argument == "--install-desktop-integration")
    {
        let status = oksyd::platform::desktop_integration::install_for_current_build()?;
        println!("{}", native_text(NativeText::DesktopIntegrationInstalled));
        print_desktop_integration_status(&status);
        return Ok(true);
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    if arguments
        .iter()
        .any(|argument| argument == "--desktop-integration-status")
    {
        let status = oksyd::platform::desktop_integration::status()?;
        print_desktop_integration_status(&status);
        return Ok(true);
    }
    if arguments
        .iter()
        .any(|argument| argument == "--install-firefox-integration")
    {
        let status = oksyd::passkeys::firefox::install_for_current_build()?;
        println!(
            "{}: {}",
            native_text(NativeText::FirefoxIntegrationInstalled),
            status.manifest_path.display()
        );
        println!(
            "{}: {}",
            native_text(NativeText::NativeHost),
            status.native_host_path.display()
        );
        return Ok(true);
    }
    if arguments
        .iter()
        .any(|argument| argument == "--firefox-integration-status")
    {
        let status = oksyd::passkeys::firefox::status()?;
        println!(
            "{}: {} ({})",
            native_text(NativeText::NativeHost),
            status.native_host_path.display(),
            if status.native_host_available {
                native_text(NativeText::Available)
            } else {
                native_text(NativeText::Unavailable)
            }
        );
        println!(
            "{}: {} ({})",
            native_text(NativeText::FirefoxManifest),
            status.manifest_path.display(),
            if status.manifest_installed {
                native_text(NativeText::Installed)
            } else {
                native_text(NativeText::MissingOrOutdated)
            }
        );
        return Ok(true);
    }
    Ok(false)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn print_desktop_integration_status(status: &oksyd::platform::desktop_integration::Status) {
    let state = |current| {
        if current {
            native_text(NativeText::Installed)
        } else {
            native_text(NativeText::MissingOrOutdated)
        }
    };
    println!(
        "{}: {} ({})",
        native_text(NativeText::DesktopEntry),
        status.desktop_entry_path.display(),
        state(status.desktop_entry_current)
    );
    println!(
        "{}: {} ({})",
        native_text(NativeText::ApplicationIcon),
        status.icon_path.display(),
        state(status.icon_current)
    );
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
