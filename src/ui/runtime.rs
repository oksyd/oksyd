use std::{
    sync::atomic::{AtomicBool, Ordering},
    time::Duration,
};

use slint::ComponentHandle;

use super::{LauncherWindow, MainWindow};

/// Creates the main window for the desktop renderer.
///
/// # Errors
///
/// Returns the platform error if Slint cannot create the window.
pub fn create_main_window() -> Result<MainWindow, slint::PlatformError> {
    let window = MainWindow::new()?;
    // The default FemtoVG surface carries alpha. Winit's software renderer
    // uses XRGB on Wayland, unlike the RGBA buffers used by headless previews.
    let backend = std::env::var("SLINT_BACKEND").unwrap_or_default();
    window.set_opaque_surface(matches!(
        backend.to_ascii_lowercase().as_str(),
        "software" | "sw" | "winit-software" | "winit-sw"
    ));
    Ok(window)
}

// Screenshot capture and editing are exclusive application surfaces. Keeping
// the gate in the shared window runtime prevents every activation source
// (global shortcut, tray and second-process activation) from raising another
// oksyd window into a delayed capture or over an active editor.
static SCREENSHOT_EDITOR_ACTIVE: AtomicBool = AtomicBool::new(false);

pub(crate) fn set_screenshot_editor_active(active: bool) {
    SCREENSHOT_EDITOR_ACTIVE.store(active, Ordering::Release);
}

#[must_use]
pub(crate) fn screenshot_editor_active() -> bool {
    SCREENSHOT_EDITOR_ACTIVE.load(Ordering::Acquire)
}

pub(crate) fn show_launcher(ui: &LauncherWindow) {
    if screenshot_editor_active() {
        return;
    }
    ui.invoke_reset_for_show();
    show_prepared_launcher(ui);
    ui.invoke_focus_search();
}

pub(crate) fn show_prepared_launcher(ui: &LauncherWindow) {
    if screenshot_editor_active() {
        return;
    }
    if ui.window().is_minimized() {
        ui.window().set_minimized(false);
    }
    ui.invoke_prepare_entrance();
    let _ = ui.show();
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(ui) = weak.upgrade() {
            ui.invoke_play_entrance();
        }
    });
}

/// End the input session of a window that will be shown again.
pub(crate) fn hide_window(window: &slint::Window) {
    let was_visible = window.is_visible();
    if let Err(error) = window.hide() {
        crate::diagnostics::error("window hide", &error.to_string());
    } else if was_visible {
        // Wayland can destroy the surface without reporting focus loss. Reset
        // Slint *after* hiding so the next surface enables IME without asking
        // the old input context to commit unfinished text.
        window.dispatch_event(slint::platform::WindowEvent::WindowActiveChanged(false));
    }
}

pub(crate) fn hide_launcher(ui: &LauncherWindow) {
    if ui.get_close_blocked() {
        return;
    }
    ui.invoke_prepare_for_hide();
    hide_window(ui.window());
}

pub(crate) fn hide_main(ui: &MainWindow) {
    if ui.get_close_blocked() {
        return;
    }
    ui.invoke_prepare_for_hide();
    hide_window(ui.window());
}

pub(crate) fn toggle_launcher(ui: &LauncherWindow) {
    if screenshot_editor_active() || ui.get_close_blocked() {
        return;
    }
    if ui.window().is_visible() {
        ui.invoke_dismiss();
    } else {
        show_launcher(ui);
    }
}

pub(crate) fn toggle_launcher_from_weak(weak: &slint::Weak<LauncherWindow>) {
    if let Some(ui) = weak.upgrade() {
        toggle_launcher(&ui);
    }
}

pub(crate) fn queue_show_launcher(weak: &slint::Weak<LauncherWindow>) {
    let weak = weak.clone();
    let _ = weak.upgrade_in_event_loop(|ui| {
        show_launcher(&ui);
    });
}

pub(crate) fn show_main(ui: &MainWindow) {
    if screenshot_editor_active() {
        return;
    }
    ui.invoke_prepare_entrance();
    let _ = ui.show();
    let weak = ui.as_weak();
    slint::Timer::single_shot(Duration::ZERO, move || {
        if let Some(ui) = weak.upgrade() {
            ui.invoke_play_entrance();
        }
    });
}

pub(crate) fn queue_show_main_and_hide_launcher(
    main: &slint::Weak<MainWindow>,
    launcher: &slint::Weak<LauncherWindow>,
) {
    let main = main.clone();
    let launcher = launcher.clone();
    let _ = main.upgrade_in_event_loop(move |main| {
        if screenshot_editor_active() {
            return;
        }
        if let Some(launcher) = launcher.upgrade() {
            if launcher.get_close_blocked() {
                return;
            }
            hide_launcher(&launcher);
        }
        show_main(&main);
    });
}
