use std::{
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::ensure;
use slint::ComponentHandle;

use super::UiHandles;
use crate::{
    i18n::Preferences,
    platform::{open, packagekit},
    process::CancellationToken,
    ui::{I18n, MainWindow, UpdateDelivery, UpdateProblem, UpdateStatus, Updates, runtime},
    updates::{self, Check, DownloadProgress, Failure, ManualReason, Release},
    worker::{self, RecoverLock},
};

const STARTUP_DELAY: Duration = Duration::from_secs(20);
const CHECK_INTERVAL: Duration = Duration::from_hours(24);

pub(super) fn wire(main: &MainWindow, windows: &UiHandles, preferences: &Arc<Mutex<Preferences>>) {
    let ui = main.global::<Updates>();
    wire_proxy(main, Arc::clone(preferences));
    let preferences = Arc::clone(preferences);
    ui.set_automatic(preferences.lock_recover().update_checks());
    let automatic = windows.clone();
    ui.on_set_automatic(move |enabled| {
        let Some(main) = automatic.main.upgrade() else {
            return;
        };
        let ui = main.global::<Updates>();
        let mut preferences = preferences.lock_recover();
        if let Err(error) = preferences.save_update_checks(enabled) {
            let previous = preferences.update_checks();
            drop(preferences);
            crate::diagnostics::error("update preference", &format!("{error:#}"));
            ui.set_automatic(previous);
            super::set_main_status(
                &main,
                main.global::<I18n>().invoke_setting_save_failed(),
                true,
            );
            return;
        }
        drop(preferences);
        ui.set_automatic(enabled);
        if enabled {
            check(&automatic, true);
        } else if ui.get_downloading() {
            ui.invoke_cancel();
        }
    });
    let manual = windows.clone();
    ui.on_check(move || check(&manual, false));
    let restart = windows.clone();
    ui.on_restart(move || request_restart(&restart));
    schedule(windows.clone(), STARTUP_DELAY);
}

fn wire_proxy(main: &MainWindow, preferences: Arc<Mutex<Preferences>>) {
    let ui = main.global::<Updates>();
    ui.set_proxy(preferences.lock_recover().update_proxy().into());
    ui.invoke_reset_proxy();
    let window = main.as_weak();
    ui.on_save_proxy(move |address| {
        let Some(main) = window.upgrade() else { return };
        let ui = main.global::<Updates>();
        if ui.get_busy() {
            return;
        }
        let mut preferences = preferences.lock_recover();
        if preferences.save_update_proxy(&address).is_err() {
            drop(preferences);
            if updates::proxy_address(&address).is_err() {
                ui.set_proxy_invalid(true);
            } else {
                super::set_main_status(
                    &main,
                    main.global::<I18n>().invoke_setting_save_failed(),
                    true,
                );
            }
            return;
        }
        let proxy = preferences.update_proxy().into();
        drop(preferences);
        ui.set_proxy(proxy);
        ui.invoke_reset_proxy();
        if ui.get_status() == UpdateStatus::Failed {
            ui.set_status(UpdateStatus::Idle);
        }
    });
}

fn schedule(windows: UiHandles, delay: Duration) {
    slint::Timer::single_shot(delay, move || {
        let Some(main) = windows.main.upgrade() else {
            return;
        };
        let ui = main.global::<Updates>();
        let initial = delay == STARTUP_DELAY;
        if ui.get_automatic()
            && (!initial || (ui.get_status() == UpdateStatus::Idle && !ui.get_available()))
        {
            check(&windows, true);
        }
        schedule(windows, CHECK_INTERVAL);
    });
}

fn check(windows: &UiHandles, automatic: bool) {
    let Some(main) = windows.main.upgrade() else {
        return;
    };
    let ui = main.global::<Updates>();
    if ui.get_busy() || ui.get_proxy_dirty() || ui.get_restart_pending() {
        return;
    }
    let previous = ui.get_status();
    let proxy = ui.get_proxy().to_string();
    ui.set_status(UpdateStatus::Checking);
    let windows = windows.clone();
    worker::run(
        "oksyd-update-check",
        move || updates::check(&proxy),
        move |result| {
            let Some(main) = windows.main.upgrade() else {
                return;
            };
            let ui = main.global::<Updates>();
            if automatic && !ui.get_automatic() {
                ui.set_status(previous);
                return;
            }
            match result {
                Ok(Check::Available(release)) => show_release(&main, &windows, release, false),
                Ok(Check::Ready(release)) => show_release(&main, &windows, release, true),
                Ok(outcome) => {
                    ui.set_version("".into());
                    ui.set_delivery(UpdateDelivery::Unknown);
                    ui.set_total_bytes(0);
                    ui.set_downloaded_bytes(0);
                    ui.set_status(if matches!(outcome, Check::Current) {
                        UpdateStatus::Current
                    } else {
                        UpdateStatus::Unpublished
                    });
                }
                Err(error) => {
                    let failure = Failure::from_error(&error);
                    crate::diagnostics::warn("update check", &failure.diagnostic(&error));
                    ui.set_status(if automatic || was_ready(previous) {
                        previous
                    } else {
                        show_problem(&ui, failure);
                        UpdateStatus::Failed
                    });
                }
            }
        },
    );
}

fn show_problem(ui: &Updates<'_>, failure: Failure) {
    ui.set_problem(match failure {
        Failure::Timeout
        | Failure::Interrupted {
            kind: std::io::ErrorKind::TimedOut,
            ..
        } => UpdateProblem::Timeout,
        Failure::Transport(_) => UpdateProblem::Network,
        Failure::Http(status) => {
            ui.set_http_status(i32::from(status));
            UpdateProblem::Http
        }
        Failure::RateLimited(_) => UpdateProblem::RateLimited,
        Failure::Redirect => UpdateProblem::Redirect,
        Failure::Interrupted { .. } => UpdateProblem::Interrupted,
        Failure::Size { .. } => UpdateProblem::Size,
        Failure::Checksum => UpdateProblem::Checksum,
        Failure::Cache(_) => UpdateProblem::Cache,
        Failure::Other(_) => UpdateProblem::Unknown,
    });
}

fn was_ready(status: UpdateStatus) -> bool {
    matches!(
        status,
        UpdateStatus::Ready | UpdateStatus::InstallFailed | UpdateStatus::InstallCancelled
    )
}

fn show_release(main: &MainWindow, windows: &UiHandles, release: Release, cached: bool) {
    let ui = main.global::<Updates>();
    ui.set_version(release.version.to_string().into());
    ui.set_problem(UpdateProblem::Unknown);
    ui.set_downloaded_bytes(0);
    ui.set_status(UpdateStatus::Idle);
    let window = main.as_weak();
    let page = release.page();
    ui.on_view_release(move || {
        if let Some(main) = window.upgrade() {
            open_release(&main, &page);
        }
    });
    match release.download_size() {
        Ok(bytes) => {
            ui.set_total_bytes(i32::try_from(bytes).unwrap_or(i32::MAX));
            ui.set_delivery(UpdateDelivery::InApp);
        }
        Err(reason) => {
            ui.set_total_bytes(0);
            ui.set_delivery(match reason {
                ManualReason::UnsupportedBuild => UpdateDelivery::UnsupportedBuild,
                ManualReason::MutableRelease => UpdateDelivery::MutableRelease,
                ManualReason::MissingPackage => UpdateDelivery::MissingPackage,
                ManualReason::InvalidPackage => UpdateDelivery::InvalidPackage,
                ManualReason::MissingDigest => UpdateDelivery::MissingDigest,
            });
            crate::diagnostics::info(
                "update",
                &format!(
                    "version {} requires manual download: {reason:?}",
                    release.version
                ),
            );
            return;
        }
    }
    let release = Arc::new(release);
    let pending = Arc::clone(&release);
    let window = main.as_weak();
    ui.on_download(move || {
        if let Some(main) = window.upgrade() {
            download(&main, Arc::clone(&pending));
        }
    });
    let prepared = Arc::clone(&release);
    let windows = windows.clone();
    ui.on_install(move || install(&windows, Arc::clone(&prepared)));
    if cached {
        ui.set_downloaded_bytes(ui.get_total_bytes());
        ui.set_status(UpdateStatus::Ready);
    } else if ui.get_automatic() {
        download(main, release);
    }
}

fn report_progress(ui: &Updates<'_>, event: DownloadProgress) {
    if !matches!(
        ui.get_status(),
        UpdateStatus::Preparing | UpdateStatus::Retrying | UpdateStatus::Downloading
    ) {
        return;
    }
    match event {
        DownloadProgress::Retrying(attempt) => {
            ui.set_attempt(i32::from(attempt));
            ui.set_downloaded_bytes(0);
            ui.set_status(UpdateStatus::Retrying);
        }
        DownloadProgress::Received(bytes) => {
            let received = i32::try_from(bytes).unwrap_or(i32::MAX);
            ui.set_downloaded_bytes(received.min(ui.get_total_bytes()));
            ui.set_status(UpdateStatus::Downloading);
        }
        DownloadProgress::Verifying => ui.set_status(UpdateStatus::Verifying),
    }
}

fn download(main: &MainWindow, release: Arc<Release>) {
    let ui = main.global::<Updates>();
    if ui.get_busy()
        || ui.get_proxy_dirty()
        || !ui.get_can_install()
        || ui.get_version() != release.version.to_string()
        || ui.get_ready_to_install()
        || ui.get_restart_pending()
    {
        return;
    }
    ui.set_downloaded_bytes(0);
    let proxy = ui.get_proxy().to_string();
    ui.set_problem(UpdateProblem::Unknown);
    ui.set_attempt(1);
    ui.set_status(UpdateStatus::Preparing);
    let cancellation = CancellationToken::new();
    let cancel = cancellation.clone();
    ui.on_cancel(move || cancel.cancel());
    let window = main.as_weak();
    let progress = window.clone();
    let token = cancellation.clone();
    worker::run(
        "oksyd-update-download",
        move || {
            release.prepare(&proxy, &token, |event| {
                ensure!(!token.is_cancelled(), "download cancelled");
                let transfer = token.clone();
                progress.upgrade_in_event_loop(move |main| {
                    if !transfer.is_cancelled() {
                        report_progress(&main.global::<Updates>(), event);
                    }
                })?;
                Ok(())
            })
        },
        move |result| {
            let Some(main) = window.upgrade() else { return };
            let ui = main.global::<Updates>();
            let cancelled = cancellation.is_cancelled();
            // Ignore any late UI events from this transfer, even after a retry.
            cancellation.cancel();
            match result {
                Ok(()) => {
                    ui.set_downloaded_bytes(ui.get_total_bytes());
                    ui.set_status(UpdateStatus::Ready);
                }
                Err(_) if cancelled => ui.set_status(UpdateStatus::DownloadCancelled),
                Err(error) => {
                    let failure = Failure::from_error(&error);
                    crate::diagnostics::warn(
                        "update download",
                        &format!(
                            "version {} attempt {} failed ({})",
                            ui.get_version(),
                            ui.get_attempt(),
                            failure.diagnostic(&error),
                        ),
                    );
                    show_problem(&ui, failure);
                    ui.set_status(UpdateStatus::DownloadFailed);
                }
            }
        },
    );
}

fn open_release(main: &MainWindow, page: &str) {
    let ui = main.global::<Updates>();
    if ui.get_busy() || !ui.get_available() || ui.get_restart_pending() {
        return;
    }
    let previous = ui.get_status();
    ui.set_status(UpdateStatus::Opening);
    let window = main.as_weak();
    let page = page.to_owned();
    worker::run(
        "oksyd-update-open",
        move || open::open(Path::new(&page)),
        move |result| {
            let Some(main) = window.upgrade() else { return };
            let ui = main.global::<Updates>();
            ui.set_status(previous);
            if result.is_err() {
                super::set_main_status(
                    &main,
                    main.global::<I18n>().invoke_update_open_failed(),
                    true,
                );
            }
        },
    );
}

fn install(windows: &UiHandles, release: Arc<Release>) {
    let Some(main) = windows.main.upgrade() else {
        return;
    };
    let ui = main.global::<Updates>();
    if !ui.get_ready_to_install()
        || ui.get_proxy_dirty()
        || main.get_close_blocked()
        || main.get_modal_visible()
        || ui.get_version() != release.version.to_string()
    {
        return;
    }
    ui.set_status(UpdateStatus::Installing);
    main.set_busy(true);
    let windows = windows.clone();
    worker::run(
        "oksyd-update-install",
        move || {
            let Ok(package) = release.verified_installer() else {
                crate::diagnostics::warn("update install", "could not stage a verified installer");
                return Ok(UpdateStatus::DownloadFailed);
            };
            match packagekit::install(&package, &release.version)? {
                packagekit::Outcome::Installed => Ok(UpdateStatus::RestartRequired),
                packagekit::Outcome::Cancelled => Ok(UpdateStatus::InstallCancelled),
            }
        },
        move |result| finish_install(&windows, result),
    );
}

fn finish_install(windows: &UiHandles, result: anyhow::Result<UpdateStatus>) {
    let Some(main) = windows.main.upgrade() else {
        return;
    };
    let ui = main.global::<Updates>();
    main.set_busy(false);
    let status = result.unwrap_or_else(|error| {
        crate::diagnostics::warn("update install", &format!("{error}"));
        UpdateStatus::InstallFailed
    });
    if status == UpdateStatus::DownloadFailed {
        ui.set_problem(UpdateProblem::CachedInstaller);
    }
    ui.set_status(status);
    if status == UpdateStatus::RestartRequired {
        request_restart(windows);
    }
}

fn request_restart(windows: &UiHandles) {
    let Some(main) = windows.main.upgrade() else {
        return;
    };
    let ui = main.global::<Updates>();
    if !ui.get_restart_pending() || ui.get_restart_requested() {
        return;
    }
    if ui.get_proxy_dirty()
        || main.get_close_blocked()
        || main.get_modal_visible()
        || runtime::screenshot_editor_active()
        || windows.launcher.upgrade().is_some_and(|launcher| {
            launcher.get_busy() || launcher.get_show_totp_form() || launcher.get_show_shell_output()
        })
        || windows
            .clipboard
            .upgrade()
            .is_some_and(|clipboard| clipboard.get_busy())
    {
        super::set_main_status(&main, main.global::<I18n>().invoke_restart_busy(), false);
        return;
    }
    ui.set_restart_requested(true);
    if let Err(error) = slint::quit_event_loop() {
        ui.set_restart_requested(false);
        crate::diagnostics::warn("update restart", &error.to_string());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::LauncherWindow;

    #[test]
    fn retry_resets_progress_and_failures_are_distinguishable() {
        let _runtime = slint_snapshot::SnapshotRuntime::new().unwrap();
        let main = MainWindow::new().unwrap();
        let ui = main.global::<Updates>();
        ui.set_total_bytes(100);
        ui.set_status(UpdateStatus::Preparing);
        report_progress(&ui, DownloadProgress::Received(42));
        report_progress(&ui, DownloadProgress::Retrying(2));
        assert!(ui.get_downloading() && ui.get_busy());
        assert_eq!(ui.get_progress(), 0);
        assert!(ui.get_detail().contains('2'));
        report_progress(&ui, DownloadProgress::Received(10));
        assert_eq!(ui.get_progress(), 10);
        ui.set_status(UpdateStatus::DownloadFailed);
        report_progress(&ui, DownloadProgress::Retrying(3));
        assert!(!ui.get_busy());
        show_problem(&ui, Failure::Http(502));
        assert!(ui.get_detail().contains("502"));
        show_problem(&ui, Failure::Checksum);
        assert!(ui.get_detail().contains("SHA-256"));
        ui.set_status(UpdateStatus::Failed);
        show_problem(&ui, Failure::RateLimited(403));
        assert!(ui.get_detail().contains("GitHub"));
    }

    #[test]
    fn release_metadata_drives_the_automatic_update_ui() {
        let _runtime = slint_snapshot::SnapshotRuntime::new().unwrap();
        let main = MainWindow::new().unwrap();
        let windows = UiHandles {
            main: main.as_weak(),
            launcher: slint::Weak::default(),
            clipboard: slint::Weak::default(),
            screenshot_editor: slint::Weak::default(),
        };
        let ui = main.global::<Updates>();
        ui.set_automatic(true);
        let release = |immutable| {
            let response = serde_json::json!({
                "tag_name": "0.1.9", "draft": false, "prerelease": false, "immutable": immutable,
                "assets": [{"name": "oksyd_0.1.9-1_amd64.deb", "state": "uploaded",
                    "size": 15_516_344, "digest": format!("sha256:{}", "ab".repeat(32))}]
            });
            let installed = semver::Version::new(0, 1, 8);
            let Check::Available(release) =
                updates::select(&serde_json::to_vec(&response).unwrap(), &installed, true).unwrap()
            else {
                panic!("expected a new release");
            };
            release
        };
        show_release(&main, &windows, release(true), true);
        assert!(ui.get_ready_to_install());
        assert_eq!(ui.get_progress(), 100);
        show_release(&main, &windows, release(false), false);
        assert_eq!(ui.get_delivery(), UpdateDelivery::MutableRelease);
        assert!(!ui.get_detail().is_empty());
        assert_eq!(ui.get_progress(), 0);
        ui.invoke_download();
        assert_eq!(ui.get_status(), UpdateStatus::Idle);
        assert!(!ui.get_can_install());
    }

    #[test]
    fn only_success_allows_restart_and_active_work_defers_it() {
        let _runtime = slint_snapshot::SnapshotRuntime::new().unwrap();
        let main = MainWindow::new().unwrap();
        let launcher = LauncherWindow::new().unwrap();
        let windows = UiHandles {
            main: main.as_weak(),
            launcher: launcher.as_weak(),
            clipboard: slint::Weak::default(),
            screenshot_editor: slint::Weak::default(),
        };
        let ui = main.global::<Updates>();
        ui.set_delivery(UpdateDelivery::InApp);
        for (result, status) in [
            (
                Err(anyhow::anyhow!("simulated failure")),
                UpdateStatus::InstallFailed,
            ),
            (
                Ok(UpdateStatus::InstallCancelled),
                UpdateStatus::InstallCancelled,
            ),
            (
                Ok(UpdateStatus::DownloadFailed),
                UpdateStatus::DownloadFailed,
            ),
        ] {
            main.set_busy(true);
            ui.set_status(UpdateStatus::Installing);
            finish_install(&windows, result);
            assert_eq!(ui.get_status(), status);
            if status == UpdateStatus::DownloadFailed {
                assert_eq!(ui.get_problem(), UpdateProblem::CachedInstaller);
            }
            assert!(!main.get_busy());
            assert!(!ui.get_restart_pending());
            assert!(!ui.get_restart_requested());
        }
        launcher.set_busy(true);
        main.set_busy(true);
        ui.set_status(UpdateStatus::Installing);
        finish_install(&windows, Ok(UpdateStatus::RestartRequired));
        assert!(ui.get_restart_pending());
        assert!(!ui.get_restart_requested());
        assert!(!main.get_busy());
        assert!(main.get_status_visible());
    }
}
