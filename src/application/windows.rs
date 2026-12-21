use slint::ComponentHandle;

use crate::ui::{LauncherWindow, MainWindow, UpdateStatus, Updates, runtime};

pub(super) fn wire(main: &MainWindow, launcher: &LauncherWindow) {
    let weak = launcher.as_weak();
    launcher.on_dismiss(move || {
        if let Some(launcher) = weak.upgrade() {
            if launcher.get_close_blocked() {
                return;
            }
            if launcher.get_busy() {
                launcher.invoke_cancel_shell();
                launcher.invoke_cancel_sensitive_action();
            }
            launcher.set_busy(false);
            launcher.set_shell_output("".into());
            launcher.set_show_shell_output(false);
            runtime::hide_launcher(&launcher);
        }
    });

    let main_weak = main.as_weak();
    let launcher_weak = launcher.as_weak();
    launcher.on_open_main(move || {
        if let Some(launcher) = launcher_weak.upgrade() {
            if launcher.get_close_blocked() {
                return;
            }
            if launcher.get_busy() {
                launcher.invoke_cancel_shell();
                launcher.invoke_cancel_sensitive_action();
            }
            launcher.set_busy(false);
            launcher.set_shell_output("".into());
            launcher.set_show_shell_output(false);
            runtime::hide_launcher(&launcher);
        }
        if let Some(main) = main_weak.upgrade() {
            runtime::show_main(&main);
        }
    });

    let launcher_weak = launcher.as_weak();
    main.on_open_launcher(move || {
        if let Some(launcher) = launcher_weak.upgrade() {
            runtime::show_launcher(&launcher);
        }
    });

    let weak = main.as_weak();
    main.on_dismiss(move || {
        if let Some(main) = weak.upgrade() {
            if main.get_close_blocked() {
                return;
            }
            main.invoke_cancel_sensitive_action();
            runtime::hide_main(&main);
        }
    });

    wire_quit(main, launcher);
    let close_launcher = launcher.as_weak();
    launcher.window().on_close_requested(move || {
        if let Some(launcher) = close_launcher.upgrade() {
            if launcher.get_close_blocked() {
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            launcher.invoke_cancel_shell();
            launcher.invoke_cancel_sensitive_action();
            launcher.set_busy(false);
            launcher.set_shell_output("".into());
            launcher.set_show_shell_output(false);
            launcher.invoke_prepare_for_hide();
        }
        slint::CloseRequestResponse::HideWindow
    });
    let close_main = main.as_weak();
    main.window().on_close_requested(move || {
        if let Some(main) = close_main.upgrade() {
            if main.get_close_blocked() {
                return slint::CloseRequestResponse::KeepWindowShown;
            }
            main.invoke_cancel_sensitive_action();
            main.invoke_prepare_for_hide();
        }
        slint::CloseRequestResponse::HideWindow
    });
}

fn wire_quit(main: &MainWindow, launcher: &LauncherWindow) {
    let quit_main = main.as_weak();
    launcher.on_quit(move || {
        if let Some(main) = quit_main.upgrade() {
            main.invoke_quit();
        }
    });
    let quit_main = main.as_weak();
    let quit_launcher = launcher.as_weak();
    main.on_quit(move || {
        let Some(main) = quit_main.upgrade() else {
            return;
        };
        let launcher = quit_launcher.upgrade();
        if main.global::<Updates>().get_status() == UpdateStatus::Installing
            || main.get_close_blocked()
            || launcher
                .as_ref()
                .is_some_and(LauncherWindow::get_close_blocked)
        {
            return;
        }
        if let Some(launcher) = launcher {
            launcher.invoke_cancel_shell();
            launcher.invoke_cancel_sensitive_action();
        }
        main.invoke_cancel_sensitive_action();
        let _ = slint::quit_event_loop();
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, rc::Rc};

    #[test]
    fn installing_an_update_blocks_quit_from_both_windows() {
        let _runtime = slint_snapshot::SnapshotRuntime::new().unwrap();
        let main = MainWindow::new().unwrap();
        let launcher = LauncherWindow::new().unwrap();
        wire_quit(&main, &launcher);
        let cancelled = Rc::new(Cell::new(false));
        let observed = cancelled.clone();
        launcher.on_cancel_shell(move || observed.set(true));

        let updates = main.global::<Updates>();
        updates.set_status(UpdateStatus::Installing);
        main.invoke_quit();
        launcher.invoke_quit();
        assert!(!cancelled.get());

        updates.set_status(UpdateStatus::InstallCancelled);
        launcher.invoke_quit();
        assert!(cancelled.get());
        assert!(!updates.get_restart_requested());
    }
}
