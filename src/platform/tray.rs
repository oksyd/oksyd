use anyhow::{Context, Result};
use ksni::{
    TrayMethods,
    menu::{CheckmarkItem, StandardItem},
};
use slint::ComponentHandle;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::{
    i18n::{NativeText, native_text},
    ui::{ClipboardPrivacyAction, I18n, LauncherWindow, MainWindow, runtime},
};

pub struct TrayService {
    handle: Option<ksni::Handle<OksydTray>>,
}

impl TrayService {
    /// Registers an Ubuntu `StatusNotifierItem` with actions for both oksyd windows.
    ///
    /// # Errors
    ///
    /// Returns an error when the desktop D-Bus session cannot host the tray
    /// service. A missing tray host is tolerated because Ubuntu may start its
    /// `AppIndicator` extension after oksyd.
    pub fn install(main: &MainWindow, launcher: &LauncherWindow) -> Result<Self> {
        let watcher_offline = Arc::new(AtomicBool::new(false));
        let tray = OksydTray {
            main: main.as_weak(),
            launcher: launcher.as_weak(),
            privacy_active: main.get_privacy().active,
            watcher_offline: Arc::clone(&watcher_offline),
        };
        // The existing Slint windows don't consume XDG activation tokens.
        let service = tray
            .assume_sni_available(true)
            .xdg_token_timeout(std::time::Duration::ZERO);
        let handle = async_io::block_on(service.spawn())
            .context("failed to register the Ubuntu system tray icon")?;
        let privacy_tray = handle.clone();
        main.on_privacy_active_changed(move |active| {
            let tray = privacy_tray.clone();
            let _ = slint::spawn_local(async move {
                let _ = tray.update(|tray| tray.privacy_active = active).await;
            });
        });
        apply_connection(
            main,
            if watcher_offline.load(Ordering::Acquire) {
                TrayConnection::Unavailable
            } else {
                TrayConnection::Connected
            },
        );
        Ok(Self {
            handle: Some(handle),
        })
    }

    /// Returns a UI-thread callback that invalidates cached native tray labels.
    ///
    /// `StatusNotifier` hosts are allowed to cache the title and menu, so a
    /// language change must emit an explicit update even though the tray reads
    /// labels lazily from the active language catalog.
    #[must_use]
    pub fn localization_refresher(&self) -> Option<Box<dyn Fn()>> {
        self.handle.as_ref().map(|handle| {
            let handle = handle.clone();
            Box::new(move || {
                let _ = async_io::block_on(handle.update(|_| {}));
            }) as Box<dyn Fn()>
        })
    }
}

impl Drop for TrayService {
    fn drop(&mut self) {
        if let Some(handle) = self.handle.take() {
            async_io::block_on(handle.shutdown());
        }
    }
}

struct OksydTray {
    main: slint::Weak<MainWindow>,
    launcher: slint::Weak<LauncherWindow>,
    privacy_active: bool,
    watcher_offline: Arc<AtomicBool>,
}

impl ksni::Tray for OksydTray {
    fn id(&self) -> String {
        crate::APP_ID.into()
    }

    fn title(&self) -> String {
        native_text(NativeText::TrayTitle).into()
    }

    fn icon_name(&self) -> String {
        format!("{}-symbolic", crate::APP_ID)
    }

    fn icon_theme_path(&self) -> String {
        directories::BaseDirs::new().map_or_else(String::new, |directories| {
            directories
                .data_local_dir()
                .join("icons")
                .to_string_lossy()
                .into_owned()
        })
    }

    fn activate(&mut self, _x: i32, _y: i32, _xdg_token: Option<String>) {
        runtime::queue_show_main_and_hide_launcher(&self.main, &self.launcher);
    }

    fn menu(&self) -> Vec<ksni::MenuItem<Self>> {
        vec![
            StandardItem::<Self> {
                label: native_text(NativeText::OpenOksyd).into(),
                icon_name: "window-new-symbolic".into(),
                activate: Box::new(|tray, _| {
                    runtime::queue_show_main_and_hide_launcher(&tray.main, &tray.launcher);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem::<Self> {
                label: native_text(NativeText::OpenQuickLauncher).into(),
                icon_name: "system-search-symbolic".into(),
                activate: Box::new(|tray, _| {
                    runtime::queue_show_launcher(&tray.launcher);
                }),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            CheckmarkItem::<Self> {
                label: native_text(NativeText::ClipboardPrivacy).into(),
                checked: self.privacy_active,
                activate: Box::new(|tray, _| {
                    let checked = tray.privacy_active;
                    let _ = tray.main.upgrade_in_event_loop(move |main| {
                        // A session change may have already enabled protection
                        // while this click was waiting in the event queue.
                        if main.get_privacy().active == checked {
                            main.invoke_privacy_action(ClipboardPrivacyAction::Toggle);
                        }
                    });
                }),
                ..Default::default()
            }
            .into(),
            ksni::MenuItem::Separator,
            StandardItem::<Self> {
                label: native_text(NativeText::QuitOksyd).into(),
                icon_name: "application-exit-symbolic".into(),
                activate: Box::new(|tray, _| {
                    let _ = tray.main.upgrade_in_event_loop(|main| main.invoke_quit());
                }),
                ..Default::default()
            }
            .into(),
        ]
    }

    fn tray_available(&self) {
        self.watcher_offline.store(false, Ordering::Release);
        report_status(&self.main, TrayConnection::Connected);
    }

    fn tray_unavailable(&self, _reason: ksni::Error) -> bool {
        self.watcher_offline.store(true, Ordering::Release);
        report_status(&self.main, TrayConnection::Unavailable);
        true
    }
}

#[derive(Clone, Copy)]
enum TrayConnection {
    Connected,
    Unavailable,
}

fn report_status(main: &slint::Weak<MainWindow>, connection: TrayConnection) {
    let main = main.clone();
    let _ = main.upgrade_in_event_loop(move |ui| {
        apply_connection(&ui, connection);
    });
}

fn apply_connection(main: &MainWindow, connection: TrayConnection) {
    let connected = matches!(connection, TrayConnection::Connected);
    main.set_tray_connected(connected);
    main.set_tray_error(!connected);
    let messages = main.global::<I18n>();
    main.set_tray_status(if connected {
        messages.invoke_tray_connected()
    } else {
        messages.invoke_tray_unavailable()
    });
}
