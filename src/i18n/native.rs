use super::{UiLanguage, active_language};

/// Text rendered by operating-system surfaces that cannot access a Slint
/// component, such as the tray menu and desktop portal.
#[derive(Clone, Copy, Debug)]
pub enum NativeText {
    TrayTitle,
    OpenOksyd,
    OpenQuickLauncher,
    ClipboardPrivacy,
    QuitOksyd,
    ShowOksyd,
    OpenClipboard,
    CaptureArea,
    FirefoxIntegrationInstalled,
    DesktopIntegrationInstalled,
    DesktopEntry,
    ApplicationIcon,
    NativeHost,
    FirefoxManifest,
    Available,
    Unavailable,
    Installed,
    MissingOrOutdated,
    PasskeyOperationFailed,
}

#[must_use]
pub fn native_text(text: NativeText) -> &'static str {
    match active_language() {
        UiLanguage::English => english(text),
        UiLanguage::SimplifiedChinese => simplified_chinese(text),
        UiLanguage::German => german(text),
    }
}

const fn english(text: NativeText) -> &'static str {
    match text {
        NativeText::TrayTitle => "oksyd productivity workspace",
        NativeText::OpenOksyd => "Open oksyd",
        NativeText::OpenQuickLauncher => "Open quick launcher",
        NativeText::ClipboardPrivacy => "Clipboard privacy mode",
        NativeText::QuitOksyd => "Quit oksyd",
        NativeText::ShowOksyd => "Show oksyd",
        NativeText::OpenClipboard => "Open clipboard history",
        NativeText::CaptureArea => "Capture an area",
        NativeText::FirefoxIntegrationInstalled => "Firefox Native Messaging installed",
        NativeText::DesktopIntegrationInstalled => "Desktop integration installed",
        NativeText::DesktopEntry => "Desktop entry",
        NativeText::ApplicationIcon => "Application icon",
        NativeText::NativeHost => "Native host",
        NativeText::FirefoxManifest => "Firefox manifest",
        NativeText::Available => "available",
        NativeText::Unavailable => "unavailable",
        NativeText::Installed => "installed",
        NativeText::MissingOrOutdated => "missing or needs updating",
        NativeText::PasskeyOperationFailed => "oksyd couldn't complete the passkey operation",
    }
}

const fn simplified_chinese(text: NativeText) -> &'static str {
    match text {
        NativeText::TrayTitle => "oksyd 效率工作台",
        NativeText::OpenOksyd => "打开 oksyd",
        NativeText::OpenQuickLauncher => "打开快速面板",
        NativeText::ClipboardPrivacy => "剪贴板隐私模式",
        NativeText::QuitOksyd => "退出 oksyd",
        NativeText::ShowOksyd => "显示 oksyd",
        NativeText::OpenClipboard => "打开剪贴板历史",
        NativeText::CaptureArea => "截取区域",
        NativeText::FirefoxIntegrationInstalled => "Firefox Native Messaging 已安装",
        NativeText::DesktopIntegrationInstalled => "桌面集成已安装",
        NativeText::DesktopEntry => "桌面入口",
        NativeText::ApplicationIcon => "应用图标",
        NativeText::NativeHost => "本机宿主",
        NativeText::FirefoxManifest => "Firefox 清单",
        NativeText::Available => "可用",
        NativeText::Unavailable => "不可用",
        NativeText::Installed => "已安装",
        NativeText::MissingOrOutdated => "未安装或需要更新",
        NativeText::PasskeyOperationFailed => "oksyd 无法完成通行密钥操作",
    }
}

const fn german(text: NativeText) -> &'static str {
    match text {
        NativeText::TrayTitle => "oksyd Produktivitätszentrale",
        NativeText::OpenOksyd => "oksyd öffnen",
        NativeText::OpenClipboard => "Zwischenablageverlauf öffnen",
        NativeText::CaptureArea => "Bereich aufnehmen",
        NativeText::OpenQuickLauncher => "Schnellstarter öffnen",
        NativeText::ClipboardPrivacy => "Privatmodus für die Zwischenablage",
        NativeText::QuitOksyd => "oksyd beenden",
        NativeText::ShowOksyd => "oksyd anzeigen",
        NativeText::FirefoxIntegrationInstalled => "Firefox Native Messaging installiert",
        NativeText::DesktopIntegrationInstalled => "Desktop-Integration installiert",
        NativeText::DesktopEntry => "Desktop-Eintrag",
        NativeText::ApplicationIcon => "Anwendungssymbol",
        NativeText::NativeHost => "Nativer Host",
        NativeText::FirefoxManifest => "Firefox-Manifest",
        NativeText::Available => "verfügbar",
        NativeText::Unavailable => "nicht verfügbar",
        NativeText::Installed => "installiert",
        NativeText::MissingOrOutdated => "fehlt oder muss aktualisiert werden",
        NativeText::PasskeyOperationFailed => "oksyd konnte den Passkey-Vorgang nicht abschließen",
    }
}
