use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};

use anyhow::ensure;
use slint::ComponentHandle;

use crate::{
    i18n::Preferences,
    process::CancellationToken,
    ui::{I18n, MainWindow, UpdateStatus, Updates},
    updates::{self, Check, Release},
    worker::{self, RecoverLock},
};

const STARTUP_DELAY: Duration = Duration::from_secs(20);
const CHECK_INTERVAL: Duration = Duration::from_hours(24);

pub(super) fn wire(main: &MainWindow, preferences: &Arc<Mutex<Preferences>>) {
    let ui = main.global::<Updates>();
    wire_proxy(main, Arc::clone(preferences));
    let preferences = Arc::clone(preferences);
    ui.set_automatic(preferences.lock_recover().update_checks());
    let window = main.as_weak();
    ui.on_set_automatic(move |enabled| {
        let Some(main) = window.upgrade() else { return };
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
            check(&main, true);
        }
    });
    let window = main.as_weak();
    ui.on_check(move || {
        if let Some(main) = window.upgrade() {
            check(&main, false);
        }
    });
    schedule(main.as_weak(), STARTUP_DELAY);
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

fn schedule(window: slint::Weak<MainWindow>, delay: Duration) {
    slint::Timer::single_shot(delay, move || {
        let Some(main) = window.upgrade() else { return };
        let ui = main.global::<Updates>();
        let initial = delay == STARTUP_DELAY;
        if ui.get_automatic()
            && (!initial || (ui.get_status() == UpdateStatus::Idle && !ui.get_available()))
        {
            check(&main, true);
        }
        schedule(window, CHECK_INTERVAL);
    });
}

fn check(main: &MainWindow, automatic: bool) {
    let ui = main.global::<Updates>();
    if ui.get_busy() || ui.get_proxy_dirty() {
        return;
    }
    let previous = ui.get_status();
    let proxy = ui.get_proxy().to_string();
    ui.set_status(UpdateStatus::Checking);
    let window = main.as_weak();
    worker::run(
        "oksyd-update-check",
        move || updates::check(&proxy),
        move |result| {
            let Some(main) = window.upgrade() else { return };
            let ui = main.global::<Updates>();
            if automatic && !ui.get_automatic() {
                ui.set_status(previous);
                return;
            }
            match result {
                Ok(Check::Available(release)) => show_release(&main, release),
                Ok(outcome) => {
                    ui.set_version("".into());
                    ui.set_can_install(false);
                    ui.set_status(if matches!(outcome, Check::Current) {
                        UpdateStatus::Current
                    } else {
                        UpdateStatus::Unpublished
                    });
                }
                Err(error) => {
                    crate::diagnostics::warn("update check", &format!("{error}"));
                    ui.set_status(if automatic {
                        previous
                    } else {
                        UpdateStatus::Failed
                    });
                }
            }
        },
    );
}

fn show_release(main: &MainWindow, release: Release) {
    let ui = main.global::<Updates>();
    ui.set_version(release.version.to_string().into());
    ui.set_can_install(release.has_installer());
    ui.set_status(UpdateStatus::Idle);
    let window = main.as_weak();
    let page = release.page();
    ui.on_view_release(move || open(&window, PathBuf::from(&page), false));
    let window = main.as_weak();
    let release = Arc::new(release);
    ui.on_download(move || {
        if let Some(main) = window.upgrade() {
            download(&main, Arc::clone(&release));
        }
    });
}

fn download(main: &MainWindow, release: Arc<Release>) {
    let ui = main.global::<Updates>();
    if ui.get_busy() || ui.get_proxy_dirty() || !ui.get_can_install() {
        return;
    }
    ui.set_progress(0);
    let proxy = ui.get_proxy().to_string();
    ui.set_status(UpdateStatus::Downloading);
    let cancellation = CancellationToken::new();
    let cancel = cancellation.clone();
    ui.on_cancel(move || cancel.cancel());
    let window = main.as_weak();
    let progress = window.clone();
    let token = cancellation.clone();
    worker::run(
        "oksyd-update-download",
        move || {
            release.download(&proxy, |percent| {
                ensure!(!token.is_cancelled(), "download cancelled");
                progress.upgrade_in_event_loop(move |main| {
                    let ui = main.global::<Updates>();
                    if ui.get_status() == UpdateStatus::Downloading {
                        ui.set_progress(i32::from(percent));
                    }
                })?;
                Ok(())
            })
        },
        move |result| {
            let Some(main) = window.upgrade() else { return };
            let ui = main.global::<Updates>();
            if cancellation.is_cancelled() {
                ui.set_status(UpdateStatus::Idle);
                return;
            }
            if let Ok(path) = result {
                open(&main.as_weak(), path, true);
            } else {
                crate::diagnostics::warn("update download", "download or verification failed");
                ui.set_status(UpdateStatus::DownloadFailed);
            }
        },
    );
}

fn open(window: &slint::Weak<MainWindow>, target: PathBuf, installer: bool) {
    let Some(main) = window.upgrade() else { return };
    let ui = main.global::<Updates>();
    if !installer && (ui.get_busy() || !ui.get_available()) {
        return;
    }
    let previous = ui.get_status();
    ui.set_status(UpdateStatus::Opening);
    let window = window.clone();
    worker::run(
        "oksyd-update-open",
        move || {
            if installer {
                crate::platform::open::installer(&target)
            } else {
                crate::platform::open::open(&target)
            }
        },
        move |result| {
            let Some(main) = window.upgrade() else { return };
            let ui = main.global::<Updates>();
            if result.is_err() {
                ui.set_status(UpdateStatus::OpenFailed);
            } else if installer {
                ui.set_status(UpdateStatus::Opened);
            } else if previous == UpdateStatus::OpenFailed {
                ui.set_status(UpdateStatus::Idle);
            } else {
                ui.set_status(previous);
            }
        },
    );
}
