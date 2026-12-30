use crate::cli::Locale;
use oksyd::screenshots::{
    AnnotationTool, CaptureTarget, ScreenshotDocument, ScreenshotEditorDocument,
};
use oksyd::ui::{
    AnnotationDraftPreview, ApplicationActionItem, ApplicationItem, ClipboardItem,
    ClipboardPrivacyState, ClipboardWindow, I18n, LauncherActionItem, LauncherWindow, MainWindow,
    OksydTheme, PasskeyChoice, PasskeyItem, PasskeyPrompt, ResultItem, ResultKind,
    ScreenshotEditorWindow, TotpItem,
};
use slint::platform::{Key, PointerEventButton, WindowEvent};
use slint::{
    ComponentHandle, Image, LogicalPosition, Model, ModelRc, Rgba8Pixel, SharedPixelBuffer,
    VecModel,
};
use slint_snapshot::{RenderedFrame, SnapshotRuntime, interaction::InteractionError};
use std::cell::Cell;
use std::error::Error;
use std::fmt::Write as _;

slint::slint! {
    #[edition = "1.19"]
    import { BrandMark, BrandWordmark } from "../../resources/ui/components/brand.slint";

    component BrandSample inherits Rectangle {
        in property <int> pixels: 16;
        in property <bool> tray;
        in property <color> ink;

        height: 92px;
        horizontal-stretch: 1;
        Image {
            width: root.pixels * 1px;
            height: self.width;
            y: (64px - self.height) / 2;
            source: root.tray ? @image-url("../../resources/assets/io.oksyd.Oksyd-symbolic.svg")
                : root.pixels <= 24 ? @image-url("../../resources/assets/io.oksyd.Oksyd-small.svg")
                : @image-url("../../resources/assets/io.oksyd.Oksyd.svg");
            colorize: root.tray ? root.ink : transparent;
            image-fit: contain;
        }
        Text {
            y: 74px;
            text: root.tray ? "Tray" : root.pixels + " px";
            color: root.ink;
            opacity: 0.7;
            font-size: 12px;
            horizontal-alignment: center;
        }
    }

    export component BrandPreview inherits Window {
        width: 800px;
        height: 288px;

        VerticalLayout {
            for dark in [false, true]: row := Rectangle {
                height: root.height / 2;
                background: dark ? #1b1c21 : #ffffff;
                private property <color> ink: dark ? #f6f7fb : #181b23;

                HorizontalLayout {
                    padding-left: 36px;
                    padding-right: 24px;
                    spacing: 10px;
                    cross-axis-alignment: center;

                    HorizontalLayout {
                        width: 186px;
                        spacing: 12px;
                        alignment: start;
                        cross-axis-alignment: center;
                        BrandMark { dark: dark; size: 52px; }
                        BrandWordmark { size: 40px; colorize: row.ink; }
                    }

                    Rectangle {
                        width: 1px;
                        height: 72px;
                        background: dark ? #32343b : #e5e7ec;
                    }

                    for size in [64, 48, 32, 24, 16]: BrandSample {
                        pixels: size;
                        ink: row.ink;
                    }
                    BrandSample { tray: true; ink: row.ink; }
                }
            }
        }
    }
}

thread_local! {
    static PREVIEW_LOCALE: Cell<Locale> = const { Cell::new(Locale::English) };
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Scenario {
    id: &'static str,
    kind: ScenarioKind,
}

impl Scenario {
    const fn brand(id: &'static str) -> Self {
        Self {
            id,
            kind: ScenarioKind::Brand,
        }
    }

    const fn launcher(
        id: &'static str,
        overlay: &'static str,
        size: (u32, u32),
        scale_factor: u16,
    ) -> Self {
        Self {
            id,
            kind: ScenarioKind::Launcher {
                overlay,
                size,
                scale_factor,
            },
        }
    }

    const fn main(
        id: &'static str,
        active_page: i32,
        overlay: &'static str,
        size: (u32, u32),
        scale_factor: u16,
    ) -> Self {
        Self {
            id,
            kind: ScenarioKind::Main {
                active_page,
                overlay,
                size,
                scale_factor,
            },
        }
    }

    const fn passkey(id: &'static str, state: &'static str) -> Self {
        Self {
            id,
            kind: ScenarioKind::Passkey { state },
        }
    }

    const fn clipboard(id: &'static str, state: ClipboardState) -> Self {
        Self {
            id,
            kind: ScenarioKind::Clipboard(state),
        }
    }

    const fn screenshot(id: &'static str, size: (u32, u32), state: ScreenshotPreviewState) -> Self {
        Self {
            id,
            kind: ScenarioKind::Screenshot { size, state },
        }
    }

    #[must_use]
    pub const fn id(&self) -> &'static str {
        self.id
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScenarioKind {
    Brand,
    Clipboard(ClipboardState),
    Launcher {
        overlay: &'static str,
        size: (u32, u32),
        scale_factor: u16,
    },
    Main {
        active_page: i32,
        overlay: &'static str,
        size: (u32, u32),
        scale_factor: u16,
    },
    Passkey {
        state: &'static str,
    },
    Screenshot {
        size: (u32, u32),
        state: ScreenshotPreviewState,
    },
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ClipboardState {
    Away,
    Matches,
    Named,
    Rename,
    Passage,
    PassageNarrow,
    Transform,
    TransformLink,
    CopyOnly,
    RemoveItem,
    ClearMatches,
    Composing,
    Review,
    ReviewNarrow,
    Temporary,
    Disabled,
    Empty,
    Text,
    Image,
    Narrow,
    Preview,
    Saved,
    ImageFit,
    ImageActual,
    Details,
    Unpin,
    Protected,
    StorageFailed,
    Remote,
    Skipped,
    Filtered,
    Waiting,
    Paused,
    Confirm,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CapturePreview {
    Awaiting,
    Dragging,
    Ready,
    Bottom,
    Hover,
    Full,
    Tools,
    Text,
    Workspace(u16),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ScreenshotPreviewState {
    Ready,
    ArrowDraft,
    BrushDraft,
    HighlightDraft,
    BlurDraft,
    PixelateDraft,
    Capture(CapturePreview),
    TextEntryGerman,
    TextCommitted,
    SelectedAnnotation,
    Busy,
    Recognizing,
    Error,
    Shortcuts,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(i32)]
enum ScreenshotTool {
    Crop = 0,
    Rectangle = 1,
    Arrow = 2,
    Brush = 9,
    Highlight = 3,
    Blur = 4,
    Pixelate = 5,
    Text = 7,
    Select = 8,
}

impl ScreenshotTool {
    const fn code(self) -> i32 {
        self as i32
    }
}

pub const SCENARIOS: &[Scenario] = &[
    Scenario::brand("brand"),
    Scenario::clipboard("clipboard", ClipboardState::Text),
    Scenario::clipboard("clipboard-return", ClipboardState::Away),
    Scenario::clipboard("clipboard-results", ClipboardState::Matches),
    Scenario::clipboard("clipboard-named", ClipboardState::Named),
    Scenario::clipboard("clipboard-rename", ClipboardState::Rename),
    Scenario::clipboard("clipboard-temporary", ClipboardState::Temporary),
    Scenario::clipboard("clipboard-transform", ClipboardState::Transform),
    Scenario::clipboard("clipboard-clean-link", ClipboardState::TransformLink),
    Scenario::clipboard("clipboard-copy-only", ClipboardState::CopyOnly),
    Scenario::clipboard("clipboard-excerpt", ClipboardState::Passage),
    Scenario::clipboard("clipboard-excerpt-min", ClipboardState::PassageNarrow),
    Scenario::clipboard("clipboard-combine", ClipboardState::Composing),
    Scenario::clipboard("clipboard-combine-review", ClipboardState::Review),
    Scenario::clipboard("clipboard-combine-min", ClipboardState::ReviewNarrow),
    Scenario::clipboard("clipboard-off", ClipboardState::Disabled),
    Scenario::clipboard("clipboard-empty", ClipboardState::Empty),
    Scenario::clipboard("clipboard-image", ClipboardState::Image),
    Scenario::clipboard("clipboard-narrow", ClipboardState::Narrow),
    Scenario::clipboard("clipboard-preview", ClipboardState::Preview),
    Scenario::clipboard("clipboard-saved", ClipboardState::Saved),
    Scenario::clipboard("clipboard-details", ClipboardState::Details),
    Scenario::clipboard("clipboard-unpin", ClipboardState::Unpin),
    Scenario::clipboard("clipboard-image-fit", ClipboardState::ImageFit),
    Scenario::clipboard("clipboard-image-actual", ClipboardState::ImageActual),
    Scenario::clipboard("clipboard-waiting", ClipboardState::Waiting),
    Scenario::clipboard("clipboard-privacy", ClipboardState::Protected),
    Scenario::clipboard("clipboard-paused", ClipboardState::Paused),
    Scenario::clipboard("clipboard-retry", ClipboardState::StorageFailed),
    Scenario::clipboard("clipboard-remote", ClipboardState::Remote),
    Scenario::clipboard("clipboard-skipped", ClipboardState::Skipped),
    Scenario::clipboard("clipboard-filtered", ClipboardState::Filtered),
    Scenario::clipboard("clipboard-clear", ClipboardState::Confirm),
    Scenario::clipboard("clipboard-clear-matches", ClipboardState::ClearMatches),
    Scenario::clipboard("clipboard-remove", ClipboardState::RemoveItem),
    Scenario::launcher("launcher", "", (680, 436), 1),
    Scenario::launcher("launcher-dense", "dense", (650, 410), 1),
    Scenario::launcher("launcher-scrolled", "scrolled", (650, 410), 1),
    Scenario::launcher(
        "launcher-scrolled-actions",
        "scrolled-actions",
        (650, 410),
        1,
    ),
    Scenario::launcher("launcher-multi-actions", "multi-actions", (650, 410), 1),
    Scenario::launcher("launcher-empty", "empty", (650, 410), 1),
    Scenario::launcher("launcher-error", "error", (650, 410), 1),
    Scenario::launcher("launcher-operation-error", "operation-error", (520, 320), 1),
    Scenario::launcher("launcher-hidpi", "", (520, 320), 2),
    Scenario::launcher("launcher-shell", "shell", (650, 410), 1),
    Scenario::launcher("launcher-shell-running", "shell-running", (650, 410), 1),
    Scenario::launcher("launcher-shell-running-min", "shell-running", (520, 320), 1),
    Scenario::launcher(
        "launcher-shell-scrolled-min",
        "shell-scrolled",
        (520, 320),
        1,
    ),
    Scenario::launcher("launcher-clipboard-off", "clipboard-off", (520, 320), 1),
    Scenario::launcher(
        "launcher-clipboard-temporary",
        "clipboard-temporary",
        (520, 320),
        1,
    ),
    Scenario::launcher("launcher-clipboard-image", "clipboard-image", (650, 410), 1),
    Scenario::launcher("launcher-dialog", "totp", (650, 410), 1),
    Scenario::launcher("launcher-dialog-min", "totp", (520, 320), 1),
    Scenario::launcher("launcher-dialog-busy-min", "totp-busy", (520, 320), 1),
    Scenario::launcher("launcher-dialog-error-min", "totp-error", (520, 320), 1),
    Scenario::launcher("launcher-dialog-advanced", "totp-advanced", (650, 410), 1),
    Scenario::launcher(
        "launcher-dialog-advanced-min",
        "totp-advanced",
        (520, 320),
        1,
    ),
    Scenario::launcher("launcher-shortcuts", "shortcuts", (650, 410), 1),
    Scenario::launcher("launcher-min", "", (520, 320), 1),
    Scenario::main("main-apps", 0, "", (920, 608), 1),
    Scenario::main("main-apps-min", 0, "", (760, 520), 1),
    Scenario::main("main-apps-actions", 0, "app-actions", (920, 608), 1),
    Scenario::main("main-apps-menu", 0, "app-menu", (920, 608), 1),
    Scenario::main("main-apps-busy", 0, "main-busy", (960, 640), 1),
    Scenario::main("main-apps-search", 0, "application-search", (960, 640), 1),
    Scenario::main("main-apps-keyboard", 0, "keyboard-selection", (960, 640), 1),
    Scenario::main(
        "main-apps-keyboard-scrolled",
        0,
        "keyboard-selection-scrolled",
        (760, 520),
        1,
    ),
    Scenario::main("main-apps-dense", 0, "dense", (960, 900), 1),
    Scenario::main("main-apps-empty", 0, "empty", (960, 640), 1),
    Scenario::main(
        "main-application-details",
        0,
        "application-details",
        (1040, 700),
        1,
    ),
    Scenario::main(
        "main-application-details-min",
        0,
        "application-details",
        (760, 520),
        1,
    ),
    Scenario::main(
        "main-application-details-error-min",
        0,
        "application-details-error",
        (760, 520),
        1,
    ),
    Scenario::main("main-error", 0, "error", (960, 640), 1),
    Scenario::main("main-error-min", 0, "error", (760, 520), 1),
    Scenario::main("main-hidpi", 0, "", (760, 520), 2),
    Scenario::main(
        "main-clipboard-privacy",
        3,
        "clipboard-privacy",
        (920, 608),
        1,
    ),
    Scenario::main(
        "main-clipboard-temporary",
        3,
        "clipboard-temporary",
        (820, 560),
        1,
    ),
    Scenario::main(
        "main-clipboard-combine",
        3,
        "clipboard-combine",
        (900, 590),
        1,
    ),
    Scenario::main(
        "main-clipboard-excerpt",
        3,
        "clipboard-excerpt",
        (860, 560),
        1,
    ),
    Scenario::main(
        "main-clipboard-transform",
        3,
        "clipboard-transform",
        (860, 560),
        1,
    ),
    Scenario::main("main-clipboard-clear", 3, "clipboard-clear", (760, 520), 1),
    Scenario::main("main-clipboard-off", 3, "", (960, 640), 1),
    Scenario::main("main-clipboard", 3, "clipboard-list", (1040, 700), 1),
    Scenario::main("main-clipboard-match", 3, "clipboard-match", (920, 610), 1),
    Scenario::main("main-clipboard-named", 3, "clipboard-named", (860, 560), 1),
    Scenario::main("main-clipboard-image", 3, "clipboard-image", (760, 520), 1),
    Scenario::main("main-totp", 1, "", (960, 640), 1),
    Scenario::main("main-totp-revealed", 1, "totp-revealed", (1040, 700), 1),
    Scenario::main("main-totp-search", 1, "totp-search", (960, 640), 1),
    Scenario::main("main-totp-keyboard", 1, "keyboard-selection", (960, 640), 1),
    Scenario::main("main-totp-hover", 1, "row-hover", (960, 640), 1),
    Scenario::main("main-totp-arrange", 1, "arrange", (960, 640), 1),
    Scenario::main("main-totp-bulk-delete", 1, "bulk-delete", (960, 640), 1),
    Scenario::main(
        "main-totp-bulk-delete-busy-min",
        1,
        "bulk-delete-busy",
        (760, 520),
        1,
    ),
    Scenario::main(
        "main-totp-bulk-delete-error-min",
        1,
        "bulk-delete-error",
        (760, 520),
        1,
    ),
    Scenario::main("main-settings", 2, "", (1040, 700), 1),
    Scenario::main("main-settings-search", 2, "settings-search", (760, 520), 1),
    Scenario::main(
        "main-settings-clipboard",
        2,
        "settings-clipboard",
        (760, 520),
        1,
    ),
    Scenario::main(
        "main-settings-clipboard-privacy",
        2,
        "settings-clipboard",
        (860, 940),
        1,
    ),
    Scenario::main(
        "main-settings-commands",
        2,
        "settings-commands",
        (760, 520),
        1,
    ),
    Scenario::main(
        "main-settings-browser",
        2,
        "settings-browser",
        (760, 520),
        1,
    ),
    Scenario::main("main-settings-data", 2, "settings-data", (760, 520), 1),
    Scenario::main("main-settings-about", 2, "settings-about", (760, 520), 1),
    Scenario::main("main-settings-update", 2, "settings-update", (760, 520), 1),
    Scenario::main(
        "main-settings-update-manual",
        2,
        "settings-update-manual",
        (760, 520),
        1,
    ),
    Scenario::main(
        "main-settings-update-download",
        2,
        "settings-update-download",
        (760, 520),
        1,
    ),
    Scenario::main("main-settings-busy", 2, "settings-busy", (960, 640), 1),
    Scenario::main(
        "main-settings-tray-connecting",
        2,
        "tray-connecting",
        (960, 640),
        1,
    ),
    Scenario::main("main-settings-tray-error", 2, "tray-error", (960, 640), 1),
    Scenario::main("main-passkey-locked", 4, "passkey-locked", (920, 608), 1),
    Scenario::main(
        "main-passkey-locked-min",
        4,
        "passkey-locked",
        (760, 520),
        1,
    ),
    Scenario::main("main-passkey-setup", 4, "passkey-setup", (960, 640), 1),
    Scenario::main("main-passkey-setup-min", 4, "passkey-setup", (760, 520), 1),
    Scenario::main("main-passkey-vault", 4, "passkey-vault", (960, 640), 1),
    Scenario::main(
        "main-passkey-vault-search",
        4,
        "passkey-vault-search",
        (960, 640),
        1,
    ),
    Scenario::main("main-passkey-vault-min", 4, "passkey-vault", (760, 520), 1),
    Scenario::main("main-passkey-change", 4, "passkey-change", (960, 640), 1),
    Scenario::main("main-passkey-delete", 4, "passkey-delete", (960, 640), 1),
    Scenario::main(
        "main-passkey-backup-password",
        4,
        "passkey-backup-password",
        (960, 640),
        1,
    ),
    Scenario::main(
        "main-passkey-backup-review",
        4,
        "passkey-backup-review",
        (960, 640),
        1,
    ),
    Scenario::main(
        "main-passkey-backup-review-min",
        4,
        "passkey-backup-review",
        (760, 520),
        1,
    ),
    Scenario::main("main-dialog", 1, "totp", (960, 640), 1),
    Scenario::main("main-dialog-min", 1, "totp", (760, 520), 1),
    Scenario::main("main-dialog-error-min", 1, "totp-error", (760, 520), 1),
    Scenario::main("main-dialog-edit", 1, "totp-edit", (960, 640), 1),
    Scenario::main(
        "main-dialog-edit-error-min",
        1,
        "totp-edit-error",
        (760, 520),
        1,
    ),
    Scenario::main("main-delete", 1, "delete", (960, 640), 1),
    Scenario::main("main-delete-min", 1, "delete", (760, 520), 1),
    Scenario::main("main-delete-busy-min", 1, "delete-busy", (760, 520), 1),
    Scenario::main("main-delete-error-min", 1, "delete-error", (760, 520), 1),
    Scenario::main("main-totp-backup-export", 1, "export", (960, 640), 1),
    Scenario::main("main-totp-backup-import", 1, "import", (960, 640), 1),
    Scenario::main("main-totp-backup-review", 1, "review", (960, 640), 1),
    Scenario::main("main-totp-backup-export-min", 1, "export", (760, 520), 1),
    Scenario::main("main-totp-backup-import-min", 1, "import", (760, 520), 1),
    Scenario::main("main-totp-backup-review-min", 1, "review", (760, 520), 1),
    Scenario::main("main-min", 0, "", (760, 520), 1),
    Scenario::main("main-totp-min", 1, "", (760, 520), 1),
    Scenario::main("main-settings-min", 2, "", (760, 520), 1),
    Scenario::main(
        "main-settings-status-min",
        2,
        "status-success",
        (760, 520),
        1,
    ),
    Scenario::main("main-settings-error-min", 2, "status-error", (760, 520), 1),
    Scenario::main(
        "main-settings-system-shortcuts-min",
        2,
        "settings-system-shortcuts",
        (760, 520),
        1,
    ),
    Scenario::main(
        "main-settings-shortcut-setup-min",
        2,
        "settings-shortcut-setup",
        (760, 520),
        1,
    ),
    Scenario::main(
        "main-settings-clipboard-retry-min",
        2,
        "settings-clipboard-retry",
        (760, 520),
        1,
    ),
    Scenario::main(
        "main-settings-hotkey-recording-min",
        2,
        "hotkey-recording",
        (760, 520),
        1,
    ),
    Scenario::main("main-settings-nav-threshold", 2, "", (860, 640), 1),
    Scenario::main("main-settings-tall", 2, "", (960, 1500), 1),
    Scenario::main(
        "main-settings-shell-dirty",
        2,
        "settings-shell-dirty",
        (960, 1500),
        1,
    ),
    Scenario::main("main-settings-min-tall", 2, "", (760, 1500), 1),
    Scenario::main("main-config-import", 2, "config-import", (960, 640), 1),
    Scenario::main("main-config-import-min", 2, "config-import", (760, 520), 1),
    Scenario::main("main-shortcuts-apps", 0, "shortcuts", (960, 640), 1),
    Scenario::main("main-shortcuts-totp", 1, "shortcuts", (960, 640), 1),
    Scenario::main("main-shortcuts-settings", 2, "shortcuts", (960, 640), 1),
    Scenario::main("main-shortcuts-clipboard", 3, "shortcuts", (760, 520), 1),
    Scenario::main("main-shortcuts-passkeys", 4, "shortcuts", (760, 520), 1),
    Scenario::main(
        "main-shortcuts-custom-hotkey",
        2,
        "shortcuts-custom-hotkey",
        (960, 640),
        1,
    ),
    Scenario::passkey("passkey-unlock", "unlock"),
    Scenario::passkey("passkey-error", "error"),
    Scenario::passkey("passkey-setup", "setup"),
    Scenario::passkey("passkey-setup-mismatch", "setup-mismatch"),
    Scenario::passkey("passkey-choices", "choices"),
    Scenario::passkey("passkey-unavailable", "unavailable"),
    Scenario::screenshot(
        "screenshot-editor",
        (1280, 800),
        ScreenshotPreviewState::Ready,
    ),
    Scenario::screenshot(
        "screenshot-editor-min",
        (900, 480),
        ScreenshotPreviewState::Ready,
    ),
    Scenario::screenshot(
        "screenshot-editor-annotation",
        (1280, 800),
        ScreenshotPreviewState::ArrowDraft,
    ),
    Scenario::screenshot(
        "screenshot-editor-brush",
        (1280, 800),
        ScreenshotPreviewState::BrushDraft,
    ),
    Scenario::screenshot(
        "screenshot-editor-highlight",
        (1280, 800),
        ScreenshotPreviewState::HighlightDraft,
    ),
    Scenario::screenshot(
        "screenshot-editor-blur-draft",
        (1280, 800),
        ScreenshotPreviewState::BlurDraft,
    ),
    Scenario::screenshot(
        "screenshot-editor-pixelate-draft",
        (1280, 800),
        ScreenshotPreviewState::PixelateDraft,
    ),
    Scenario::screenshot(
        "screenshot-editor-crop-start",
        (1280, 800),
        ScreenshotPreviewState::Capture(CapturePreview::Awaiting),
    ),
    Scenario::screenshot(
        "screenshot-editor-crop-drag",
        (1280, 800),
        ScreenshotPreviewState::Capture(CapturePreview::Dragging),
    ),
    Scenario::screenshot(
        "screenshot-editor-area-ready",
        (1280, 800),
        ScreenshotPreviewState::Capture(CapturePreview::Ready),
    ),
    Scenario::screenshot(
        "screenshot-editor-crop-committed",
        (1280, 800),
        ScreenshotPreviewState::Capture(CapturePreview::Bottom),
    ),
    Scenario::screenshot(
        "screenshot-editor-hover",
        (1280, 800),
        ScreenshotPreviewState::Capture(CapturePreview::Hover),
    ),
    Scenario::screenshot(
        "screenshot-editor-full",
        (1280, 800),
        ScreenshotPreviewState::Capture(CapturePreview::Full),
    ),
    Scenario::screenshot(
        "screenshot-editor-tools",
        (900, 480),
        ScreenshotPreviewState::Capture(CapturePreview::Tools),
    ),
    Scenario::screenshot(
        "screenshot-editor-inline-text",
        (1280, 800),
        ScreenshotPreviewState::Capture(CapturePreview::Text),
    ),
    Scenario::screenshot(
        "screenshot-editor-workspace",
        (1280, 800),
        ScreenshotPreviewState::Capture(CapturePreview::Workspace(1)),
    ),
    Scenario::screenshot(
        "screenshot-editor-workspace-hidpi",
        (1280, 800),
        ScreenshotPreviewState::Capture(CapturePreview::Workspace(2)),
    ),
    Scenario::screenshot(
        "screenshot-editor-text",
        (1280, 800),
        ScreenshotPreviewState::TextEntryGerman,
    ),
    Scenario::screenshot(
        "screenshot-editor-text-committed",
        (1280, 800),
        ScreenshotPreviewState::TextCommitted,
    ),
    Scenario::screenshot(
        "screenshot-editor-selected",
        (1280, 800),
        ScreenshotPreviewState::SelectedAnnotation,
    ),
    Scenario::screenshot(
        "screenshot-editor-busy",
        (1280, 800),
        ScreenshotPreviewState::Busy,
    ),
    Scenario::screenshot(
        "screenshot-editor-recognizing",
        (1280, 800),
        ScreenshotPreviewState::Recognizing,
    ),
    Scenario::screenshot(
        "screenshot-editor-recognizing-min",
        (900, 480),
        ScreenshotPreviewState::Recognizing,
    ),
    Scenario::screenshot(
        "screenshot-editor-error",
        (1280, 800),
        ScreenshotPreviewState::Error,
    ),
    Scenario::screenshot(
        "screenshot-editor-error-min",
        (900, 480),
        ScreenshotPreviewState::Error,
    ),
    Scenario::screenshot(
        "screenshot-editor-shortcuts",
        (1280, 800),
        ScreenshotPreviewState::Shortcuts,
    ),
];

#[must_use]
pub fn find_scenario(id: &str) -> Option<&'static Scenario> {
    SCENARIOS.iter().find(|scenario| scenario.id == id)
}

pub fn initialize_locale(locale: Locale) -> Result<(), Box<dyn Error>> {
    // Bundled translations become selectable after the first component exists.
    let _anchor = MainWindow::new()?;
    slint::select_bundled_translation(if locale == Locale::English {
        ""
    } else {
        locale.id()
    })?;
    PREVIEW_LOCALE.set(locale);
    Ok(())
}

pub fn render_scenario(
    runtime: &SnapshotRuntime,
    scenario: &Scenario,
    dark: bool,
    element: Option<&str>,
) -> Result<RenderedFrame, Box<dyn Error>> {
    let render = |window: &slint::Window| -> Result<_, Box<dyn Error>> {
        let Some(id) = element else {
            return Ok(runtime.render(window)?);
        };
        match runtime.find_by_id(window, id) {
            Ok(control) => Ok(runtime.render_element(&control)?),
            Err(InteractionError::Missing(_)) => {
                let layout = runtime.inspect_layout(window)?;
                let ids = layout
                    .elements()
                    .iter()
                    .filter(|item| item.is_visible() && !item.id().is_empty())
                    .map(slint_snapshot::interaction::Element::id)
                    .collect::<Vec<_>>();
                let mut message = format!("unknown element {id:?} in {}", scenario.id());
                if !ids.is_empty() {
                    write!(message, ". Visible IDs include {}", ids.join(", "))?;
                }
                Err(message.into())
            }
            Err(error) => Err(error.into()),
        }
    };
    match scenario.kind {
        ScenarioKind::Brand => {
            let ui = BrandPreview::new()?;
            runtime.set_size(ui.window(), (800, 288), 1.0)?;
            render(ui.window())
        }
        ScenarioKind::Clipboard(state) => render(create_clipboard(runtime, state, dark)?.window()),
        ScenarioKind::Launcher {
            overlay,
            size,
            scale_factor,
        } => render(create_launcher(runtime, overlay, size, scale_factor, dark)?.window()),
        ScenarioKind::Main {
            active_page,
            overlay,
            size,
            scale_factor,
        } => {
            let ui = create_main(runtime, active_page, overlay, size, scale_factor, dark)?;
            render(ui.window())
        }
        ScenarioKind::Passkey { state } => render(create_passkey(runtime, state, dark)?.window()),
        ScenarioKind::Screenshot { size, state } => {
            render(prepare_screenshot_editor(runtime, size, state, dark)?.window())
        }
    }
}

fn create_clipboard(
    runtime: &SnapshotRuntime,
    state: ClipboardState,
    dark: bool,
) -> Result<ClipboardWindow, Box<dyn Error>> {
    let ui = ClipboardWindow::new()?;
    ui.global::<OksydTheme>().set_force_dark(dark);
    ui.global::<OksydTheme>().set_reduce_motion(true);
    let size = if matches!(
        state,
        ClipboardState::Narrow
            | ClipboardState::Away
            | ClipboardState::Rename
            | ClipboardState::ClearMatches
            | ClipboardState::ReviewNarrow
            | ClipboardState::PassageNarrow
            | ClipboardState::TransformLink
            | ClipboardState::CopyOnly
    ) {
        (380, 374)
    } else {
        (420, 554)
    };
    runtime.set_size(ui.window(), size, 1.)?;
    preview_inspector(&ui.global::<oksyd::ui::ClipboardInspector>());
    ui.global::<oksyd::ui::ClipboardCleanup>()
        .on_preview(|scope, id| preview_removal(scope, &id));
    ui.set_history_enabled(state != ClipboardState::Disabled);
    ui.set_can_paste(true);
    if state == ClipboardState::CopyOnly {
        ui.on_paste_limit(|_| oksyd::ui::PasteLimit::Multiline);
    }
    if !matches!(state, ClipboardState::Empty | ClipboardState::Disabled) {
        populate_clipboard(&ui, state);
    }
    ui.invoke_prepare_for_show();
    settle_window(ui.window())?;
    apply_clipboard_interaction(runtime, &ui, state)?;
    ui.invoke_reveal_selection();
    if state == ClipboardState::Away {
        runtime.scroll(&runtime.find_by_id(ui.window(), "clip-1")?, 0., -400.)?;
        settle_window(ui.window())?;
    }
    Ok(ui)
}

fn apply_clipboard_interaction(
    runtime: &SnapshotRuntime,
    ui: &ClipboardWindow,
    state: ClipboardState,
) -> Result<(), Box<dyn Error>> {
    let window = ui.window();
    match state {
        ClipboardState::Rename => {
            preview_names(&ui.global::<oksyd::ui::ClipboardNames>());
            runtime.press_key(window, Key::F2)?;
            settle_window(window)?;
            runtime.type_text(
                window,
                preview_text("Release notes", "版本发布说明", "Versionshinweise"),
            )?;
        }
        ClipboardState::Named => {
            runtime.shortcut(window, &[Key::Alt], Key::DownArrow)?;
            settle_window(window)?;
            for _ in 0..6 {
                runtime.press_key(window, Key::DownArrow)?;
            }
            runtime.press_key(window, Key::Return)?;
        }
        ClipboardState::Transform | ClipboardState::TransformLink => {
            let link = state == ClipboardState::TransformLink;
            let text = transform_fixture(&ui.global::<oksyd::ui::ClipboardTextTools>(), link);
            ui.set_selection(i32::from(!link));
            ui.on_preview_text(move |_| text.into());
            return show_transform(runtime, window);
        }
        ClipboardState::Passage | ClipboardState::PassageNarrow => {
            let (text, query) = passage_fixture(&ui.global::<oksyd::ui::ClipboardTextTools>());
            ui.on_preview_text(move |_| text.clone().into());
            return show_passage(runtime, window, query);
        }
        ClipboardState::Composing | ClipboardState::Review | ClipboardState::ReviewNarrow => {
            preview_composition(
                &ui.global::<oksyd::ui::ClipboardComposer>(),
                &ui.get_items(),
            );
            if state != ClipboardState::Composing {
                settle_window(window)?;
                runtime.press_key(window, Key::Tab)?;
            }
        }
        ClipboardState::Temporary => ui.global::<oksyd::ui::ClipboardTimer>().set_remaining(42),
        ClipboardState::Unpin => {
            ui.set_selection(0);
            let pins = ui.global::<oksyd::ui::ClipboardPins>();
            pins.on_change(|request| oksyd::ui::UnpinRequest {
                effect: oksyd::ui::UnpinEffect::RemoveSelf,
                ..request
            });
            pins.invoke_toggle("0".into());
        }
        ClipboardState::Details => click_control(runtime, window, "clipboard-details-toggle")?,
        ClipboardState::ImageActual => click_control(runtime, window, "clipboard-preview-actual")?,
        ClipboardState::Skipped => ui.set_clipboard_notice(oksyd::ui::ClipboardNotice::Protected),
        ClipboardState::Confirm => click_control(runtime, window, "clipboard-clear-unpinned")?,
        ClipboardState::RemoveItem => runtime.press_key(window, Key::Delete)?,
        ClipboardState::Filtered | ClipboardState::ClearMatches => {
            runtime.shortcut(window, &[Key::Alt], Key::DownArrow)?;
            settle_window(window)?;
            for _ in 0..2 {
                runtime.press_key(window, Key::DownArrow)?;
            }
            runtime.press_key(window, Key::Return)?;
            let image = ui.get_items().row_data(2).ok_or("missing preview image")?;
            ui.set_items(model(vec![image]));
            ui.set_selection(0);
            ui.set_pinned_count(0);
            if state == ClipboardState::ClearMatches {
                settle_window(window)?;
                click_control(runtime, window, "clipboard-clear-matches")?;
            }
        }
        _ => return Ok(()),
    }
    settle_window(window)
}

fn transform_fixture(tools: &oksyd::ui::ClipboardTextTools<'_>, link: bool) -> &'static str {
    use oksyd::ui::{TransformMethod, TransformResult};
    let source = if link {
        "https://example.org/notes?utm_source=mail&lang=zh&fbclid=123#schedule"
    } else {
        preview_text(
            "    Release planning\n    Wednesday 14:00\n    Review keyboard navigation and image previews.",
            "    桌面组周会\n    周三 14:00\n    核对键盘导航和图片预览的更新。",
            "    Releaseplanung\n    Mittwoch 14:00 Uhr\n    Tastaturnavigation und Bildvorschau prüfen.",
        )
    };
    tools.on_transform(move |_, method| {
        let output = match method {
            TransformMethod::CleanLink if link => {
                "https://example.org/notes?lang=zh#schedule".to_owned()
            }
            TransformMethod::SingleLine if !link => {
                source.split_whitespace().collect::<Vec<_>>().join(" ")
            }
            TransformMethod::Trim if !link => source.trim().to_owned(),
            TransformMethod::Dedent if !link => source
                .lines()
                .map(str::trim_start)
                .collect::<Vec<_>>()
                .join("\n"),
            _ => String::new(),
        };
        TransformResult {
            characters: i32::try_from(output.chars().count()).unwrap(),
            text: output.into(),
            sensitive: false,
        }
    });
    source
}

fn show_transform(runtime: &SnapshotRuntime, window: &slint::Window) -> Result<(), Box<dyn Error>> {
    settle_window(window)?;
    runtime.shortcut(window, &[Key::Control], 'e')?;
    settle_window(window)
}

fn passage_fixture(finder: &oksyd::ui::ClipboardTextTools<'_>) -> (String, &'static str) {
    let query = preview_text("Release", "发布", "Release");
    let original = preview_text(
        "Desktop team · Weekly notes\n\nReview keyboard navigation and image previews.\n\nRelease window  14:00 – 16:00\nCheck translations before shipping.\n\nRelease notes  Friday morning",
        "桌面组 · 本周计划\n\n核对键盘导航和图片预览的变更。\n\n发布窗口  14:00 – 16:00\n确认各平台的更新顺序。\n\n发布说明  周五上午完成",
        "Desktop-Team · Wochenplan\n\nTastatur und Bildvorschau prüfen.\n\nRelease-Fenster  14:00 – 16:00\nÜbersetzungen prüfen.\n\nRelease-Hinweise  Freitagvormittag",
    );
    finder.on_locate(move |_, query, _, _, step, _| {
        let hits = original
            .lines()
            .filter(|line| !line.is_empty() && line.contains(query.as_str()))
            .collect::<Vec<_>>();
        let count = i32::try_from(hits.len()).unwrap();
        if count == 0 {
            return oksyd::ui::PassageResult::default();
        }
        let index = step.rem_euclid(count);
        let line = hits[usize::try_from(index).unwrap()];
        let range = original.substr_range(line).unwrap();
        oksyd::ui::PassageResult {
            start: i32::try_from(range.start).unwrap(),
            end: i32::try_from(range.end).unwrap(),
            line: i32::try_from(original[..range.start].split('\n').count()).unwrap(),
            characters: i32::try_from(line.chars().count()).unwrap(),
            count,
            index: index + 1,
            ready: true,
            sensitive: false,
        }
    });
    (original.to_string(), query)
}

fn show_passage(
    runtime: &SnapshotRuntime,
    window: &slint::Window,
    query: &str,
) -> Result<(), Box<dyn Error>> {
    settle_window(window)?;
    runtime.shortcut(window, &[Key::Control], 'g')?;
    settle_window(window)?;
    runtime.type_text(window, query)?;
    settle_window(window)?;
    Ok(())
}

fn preview_composition(editor: &oksyd::ui::ClipboardComposer<'_>, items: &ModelRc<ClipboardItem>) {
    let rows = [1, 4, 0].map(|index| {
        let item = items.row_data(index).unwrap();
        oksyd::ui::ComposerEntry {
            id: item.id,
            title: item.title,
            missing: false,
        }
    });
    let preview = rows
        .iter()
        .map(|entry| entry.title.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    editor.on_index_of(|id, entries| {
        entries
            .iter()
            .position(|entry| entry.id == id)
            .map_or(0, |i| i32::try_from(i + 1).unwrap())
    });
    editor.set_characters(i32::try_from(preview.chars().count()).unwrap());
    editor.set_preview(preview.into());
    editor.set_entries(model(rows.to_vec()));
    editor.set_status(oksyd::ui::ComposeStatus::Ready);
    editor.set_active(true);
}

fn preview_removal(scope: oksyd::ui::RemovalScope, id: &str) -> oksyd::ui::ClipboardClearPreview {
    use oksyd::ui::RemovalScope;
    match scope {
        RemovalScope::Item if id != "2" => clear_fixture(1, 0, 0),
        RemovalScope::Item | RemovalScope::Matches => clear_fixture(0, 1, 0),
        RemovalScope::Unpinned => clear_fixture(4, 1, 1),
    }
}

fn clear_fixture(text_count: i32, image_count: i32, pins: i32) -> oksyd::ui::ClipboardClearPreview {
    oksyd::ui::ClipboardClearPreview {
        text_count,
        image_count,
        pins,
        identity: format!("{text_count}-{image_count}-{pins}").into(),
        copied_at: "2026-06-24 10:32:45".into(),
        awaiting_restore: false,
    }
}

fn preview_inspector(inspector: &oksyd::ui::ClipboardInspector<'_>) {
    inspector.on_index_of(|id, items| {
        items
            .iter()
            .position(|row| row.id == id)
            .and_then(|i| i32::try_from(i).ok())
            .unwrap_or(-1)
    });
    inspector.on_details(|_, _, _, text| oksyd::ui::ClipboardDetails {
        captured: "2026-06-24 10:32:45".into(),
        expires: "2026-07-01 10:32:45".into(),
        characters: i32::try_from(text.chars().count()).unwrap(),
        lines: i32::try_from(text.lines().count()).unwrap(),
    });
}

fn preview_names(names: &oksyd::ui::ClipboardNames<'_>) {
    names.set_limit(48);
    names.on_length(|text| i32::try_from(text.trim().chars().count()).unwrap());
    names.on_load(|id| oksyd::ui::ClipboardName {
        id,
        version: "0".into(),
        ..Default::default()
    });
}

fn populate_clipboard(ui: &ClipboardWindow, state: ClipboardState) {
    let messages = ui.global::<I18n>();
    let mut items = [
        "https://github.com/oksyd/oksyd",
        "Release notes · Desktop shortcuts and clipboard history",
        "1440 × 900",
        "cargo run -- --clipboard",
        "Keyboard navigation and screen capture",
        "Documentation and user interface",
    ]
    .into_iter()
    .enumerate()
    .map(|(index, text)| ClipboardItem {
        id: index.to_string().into(),
        title: text.into(),
        age: if index == 1 {
            messages.invoke_search_captured_just_now()
        } else {
            messages.invoke_search_captured_minutes(((index + 1) * 4).to_string().into())
        },
        pinned: index == 0,
        is_link: index == 0,
        is_command: index == 3,
        ..Default::default()
    })
    .collect::<Vec<_>>();
    ui.on_preview_text(|id| {
            if id == "1" { "Release notes\n\nDesktop shortcuts and clipboard history\n\n• Text and image previews\n• Keyboard navigation\n• Pinned items".into() } else { id }
        });
    ui.on_preview_image(|_| screenshot_fixture());
    items[2].thumbnail = screenshot_fixture();
    items[2].is_image = true;
    if state == ClipboardState::Named {
        items.truncate(4);
        items[0].label = preview_text("Project repository", "项目仓库", "Projektarchiv").into();
        items[1].label = preview_text("Release notes", "版本发布说明", "Versionshinweise").into();
        items[2].label = preview_text("Desktop layout", "桌面布局", "Desktop-Layout").into();
        items[3].label = preview_text("Open history", "打开剪贴板历史", "Verlauf öffnen").into();
    }
    if state == ClipboardState::Saved {
        items[1].can_save = true;
        items[1].saved = true;
    }
    let expand_image = matches!(
        state,
        ClipboardState::ImageFit | ClipboardState::ImageActual
    );
    if matches!(
        state,
        ClipboardState::Waiting | ClipboardState::StorageFailed
    ) {
        items[1].can_save = true;
        ui.set_storage_status(if state == ClipboardState::Waiting {
            oksyd::ui::ClipboardStorageStatus::WaitingForKeyring
        } else {
            oksyd::ui::ClipboardStorageStatus::Failed
        });
    }
    if state == ClipboardState::Matches {
        ui.set_query("clipboard".into());
        items.retain(|item| item.title.contains("clipboard"));
    } else {
        ui.set_pinned_count(1);
    }
    ui.set_items(model(items));
    ui.set_selection(
        if expand_image || matches!(state, ClipboardState::Image | ClipboardState::Narrow) {
            2
        } else {
            1
        },
    );
    ui.set_expanded(
        expand_image || matches!(state, ClipboardState::Preview | ClipboardState::Details),
    );
    if matches!(state, ClipboardState::Protected | ClipboardState::Remote) {
        ui.set_privacy(ClipboardPrivacyState {
            active: true,
            paused: true,
            hidden: true,
            remote: state == ClipboardState::Remote,
            ..ClipboardPrivacyState::default()
        });
    } else if state == ClipboardState::Paused {
        ui.set_privacy(ClipboardPrivacyState {
            paused: true,
            minutes: 15,
            ..ClipboardPrivacyState::default()
        });
    }
}

fn prepare_screenshot_editor(
    runtime: &SnapshotRuntime,
    size: (u32, u32),
    state: ScreenshotPreviewState,
    dark: bool,
) -> Result<ScreenshotEditorWindow, Box<dyn Error>> {
    let ui = if let ScreenshotPreviewState::Capture(CapturePreview::Workspace(scale)) = state {
        let workspace = create_main(runtime, 0, "", size, scale, dark)?;
        workspace.window().set_maximized(true);
        let frame = runtime.render(workspace.window())?;
        let ui = empty_screenshot_editor()?;
        runtime.set_size(ui.window(), size, f32::from(scale))?;
        load_capture_frame(&ui, &frame, CaptureTarget::Area)?;
        ui
    } else {
        editor_with_fixture(runtime, size)?
    };
    apply_screenshot_preview_state(&ui, state)?;
    Ok(ui)
}

// Use the real capture path: bypassing the editor document hides any loss
// of detail between the original desktop pixels and the displayed image.
fn load_capture_frame(
    ui: &ScreenshotEditorWindow,
    frame: &RenderedFrame,
    target: CaptureTarget,
) -> Result<(), Box<dyn Error>> {
    let source = ScreenshotDocument::from_rgba(
        frame.width().try_into()?,
        frame.height().try_into()?,
        frame.rgba8(),
    )?;
    let editor = ScreenshotEditorDocument::for_capture(source, target);
    ui.set_capture_mode(true);
    ui.set_window_capture(target == CaptureTarget::Window);
    ui.set_source_width(i32::try_from(editor.width())?);
    ui.set_source_height(i32::try_from(editor.height())?);
    ui.set_screenshot_image(Image::from_rgba8(editor.slint_pixel_buffer()));
    ui.invoke_reset_editor();
    Ok(())
}

fn empty_screenshot_editor() -> Result<ScreenshotEditorWindow, slint::PlatformError> {
    let ui = ScreenshotEditorWindow::new()?;
    ui.global::<OksydTheme>().set_force_dark(true);
    ui.global::<OksydTheme>().set_reduce_motion(true);
    Ok(ui)
}

fn editor_with_fixture(
    runtime: &SnapshotRuntime,
    size: (u32, u32),
) -> Result<ScreenshotEditorWindow, Box<dyn Error>> {
    let ui = empty_screenshot_editor()?;
    runtime.set_size(ui.window(), size, 1.0)?;

    let fixture = screenshot_fixture();
    ui.set_source_width(i32::try_from(fixture.size().width)?);
    ui.set_source_height(i32::try_from(fixture.size().height)?);
    ui.set_screenshot_image(fixture);
    ui.invoke_reset_editor();
    ui.set_selection_x(0.16);
    ui.set_selection_y(0.14);
    ui.set_selection_width(0.62);
    ui.set_selection_height(0.58);
    settle_window(ui.window())?;
    Ok(ui)
}

fn apply_screenshot_preview_state(
    ui: &ScreenshotEditorWindow,
    state: ScreenshotPreviewState,
) -> Result<(), Box<dyn Error>> {
    let annotation_start = LogicalPosition::new(420.0, 220.0);
    let annotation_end = LogicalPosition::new(800.0, 420.0);

    match state {
        ScreenshotPreviewState::Ready => {}
        ScreenshotPreviewState::ArrowDraft => {
            ui.set_active_tool(ScreenshotTool::Arrow.code());
            ui.set_annotation_color(1);
            ui.set_annotation_weight(2);
            begin_pointer_drag(ui.window(), annotation_start, annotation_end);
        }
        ScreenshotPreviewState::BrushDraft => {
            ui.set_active_tool(ScreenshotTool::Brush.code());
            ui.set_annotation_color(1);
            ui.set_annotation_weight(1);
            ui.on_begin_brush(|_, _, _, _, _, _| true);
            begin_pointer_drag(ui.window(), annotation_start, annotation_end);
            ui.invoke_apply_brush_draft(AnnotationDraftPreview {
                valid: true,
                image: brush_stroke_fixture(),
                x: 0.24,
                y: 0.22,
                width: 0.45,
                height: 0.38,
            });
        }
        ScreenshotPreviewState::HighlightDraft => {
            ui.set_active_tool(ScreenshotTool::Highlight.code());
            begin_pointer_drag(ui.window(), annotation_start, annotation_end);
        }
        ScreenshotPreviewState::BlurDraft => {
            ui.set_active_tool(ScreenshotTool::Blur.code());
            begin_pointer_drag(ui.window(), annotation_start, annotation_end);
        }
        ScreenshotPreviewState::PixelateDraft => {
            ui.set_active_tool(ScreenshotTool::Pixelate.code());
            begin_pointer_drag(ui.window(), annotation_start, annotation_end);
        }
        ScreenshotPreviewState::Capture(state) => apply_capture_preview(ui, state)?,
        ScreenshotPreviewState::TextEntryGerman => {
            ui.set_active_tool(ScreenshotTool::Text.code());
            dispatch_pointer_drag(ui.window(), annotation_start, annotation_end);
            ui.set_annotation_text("Datenschutzbereich hervorheben".into());
        }
        ScreenshotPreviewState::TextCommitted => {
            ui.set_screenshot_image(annotate_text(&ui.get_screenshot_image())?);
        }
        ScreenshotPreviewState::SelectedAnnotation => {
            ui.set_screenshot_image(selected_rectangle_fixture());
            ui.set_active_tool(ScreenshotTool::Select.code());
            ui.set_selected_annotation_index(2);
            ui.set_selected_annotation_x(0.28);
            ui.set_selected_annotation_y(0.25);
            ui.set_selected_annotation_width(0.31);
            ui.set_selected_annotation_height(0.22);
            ui.set_selected_annotation_supports_color(true);
            ui.set_selected_annotation_supports_weight(true);
            ui.set_selected_annotation_resizable(true);
            ui.set_selected_annotation_tool(ScreenshotTool::Rectangle.code());
            ui.set_annotation_color(1);
            ui.set_annotation_weight(2);
            ui.set_can_undo(true);
        }
        ScreenshotPreviewState::Busy => {
            let message = ui.global::<I18n>().invoke_screenshot_applying_edit();
            ui.set_status_text(message);
            ui.set_busy(true);
        }
        ScreenshotPreviewState::Recognizing => {
            let message = ui.global::<I18n>().invoke_screenshot_recognizing_text();
            ui.set_status_text(message);
            ui.set_busy(true);
            ui.set_busy_cancelable(true);
        }
        ScreenshotPreviewState::Error => {
            let message = ui.global::<I18n>().invoke_screenshot_save_failed();
            ui.invoke_present_status(message, true);
        }
        ScreenshotPreviewState::Shortcuts => {
            ui.set_show_shortcuts(true);
        }
    }
    Ok(())
}

fn annotate_text(fixture: &Image) -> Result<Image, Box<dyn Error>> {
    let pixels = fixture.to_rgba8().ok_or("missing screenshot fixture")?;
    let source = ScreenshotDocument::from_rgba(
        pixels.width().try_into()?,
        pixels.height().try_into()?,
        pixels.as_bytes(),
    )?;
    let mut editor = ScreenshotEditorDocument::new(source);
    for (y, height, label) in [
        (
            0.25,
            0.042,
            "Open workspace  \u{00b7}  \u{6253}\u{5f00}\u{5de5}\u{4f5c}\u{533a}",
        ),
        (0.40, 0.078, "Screenshot speichern\nStrg + S"),
    ] {
        if !editor.apply(AnnotationTool::Step, 0.25, y, 0.25, y)
            || !editor.apply_text(label, 0.28, y - 0.018, 0.53, y - 0.018 + height)
        {
            return Err("failed to apply screenshot annotation".into());
        }
    }
    Ok(Image::from_rgba8(editor.slint_pixel_buffer()))
}

fn apply_capture_preview(
    ui: &ScreenshotEditorWindow,
    state: CapturePreview,
) -> Result<(), Box<dyn Error>> {
    ui.set_capture_mode(true);
    ui.invoke_begin_area_selection();
    if state != CapturePreview::Awaiting {
        settle_window(ui.window())?;
    }
    let start = LogicalPosition::new(600., 330.);
    let end = LogicalPosition::new(850., 500.);
    match state {
        CapturePreview::Awaiting => {}
        CapturePreview::Dragging => begin_pointer_drag(ui.window(), start, end),
        CapturePreview::Ready => dispatch_pointer_drag(ui.window(), start, end),
        CapturePreview::Bottom => dispatch_pointer_drag(
            ui.window(),
            LogicalPosition::new(1250., 793.),
            LogicalPosition::new(800., 574.),
        ),
        CapturePreview::Hover => ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(1268., 792.),
        }),
        CapturePreview::Full => {
            ui.invoke_reset_selection();
            ui.set_active_tool(ScreenshotTool::Crop.code());
        }
        CapturePreview::Text => {
            dispatch_pointer_drag(ui.window(), start, end);
            ui.set_active_tool(ScreenshotTool::Text.code());
            let point = LogicalPosition::new(655., 380.);
            dispatch_pointer_drag(ui.window(), point, point);
            ui.set_annotation_text("Review section".into());
        }
        CapturePreview::Workspace(_) => {
            dispatch_pointer_drag(
                ui.window(),
                LogicalPosition::new(205., 154.),
                LogicalPosition::new(1257., 435.),
            );
        }
        CapturePreview::Tools => {
            dispatch_pointer_drag(
                ui.window(),
                LogicalPosition::new(82., 36.),
                LogicalPosition::new(372., 280.),
            );
            ui.set_active_tool(ScreenshotTool::Arrow.code());
        }
    }
    Ok(())
}

fn screenshot_fixture() -> Image {
    thread_local! {
        static DESKTOP: Image = desktop_gradient();
    }
    DESKTOP.with(Clone::clone)
}

fn desktop_gradient() -> Image {
    const WIDTH: u32 = 1440;
    const HEIGHT: u32 = 900;
    let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(WIDTH, HEIGHT);
    let (rows, _) = pixels
        .make_mut_slice()
        .as_chunks_mut::<{ WIDTH as usize }>();
    for (y, row) in (0..HEIGHT).zip(rows) {
        let green = 34 + y * 48 / HEIGHT;
        for (x, pixel) in (0..WIDTH).zip(row) {
            let panel = (x / 180 + y / 150) % 2;
            *pixel = Rgba8Pixel {
                r: u8::try_from(28 + x * 42 / WIDTH + panel * 14).unwrap(),
                g: u8::try_from(green + panel * 10).unwrap(),
                b: u8::try_from(58 + (x + y) * 46 / (WIDTH + HEIGHT)).unwrap(),
                a: 255,
            };
        }
    }
    Image::from_rgba8(pixels)
}

fn selected_rectangle_fixture() -> Image {
    const LEFT: usize = 403;
    const RIGHT: usize = 849;
    const TOP: usize = 225;
    const BOTTOM: usize = 423;
    const RADIUS: usize = 7;
    let ink = Rgba8Pixel {
        r: 255,
        g: 92,
        b: 108,
        a: 255,
    };
    let mut pixels = screenshot_fixture()
        .to_rgba8()
        .expect("RGBA desktop fixture");
    let width = pixels.width() as usize;
    for (y, row) in pixels.make_mut_slice().chunks_exact_mut(width).enumerate() {
        if y.abs_diff(TOP) <= RADIUS || y.abs_diff(BOTTOM) <= RADIUS {
            row[LEFT..=RIGHT].fill(ink);
        }
        if (TOP..=BOTTOM).contains(&y) {
            for x in [LEFT, RIGHT] {
                row[x - RADIUS..=x + RADIUS].fill(ink);
            }
        }
    }
    Image::from_rgba8(pixels)
}

fn brush_stroke_fixture() -> Image {
    const WIDTH: u32 = 648;
    const HEIGHT: u32 = 342;
    let mut pixels = SharedPixelBuffer::<Rgba8Pixel>::new(WIDTH, HEIGHT);
    let points = [
        (24, 245),
        (82, 132),
        (142, 74),
        (207, 112),
        (255, 226),
        (321, 271),
        (387, 204),
        (444, 91),
        (510, 58),
        (575, 132),
        (624, 247),
    ];
    for segment in points.windows(2) {
        draw_fixture_stroke(&mut pixels, segment[0], segment[1], 6);
    }
    Image::from_rgba8(pixels)
}

fn draw_fixture_stroke(
    pixels: &mut SharedPixelBuffer<Rgba8Pixel>,
    start: (i32, i32),
    end: (i32, i32),
    radius: i32,
) {
    let (mut x, mut y) = start;
    let delta_x = (end.0 - start.0).abs();
    let step_x = if start.0 < end.0 { 1 } else { -1 };
    let delta_y = -(end.1 - start.1).abs();
    let step_y = if start.1 < end.1 { 1 } else { -1 };
    let mut error = delta_x + delta_y;
    loop {
        draw_fixture_disc(pixels, x, y, radius);
        if (x, y) == end {
            break;
        }
        let doubled_error = error * 2;
        if doubled_error >= delta_y {
            error += delta_y;
            x += step_x;
        }
        if doubled_error <= delta_x {
            error += delta_x;
            y += step_y;
        }
    }
}

fn draw_fixture_disc(
    pixels: &mut SharedPixelBuffer<Rgba8Pixel>,
    center_x: i32,
    center_y: i32,
    radius: i32,
) {
    let width = i32::try_from(pixels.width()).unwrap_or(i32::MAX);
    let height = i32::try_from(pixels.height()).unwrap_or(i32::MAX);
    let data = pixels.make_mut_slice();
    for y in (center_y - radius).max(0)..=(center_y + radius).min(height - 1) {
        for x in (center_x - radius).max(0)..=(center_x + radius).min(width - 1) {
            let delta_x = x - center_x;
            let delta_y = y - center_y;
            if delta_x * delta_x + delta_y * delta_y > radius * radius {
                continue;
            }
            let index = usize::try_from(y * width + x).unwrap_or_default();
            data[index] = Rgba8Pixel {
                r: 255,
                g: 92,
                b: 108,
                a: 255,
            };
        }
    }
}

fn settle_window(window: &slint::Window) -> Result<(), Box<dyn Error>> {
    slint::platform::update_timers_and_animations();
    window.request_redraw();
    let _ = window.take_snapshot()?;
    Ok(())
}

fn begin_pointer_drag(window: &slint::Window, start: LogicalPosition, end: LogicalPosition) {
    window.dispatch_event(WindowEvent::PointerMoved { position: start });
    window.dispatch_event(WindowEvent::PointerPressed {
        position: start,
        button: PointerEventButton::Left,
    });
    window.dispatch_event(WindowEvent::PointerMoved { position: end });
}

fn dispatch_pointer_drag(window: &slint::Window, start: LogicalPosition, end: LogicalPosition) {
    begin_pointer_drag(window, start, end);
    window.dispatch_event(WindowEvent::PointerReleased {
        position: end,
        button: PointerEventButton::Left,
    });
}

fn create_passkey(
    runtime: &SnapshotRuntime,
    state: &str,
    dark: bool,
) -> Result<PasskeyPrompt, Box<dyn Error>> {
    let ui = PasskeyPrompt::new()?;
    ui.global::<OksydTheme>().set_force_dark(dark);
    ui.global::<OksydTheme>().set_reduce_motion(true);
    let messages = ui.global::<I18n>();
    let setup_vault = matches!(state, "setup" | "setup-mismatch");
    ui.set_operation_title(if setup_vault {
        messages.invoke_save_passkey()
    } else {
        messages.invoke_use_passkey()
    });
    ui.set_site_name("GitHub".into());
    ui.set_origin("https://github.com".into());
    ui.set_account_name(if setup_vault { "work@example.com" } else { "" }.into());
    ui.set_setup_vault(setup_vault);
    if state == "choices" {
        ui.set_show_choices(true);
        ui.set_choices(model(vec![
            PasskeyChoice {
                id: "work".into(),
                title: "work@example.com".into(),
                subtitle: "github.com".into(),
            },
            PasskeyChoice {
                id: "personal".into(),
                title: "hello@example.com".into(),
                subtitle: "github.com".into(),
            },
        ]));
    } else if state == "unavailable" {
        ui.set_blocking_message(messages.invoke_no_passkey_for_site());
    } else if state == "error" {
        ui.set_error_text(messages.invoke_vault_unlock_failed());
    } else if state == "setup-mismatch" {
        ui.set_password("correct horse battery staple".into());
        ui.set_password_policy_valid(true);
        ui.set_password_confirmation("correct horse battery sample".into());
    }
    runtime.use_preferred_size(ui.window(), 1.0)?;
    Ok(ui)
}

fn sample_application_actions() -> Vec<ApplicationActionItem> {
    vec![
        ApplicationActionItem {
            id: "new-window".into(),
            label: preview_text("New window", "新建窗口", "Neues Fenster").into(),
            visible: true,
            preferred: true,
        },
        ApplicationActionItem {
            id: "private-window".into(),
            label: preview_text(
                "New private window",
                "新建隐私窗口",
                "Neues privates Fenster",
            )
            .into(),
            visible: true,
            preferred: false,
        },
        ApplicationActionItem {
            id: "profile-manager".into(),
            label: preview_text("Manage profiles", "管理配置文件", "Profile verwalten").into(),
            visible: false,
            preferred: false,
        },
    ]
}

fn sample_main_applications(overlay: &str) -> Result<Vec<ApplicationItem>, Box<dyn Error>> {
    let mut applications = vec![
        ApplicationItem {
            id: "firefox.desktop".into(),
            launch_actions: model(
                sample_application_actions()
                    .into_iter()
                    .filter(|action| action.visible)
                    .collect(),
            ),
            favorite: true,
            glyph: "F".into(),
            icon: preview_icon("browser.svg")?,
            title: "Firefox".into(),
            subtitle: preview_text("Web browser", "网页浏览器", "Webbrowser").into(),
            ..Default::default()
        },
        ApplicationItem {
            id: "org.gnome.TextEditor.desktop".into(),
            favorite: true,
            glyph: "T".into(),
            icon: preview_icon("text-editor.svg")?,
            title: preview_text("Text Editor", "文本编辑器", "Texteditor").into(),
            subtitle: preview_text(
                "Edit plain text files",
                "编辑纯文本文件",
                "Textdateien bearbeiten",
            )
            .into(),
            ..Default::default()
        },
        ApplicationItem {
            id: "org.gnome.Terminal.desktop".into(),
            favorite: true,
            glyph: ">_".into(),
            icon: slint::Image::default(),
            title: preview_text("Terminal", "终端", "Terminal").into(),
            subtitle: preview_text("Command line", "命令行", "Befehlszeile").into(),
            ..Default::default()
        },
        ApplicationItem {
            id: "org.gnome.Nautilus.desktop".into(),
            glyph: preview_text("F", "文", "D").into(),
            icon: preview_icon("files.svg")?,
            title: preview_text("Files", "文件", "Dateien").into(),
            subtitle: preview_text("File manager", "文件管理器", "Dateiverwaltung").into(),
            ..Default::default()
        },
        ApplicationItem {
            id: "org.gnome.Calculator.desktop".into(),
            glyph: "C".into(),
            icon: preview_icon("calculator.svg")?,
            title: preview_text("Calculator", "计算器", "Taschenrechner").into(),
            subtitle: preview_text(
                "Perform arithmetic, scientific, or financial calculations",
                "执行算术、科学或财务计算",
                "Arithmetische, wissenschaftliche oder finanzielle Berechnungen",
            )
            .into(),
            ..Default::default()
        },
        ApplicationItem {
            id: "org.gnome.Settings.desktop".into(),
            glyph: "⚙".into(),
            icon: preview_icon("settings.svg")?,
            title: preview_text("Settings", "设置", "Einstellungen").into(),
            subtitle: preview_text("System preferences", "系统偏好设置", "Systemeinstellungen")
                .into(),
            ..Default::default()
        },
    ];
    if matches!(overlay, "dense" | "keyboard-selection-scrolled") {
        for index in 1_u8..=18 {
            applications.push(ApplicationItem {
                id: format!("org.oksyd.Mock{index}.desktop").into(),
                glyph: char::from(b'A' + index % 26).to_string().into(),
                icon: slint::Image::default(),
                title: format!(
                    "{} {index:02}",
                    preview_text("Workspace", "工作台", "Arbeitsbereich")
                )
                .into(),
                subtitle: preview_text(
                    "Indexed desktop application",
                    "已索引的桌面应用",
                    "Indizierte Anwendung",
                )
                .into(),
                ..Default::default()
            });
        }
    } else if overlay == "application-search" {
        applications.retain(|application| application.id == "org.gnome.Calculator.desktop");
    } else if matches!(overlay, "empty" | "error") {
        applications.clear();
    }
    Ok(applications)
}

fn apply_shortcut_settings(ui: &MainWindow, overlay: &str) {
    ui.set_hotkey_status(ui.global::<I18n>().invoke_hotkey_ready());
    ui.set_clipboard_shortcut("Super + Shift + V".into());
    ui.set_screenshot_shortcut("Super + Shift + S".into());
    if matches!(overlay, "settings-clipboard" | "settings-clipboard-retry") {
        ui.set_clipboard_history_enabled(true);
    }
    match overlay {
        "settings-system-shortcuts" => {
            ui.set_system_shortcuts(true);
            ui.set_launcher_managed(true);
            ui.set_clipboard_managed(true);
            ui.set_screenshot_managed(true);
        }
        "settings-shortcut-setup" | "settings-clipboard-retry" => {
            ui.set_system_shortcuts(true);
            ui.set_clipboard_shortcut("".into());
            ui.set_clipboard_suggestion("Super + Shift + V".into());
            ui.set_screenshot_shortcut("".into());
            ui.set_screenshot_suggestion("Super + Shift + S".into());
            if overlay == "settings-clipboard-retry" {
                ui.set_launcher_managed(true);
                ui.set_clipboard_shortcut_error(true);
            } else {
                ui.set_hotkey_display("".into());
                ui.set_launcher_suggestion("Alt + Space".into());
            }
        }
        _ => {}
    }
}

fn apply_update_settings(ui: &MainWindow, overlay: &str) {
    use oksyd::ui::{UpdateDelivery, UpdateStatus, Updates};

    let updates = ui.global::<Updates>();
    updates.set_version("0.2.0".into());
    if overlay == "settings-update-manual" {
        updates.set_delivery(UpdateDelivery::MutableRelease);
        return;
    }
    updates.set_delivery(UpdateDelivery::InApp);
    updates.set_total_bytes(15 * 1024 * 1024);
    if overlay == "settings-update-download" {
        updates.set_downloaded_bytes(9 * 1024 * 1024);
        updates.set_status(UpdateStatus::Downloading);
    } else {
        updates.set_downloaded_bytes(updates.get_total_bytes());
        updates.set_status(UpdateStatus::Ready);
    }
}

fn create_main(
    runtime: &SnapshotRuntime,
    active_page: i32,
    overlay: &str,
    size: (u32, u32),
    scale_factor: u16,
    dark: bool,
) -> Result<MainWindow, Box<dyn Error>> {
    let ui = MainWindow::new()?;
    preview_inspector(&ui.global::<oksyd::ui::ClipboardInspector>());
    ui.global::<OksydTheme>().set_force_dark(dark);
    ui.global::<OksydTheme>().set_reduce_motion(true);
    runtime.set_size(ui.window(), size, f32::from(scale_factor))?;
    ui.invoke_prepare_entrance();
    ui.invoke_play_entrance();
    ui.set_app_version("0.1.0".into());
    ui.set_active_page(active_page);
    ui.set_settings_section(match overlay {
        "settings-search" => 1,
        "settings-clipboard" | "settings-clipboard-retry" => 2,
        "settings-commands" | "settings-shell-dirty" => 3,
        "settings-browser" => 4,
        "settings-data" | "config-import" => 5,
        "settings-about" => 6,
        "settings-update" | "settings-update-manual" | "settings-update-download" => {
            apply_update_settings(&ui, overlay);
            6
        }
        _ => 0,
    });
    let applications = sample_main_applications(overlay)?;
    ui.set_application_count(i32::try_from(applications.len())?);
    ui.set_application_favorite_count(i32::try_from(
        applications.iter().filter(|item| item.favorite).count(),
    )?);
    ui.set_applications(model(applications));
    ui.set_totp_clock_second(13);
    ui.set_totp_accounts(model(if overlay == "totp-search" {
        sample_totp_items().into_iter().take(1).collect()
    } else {
        sample_totp_items()
    }));
    if overlay == "application-search" {
        ui.set_application_query("cal".into());
    } else if overlay == "totp-search" {
        ui.set_totp_query("git".into());
    }
    let messages = ui.global::<I18n>();
    ui.set_status_text(messages.invoke_indexed_ubuntu_applications(6));
    apply_shortcut_settings(&ui, overlay);
    ui.set_tray_connected(true);
    ui.set_tray_status(messages.invoke_tray_connected());
    ui.set_autostart_enabled(true);
    ui.set_firefox_integration_ready(true);
    ui.set_firefox_integration_status(messages.invoke_firefox_ready());
    ui.set_passkey_vault_created(overlay != "passkey-setup");
    if overlay == "shortcuts-custom-hotkey" {
        ui.set_hotkey_display("Ctrl + Alt + K".into());
    }
    apply_main_overlay(&ui, overlay);
    apply_main_interaction(runtime, ui.window(), overlay)?;
    if overlay == "shortcuts" && active_page == 4 {
        apply_passkey_manager_overlay(&ui, "passkey-vault");
    }
    if active_page == 3 {
        apply_clipboard_workspace(runtime, &ui, overlay, dark)?;
    }
    if overlay == "totp-revealed" {
        ui.set_totp_revealed_id("github".into());
        ui.set_totp_revealed_value("482 913".into());
    }
    Ok(ui)
}

fn apply_clipboard_workspace(
    runtime: &SnapshotRuntime,
    ui: &MainWindow,
    overlay: &str,
    dark: bool,
) -> Result<(), Box<dyn Error>> {
    if matches!(
        overlay,
        "clipboard-list"
            | "clipboard-named"
            | "clipboard-image"
            | "clipboard-privacy"
            | "clipboard-clear"
            | "clipboard-excerpt"
            | "clipboard-transform"
            | "shortcuts"
            | "clipboard-combine"
            | "clipboard-temporary"
    ) {
        let state = if overlay == "clipboard-named" {
            ClipboardState::Named
        } else {
            ClipboardState::Image
        };
        let panel = create_clipboard(runtime, state, dark)?;
        ui.set_clipboard_history_enabled(true);
        ui.global::<oksyd::ui::ClipboardCleanup>()
            .on_preview(|scope, id| preview_removal(scope, &id));
        ui.set_clipboard_items(panel.get_items());
        ui.set_clipboard_pinned_count(panel.get_pinned_count());
        ui.set_clipboard_selection(if overlay == "clipboard-image" { 2 } else { 1 });
        ui.on_clipboard_preview_image(|_| screenshot_fixture());
        ui.on_clipboard_preview_text(|_| "Release notes\n\nDesktop shortcuts and clipboard history\n\n• Text and image previews\n• Keyboard navigation\n• Pinned items".into());
    }
    if overlay == "clipboard-named" {
        settle_window(ui.window())?;
        click_control(runtime, ui.window(), "clipboard-details-toggle")?;
    } else if overlay == "clipboard-transform" {
        let text = transform_fixture(&ui.global::<oksyd::ui::ClipboardTextTools>(), false);
        let mut item = ui.get_clipboard_items().row_data(1).unwrap();
        item.title = text.lines().next().unwrap().trim().into();
        ui.get_clipboard_items().set_row_data(1, item);
        ui.on_clipboard_preview_text(move |_| text.into());
        show_transform(runtime, ui.window())?;
    } else if overlay == "clipboard-excerpt" {
        let (text, query) = passage_fixture(&ui.global::<oksyd::ui::ClipboardTextTools>());
        let mut item = ui.get_clipboard_items().row_data(1).unwrap();
        item.title = text.lines().next().unwrap().into();
        ui.get_clipboard_items().set_row_data(1, item);
        ui.on_clipboard_preview_text(move |_| text.clone().into());
        show_passage(runtime, ui.window(), query)?;
    } else if overlay == "clipboard-match" {
        apply_clipboard_match(ui);
    } else if overlay == "clipboard-privacy" {
        ui.set_privacy(ClipboardPrivacyState {
            active: true,
            paused: true,
            hidden: true,
            ..ClipboardPrivacyState::default()
        });
    } else if overlay == "clipboard-temporary" {
        ui.global::<oksyd::ui::ClipboardTimer>().set_remaining(42);
    } else if overlay == "clipboard-combine" {
        preview_composition(
            &ui.global::<oksyd::ui::ClipboardComposer>(),
            &ui.get_clipboard_items(),
        );
    } else if overlay == "clipboard-clear" {
        ui.on_preview_clipboard_clear(|_, pins| clear_fixture(2 + i32::from(pins), 1, 1));
        ui.invoke_open_clipboard_preferences(true);
    }
    Ok(())
}

fn apply_clipboard_match(ui: &MainWindow) {
    let title = preview_text("Meeting notes", "项目会议纪要", "Sitzungsprotokoll");
    let query = preview_text("Release window", "发布窗口", "Freigabezeitraum");
    let hit = format!("{query} · 14:00 – 16:00");
    let mut before = format!("{title}\n\n");
    let task = preview_text("Review changes", "核对本周变更", "Änderungen prüfen");
    for day in 1..=24 {
        writeln!(before, "06/{day:02}    {task}").unwrap();
    }
    let after = preview_text(
        "Confirm the schedule",
        "确认各平台发布顺序",
        "Zeitplan bestätigen",
    );
    let mut original = format!("{before}\n{hit}\n\n{after}\n");
    for index in 1..=20 {
        writeln!(original, "• {task} #{index}").unwrap();
    }
    ui.set_clipboard_history_enabled(true);
    ui.set_clipboard_query(query.into());
    ui.set_clipboard_items(model(vec![ClipboardItem {
        id: "73".into(),
        title: title.into(),
        snippet: format!("… {hit}").into(),
        age: ui.global::<I18n>().invoke_search_captured_just_now(),
        can_save: true,
        saved: true,
        ..Default::default()
    }]));
    writeln!(original, "\n{query} · 17:30 – 19:00").unwrap();
    let content = original.clone();
    ui.on_clipboard_preview_text(move |_| content.clone().into());
    ui.global::<oksyd::ui::ClipboardInspector>()
        .on_matches(move |_, query| {
            let hits = original.match_indices(query.as_str()).collect::<Vec<_>>();
            let count = i32::try_from(hits.len()).unwrap();
            model(
                hits.into_iter()
                    .enumerate()
                    .map(|(index, (start, word))| oksyd::ui::ClipboardMatch {
                        start: i32::try_from(start).unwrap(),
                        end: i32::try_from(start + word.len()).unwrap(),
                        index: i32::try_from(index + 1).unwrap(),
                        count,
                    })
                    .collect(),
            )
        });
}

fn click_control(
    runtime: &SnapshotRuntime,
    window: &slint::Window,
    id: &str,
) -> Result<(), InteractionError> {
    runtime.click(&runtime.find_by_id(window, id)?)
}

fn apply_main_interaction(
    runtime: &SnapshotRuntime,
    window: &slint::Window,
    overlay: &str,
) -> Result<(), Box<dyn Error>> {
    match overlay {
        "keyboard-selection" | "keyboard-selection-scrolled" => {
            settle_window(window)?;
            runtime.shortcut(window, &[Key::Control], 'f')?;
            let steps = if overlay == "keyboard-selection-scrolled" {
                14
            } else {
                1
            };
            for _ in 0..steps {
                runtime.press_key(window, Key::DownArrow)?;
            }
        }
        "app-actions" | "app-menu" | "hotkey-recording" => {
            settle_window(window)?;
            let id = match overlay {
                "app-actions" => "application-more-firefox.desktop",
                "app-menu" => "workspace-menu",
                _ => "settings-hotkey",
            };
            click_control(runtime, window, id)?;
        }
        "row-hover" => {
            settle_window(window)?;
            runtime.hover(&runtime.find_by_id(window, "totp-account-cloudflare")?)?;
        }
        _ => {}
    }
    Ok(())
}

fn sample_totp_items() -> Vec<TotpItem> {
    vec![
        TotpItem {
            id: "github".into(),
            title: "GitHub".into(),
            subtitle: "work@example.com".into(),
            issuer: "GitHub".into(),
            account_name: "work@example.com".into(),
            glyph: "G".into(),
            algorithm: 0,
            digits: 6,
            period: 30,
            can_move_down: true,
            ..Default::default()
        },
        TotpItem {
            id: "cloudflare".into(),
            title: "Cloudflare".into(),
            subtitle: "admin@example.com".into(),
            issuer: "Cloudflare".into(),
            tone: 1,
            account_name: "admin@example.com".into(),
            glyph: "C".into(),
            algorithm: 0,
            digits: 6,
            period: 30,
            can_move_up: true,
            can_move_down: true,
            ..Default::default()
        },
        TotpItem {
            id: "aws".into(),
            title: "AWS".into(),
            subtitle: "production".into(),
            issuer: "AWS".into(),
            tone: 2,
            account_name: "production".into(),
            glyph: "A".into(),
            algorithm: 0,
            digits: 6,
            period: 30,
            can_move_up: true,
            ..Default::default()
        },
    ]
}

fn apply_main_overlay(ui: &MainWindow, overlay: &str) {
    if overlay.starts_with("passkey-") {
        apply_passkey_manager_overlay(ui, overlay);
        return;
    }
    if matches!(overlay, "totp-edit" | "totp-edit-error") {
        ui.invoke_open_edit_totp_form(
            "github".into(),
            "work@example.com".into(),
            "GitHub".into(),
            0,
            6,
            30,
        );
        if overlay == "totp-edit-error" {
            ui.set_totp_issuer("GitHub, Inc.".into());
            ui.set_totp_form_error(ui.global::<I18n>().invoke_totp_update_failed());
        }
    } else if matches!(overlay, "totp" | "totp-error") {
        ui.set_totp_issuer("GitHub".into());
        ui.set_totp_name("work@example.com".into());
        ui.set_totp_secret("JBSWY3DPEHPK3PXP".into());
        if overlay == "totp-error" {
            ui.set_totp_form_error(ui.global::<I18n>().invoke_totp_add_failed());
        }
        ui.set_show_totp_form(true);
    } else if matches!(overlay, "delete" | "delete-busy" | "delete-error") {
        ui.set_pending_delete_id("github".into());
        ui.set_pending_delete_title("GitHub".into());
        if overlay == "delete-busy" {
            ui.set_busy(true);
        } else if overlay == "delete-error" {
            ui.set_totp_delete_error(ui.global::<I18n>().invoke_totp_delete_failed());
        }
        ui.set_show_delete_confirmation(true);
    } else if matches!(overlay, "export" | "import" | "review") {
        ui.set_totp_backup_mode(match overlay {
            "import" => 1,
            "review" => 2,
            _ => 0,
        });
        if overlay == "review" {
            ui.set_totp_backup_preview_total(4);
            ui.set_totp_backup_preview_duplicates(1);
            ui.set_totp_backup_preview(
                "GitHub · work@example.com\nCloudflare · admin@example.com\nAWS · production\nFigma · design".into(),
            );
        }
        ui.set_show_totp_backup(true);
    } else if overlay == "arrange" {
        ui.set_totp_arrange_mode(true);
    } else if matches!(overlay, "application-details" | "application-details-error") {
        apply_application_details_overlay(ui, overlay == "application-details-error");
    } else if matches!(
        overlay,
        "bulk-delete" | "bulk-delete-busy" | "bulk-delete-error"
    ) {
        apply_bulk_delete_overlay(ui, overlay);
    } else if overlay == "error" {
        ui.set_status_error(true);
        ui.set_status_text(ui.global::<I18n>().invoke_application_index_failed());
    } else if overlay == "status-success" {
        ui.invoke_present_status(ui.global::<I18n>().invoke_setting_saved(), false);
    } else if overlay == "status-error" {
        ui.invoke_present_status(ui.global::<I18n>().invoke_setting_save_failed(), true);
    } else if matches!(overlay, "settings-busy" | "main-busy") {
        ui.set_busy(true);
        ui.invoke_present_status(ui.global::<I18n>().invoke_operation_in_progress(), false);
    } else if overlay == "settings-shell-dirty" {
        ui.set_shell_saved_executable("/bin/bash".into());
        ui.set_shell_executable("/usr/bin/fish".into());
    } else if overlay == "tray-connecting" {
        ui.set_tray_connected(false);
        ui.set_tray_error(false);
        ui.set_tray_status(ui.global::<I18n>().invoke_connecting());
    } else if overlay == "tray-error" {
        ui.set_tray_connected(false);
        ui.set_tray_error(true);
        ui.set_tray_status(ui.global::<I18n>().invoke_tray_unavailable());
    } else if overlay == "config-import" {
        ui.set_config_import_favorites(7);
        ui.set_config_import_application_preferences(4);
        ui.set_config_import_local_paths(3);
        ui.set_config_import_unavailable_paths(1);
        ui.set_show_config_import(true);
    } else if matches!(overlay, "shortcuts" | "shortcuts-custom-hotkey") {
        ui.set_show_shortcuts(true);
    }
}

fn apply_application_details_overlay(ui: &MainWindow, error: bool) {
    ui.set_selected_application(ApplicationItem {
        source: ui.global::<I18n>().invoke_application_source_system(),
        source_path: "/usr/share/applications/firefox.desktop".into(),
        icon_status: ui.global::<I18n>().invoke_application_icon_found(),
        keywords: "browser, web".into(),
        ..ui.get_applications().row_data(0).unwrap_or_default()
    });
    ui.set_application_keywords("browser, web".into());
    ui.set_application_saved_keywords("browser, web".into());
    if error {
        ui.set_application_alias("Daily browser".into());
        ui.set_application_details_error(
            ui.global::<I18n>()
                .invoke_application_preference_save_failed(),
        );
    }
    ui.set_application_actions(model(sample_application_actions()));
    ui.set_show_application_details(true);
}

fn apply_bulk_delete_overlay(ui: &MainWindow, overlay: &str) {
    ui.set_totp_arrange_mode(true);
    ui.set_totp_selected_count(2);
    if overlay == "bulk-delete-error" {
        ui.set_bulk_totp_delete_error(ui.global::<I18n>().invoke_totp_delete_failed());
    }
    ui.set_busy(overlay == "bulk-delete-busy");
    ui.set_show_bulk_totp_delete(true);
}

fn apply_passkey_manager_overlay(ui: &MainWindow, overlay: &str) {
    ui.set_active_page(4);
    if matches!(overlay, "passkey-setup" | "passkey-locked") {
        ui.set_passkey_manager_mode(0);
    } else {
        ui.set_passkey_manager_unlocked(true);
        ui.set_passkey_manager_mode(match overlay {
            "passkey-change" => 2,
            "passkey-delete" => 4,
            "passkey-backup-password" => 5,
            "passkey-backup-review" => 6,
            _ => 1,
        });
        if overlay == "passkey-backup-review" {
            ui.set_passkey_backup_preview_total(4);
            ui.set_passkey_backup_preview_sites(3);
            ui.set_passkey_backup_preview(
                concat!(
                    "work@example.com · github.com\n",
                    "admin@example.org · accounts.example.org\n",
                    "personal · example.com",
                )
                .into(),
            );
        }
        ui.set_passkey_credentials(model(vec![
            PasskeyItem {
                id: "github-work".into(),
                title: "github.com".into(),
                subtitle: "work@example.com".into(),
                activity: "2026-12-12 10:36".into(),
                created: "2026-11-06".into(),
            },
            PasskeyItem {
                id: "example-admin".into(),
                title: "accounts.example.org".into(),
                subtitle: "admin@example.org".into(),
                activity: ui.global::<I18n>().invoke_passkey_never_used(),
                created: "2026-12-04".into(),
            },
        ]));
        if overlay == "passkey-vault-search" {
            ui.set_passkey_query("github".into());
            ui.set_passkey_credentials(model(vec![PasskeyItem {
                id: "github-work".into(),
                title: "github.com".into(),
                subtitle: "work@example.com".into(),
                activity: "2026-12-12 10:36".into(),
                created: "2026-11-06".into(),
            }]));
        }
    }
    ui.set_show_passkey_manager(true);
}

fn create_launcher(
    runtime: &SnapshotRuntime,
    overlay: &str,
    size: (u32, u32),
    scale_factor: u16,
    dark: bool,
) -> Result<LauncherWindow, Box<dyn Error>> {
    let ui = LauncherWindow::new()?;
    ui.global::<OksydTheme>().set_force_dark(dark);
    ui.global::<OksydTheme>().set_reduce_motion(true);
    runtime.set_size(ui.window(), size, f32::from(scale_factor))?;
    ui.set_clipboard_history_enabled(overlay != "clipboard-off");
    ui.set_query(launcher_query(overlay).into());
    ui.set_results(model(launcher_results(overlay)?));
    if overlay == "clipboard-temporary" {
        ui.global::<oksyd::ui::ClipboardTimer>().set_remaining(42);
        ui.on_clipboard_preview_text(|_, _| "Release notes".into());
    }
    configure_launcher_state(&ui, overlay);
    prepare_scrolled_launcher(&ui, overlay)?;
    Ok(ui)
}

fn launcher_query(overlay: &str) -> &str {
    match overlay {
        "shell" | "shell-running" | "shell-scrolled" => "> cargo test",
        "clipboard-image" | "clipboard-off" | "clipboard-temporary" => ";",
        "multi-actions" => "/ design",
        "empty" | "error" | "operation-error" => {
            preview_text("missing command", "不存在的命令", "unbekannter Befehl")
        }
        _ => "fi",
    }
}

fn clipboard_text_result() -> ResultItem {
    ResultItem {
        kind: ResultKind::Clipboard,
        id: "clipboard-7".into(),
        clipboard_id: "7".into(),
        title: "Release notes".into(),
        subtitle: preview_text("Text · Just now", "文字 · 刚刚", "Text · Gerade eben").into(),
        badge: "CLIP".into(),
        glyph: "T".into(),
        secondary_action: preview_text("Pin", "固定", "Anheften").into(),
        secondary_glyph: "★".into(),
        ..Default::default()
    }
}

fn launcher_results(overlay: &str) -> Result<Vec<ResultItem>, Box<dyn Error>> {
    if overlay == "multi-actions" {
        return Ok(vec![ResultItem {
            kind: ResultKind::Path,
            id: "file:design-notes".into(),
            title: "Design notes.png".into(),
            subtitle: "/home/oksyd/Pictures".into(),
            badge: "FILE".into(),
            glyph: "▤".into(),
            secondary_action: preview_text(
                "Show file location",
                "显示文件位置",
                "Dateispeicherort anzeigen",
            )
            .into(),
            secondary_glyph: "↗".into(),
            ..Default::default()
        }]);
    }
    if overlay == "clipboard-temporary" {
        return Ok(vec![clipboard_text_result()]);
    }
    if overlay == "clipboard-image" {
        let preview = screenshot_fixture();
        return Ok(vec![ResultItem {
            kind: ResultKind::Clipboard,
            id: "clipboard-1".into(),
            title: "1440 × 900".into(),
            subtitle: preview_text("Image · Just now", "图片 · 刚刚", "Bild · Gerade eben").into(),
            badge: "CLIP".into(),
            glyph: "▧".into(),
            icon: preview,
            clipboard_id: "1".into(),
            secondary_action: preview_text("Edit image", "编辑图片", "Bild bearbeiten").into(),
            secondary_glyph: "✎".into(),
            pinnable: false,
            pinned: false,
        }]);
    }
    let mut results = vec![
        launcher_application_result(
            "firefox",
            "Firefox",
            preview_text("Web browser", "网页浏览器", "Webbrowser"),
            "F",
            preview_icon("browser.svg")?,
            true,
        ),
        launcher_application_result(
            "files",
            preview_text("Files", "文件", "Dateien"),
            preview_text("File manager", "文件管理器", "Dateiverwaltung"),
            preview_text("F", "文", "D"),
            preview_icon("files.svg")?,
            false,
        ),
        launcher_application_result(
            "figma",
            "Figma",
            preview_text("Interface design", "界面设计", "Oberflächendesign"),
            "Fi",
            slint::Image::default(),
            false,
        ),
        launcher_code_result(),
    ];
    if matches!(overlay, "dense" | "scrolled" | "scrolled-actions") {
        for index in 0..8 {
            let number = index + 5;
            results.push(launcher_application_result(
                &format!("application-{number}"),
                &format!("Application {number}"),
                &format!("io.oksyd.preview.Application{number}"),
                &number.to_string(),
                slint::Image::default(),
                false,
            ));
        }
    }
    if matches!(
        overlay,
        "empty" | "error" | "operation-error" | "clipboard-off"
    ) {
        results.clear();
    }
    Ok(results)
}

fn launcher_code_result() -> ResultItem {
    ResultItem {
        kind: ResultKind::Code,
        id: "totp-github".into(),
        title: "GitHub · work@example.com".into(),
        subtitle: preview_text(
            "Copy the current verification code",
            "复制当前验证码",
            "Aktuellen Bestätigungscode kopieren",
        )
        .into(),
        badge: "TOTP".into(),
        glyph: "6×".into(),
        secondary_action: preview_text(
            "Manage TOTP accounts",
            "管理 TOTP 账户",
            "TOTP-Konten verwalten",
        )
        .into(),
        secondary_glyph: "⚙".into(),
        pinnable: true,
        ..Default::default()
    }
}

fn launcher_application_result(
    id: &str,
    title: &str,
    subtitle: &str,
    glyph: &str,
    icon: slint::Image,
    pinned: bool,
) -> ResultItem {
    ResultItem {
        kind: ResultKind::Application,
        id: id.into(),
        title: title.into(),
        subtitle: subtitle.into(),
        badge: preview_text("APP", "应用", "APP").into(),
        glyph: glyph.into(),
        icon,
        clipboard_id: "".into(),
        secondary_action: preview_text(
            "Show application location",
            "显示应用位置",
            "Speicherort der Anwendung anzeigen",
        )
        .into(),
        secondary_glyph: "↗".into(),
        pinnable: true,
        pinned,
    }
}

fn configure_launcher_state(ui: &LauncherWindow, overlay: &str) {
    let messages = ui.global::<I18n>();
    ui.set_selected_index(match overlay {
        "scrolled" => 8,
        "scrolled-actions" => 11,
        _ => 0,
    });
    ui.set_status_error(matches!(overlay, "error" | "operation-error"));
    ui.set_status_text(match overlay {
        "empty" => preview_text("No matching results", "没有匹配结果", "Keine Ergebnisse").into(),
        "error" => messages.invoke_application_index_failed(),
        "operation-error" => messages.invoke_result_copy_failed(),
        "totp-error" => messages.invoke_totp_add_failed(),
        "totp-busy" => messages.invoke_totp_saving(),
        "dense" | "scrolled" | "scrolled-actions" => {
            preview_text("12 results", "12 个结果", "12 Ergebnisse").into()
        }
        "clipboard-image" | "clipboard-temporary" | "multi-actions" => {
            preview_text("1 result", "1 个结果", "1 Ergebnis").into()
        }
        _ => preview_text("4 results", "4 个结果", "4 Ergebnisse").into(),
    });
    let shell_output = matches!(overlay, "shell" | "shell-running" | "shell-scrolled");
    ui.set_show_shell_output(shell_output);
    ui.set_busy(matches!(overlay, "shell-running" | "totp-busy"));
    if matches!(
        overlay,
        "totp" | "totp-advanced" | "totp-error" | "totp-busy"
    ) {
        ui.set_totp_issuer("GitHub".into());
        ui.set_totp_name("work@example.com".into());
        ui.set_totp_secret("JBSWY3DPEHPK3PXP".into());
        if overlay == "totp-advanced" {
            ui.set_totp_algorithm(1);
            ui.set_totp_digits(8);
            ui.set_totp_period(60);
            ui.set_show_totp_parameters(true);
        }
        if overlay == "totp-error" {
            ui.set_totp_form_error(messages.invoke_totp_add_failed());
        }
        ui.set_show_totp_form(true);
    }
    if overlay == "multi-actions" {
        ui.set_result_actions(model(vec![
            LauncherActionItem {
                label: preview_text(
                    "Show file location",
                    "显示文件位置",
                    "Dateispeicherort anzeigen",
                )
                .into(),
                glyph: "↗".into(),
            },
            LauncherActionItem {
                label: preview_text("Copy path", "复制路径", "Pfad kopieren").into(),
                glyph: "⧉".into(),
            },
        ]));
    }
    if ui.get_result_actions().row_count() == 0
        && let Some(selected) = usize::try_from(ui.get_selected_index())
            .ok()
            .and_then(|index| ui.get_results().row_data(index))
        && !selected.secondary_action.is_empty()
    {
        ui.set_result_actions(model(vec![LauncherActionItem {
            label: selected.secondary_action,
            glyph: selected.secondary_glyph,
        }]));
    }
    ui.set_show_shortcuts(overlay == "shortcuts");
    ui.set_shell_output(if matches!(overlay, "shell-running" | "shell-scrolled") {
        shell_preview_output(32).into()
    } else {
        "running 14 tests\n\
         test search::tests::ranks_exact_prefix_contains ... ok\n\
         test providers::totp::tests::matches_rfc_6238 ... ok\n\n\
         test result: ok. 14 passed; 0 failed"
            .into()
    });
}

fn shell_preview_output(lines: usize) -> String {
    let mut output = String::from("$ cargo test\n");
    for index in 1..=lines {
        let _ = writeln!(output, "test application::interaction::{index:02} ... ok");
    }
    output.push_str("test result: running");
    output
}

fn prepare_scrolled_launcher(ui: &LauncherWindow, overlay: &str) -> Result<(), Box<dyn Error>> {
    if overlay == "scrolled-actions" {
        ui.set_result_actions(model(vec![
            LauncherActionItem {
                label: preview_text("Open", "打开", "Öffnen").into(),
                glyph: "↗".into(),
            },
            LauncherActionItem {
                label: preview_text("Pin", "固定", "Anheften").into(),
                glyph: "★".into(),
            },
        ]));
        ui.set_action_mode(true);
    }
    // Measure the final viewport with the action bar already in the layout.
    if matches!(overlay, "scrolled" | "scrolled-actions") {
        settle_window(ui.window())?;
        ui.invoke_reveal_selected_result();
    }
    if overlay == "shell-scrolled" {
        settle_window(ui.window())?;
        ui.invoke_jump_shell_output_latest();
        ui.set_shell_follow_output(false);
        ui.set_shell_output_viewport_y(-80.0);
    }
    Ok(())
}

fn model<T: Clone + 'static>(items: Vec<T>) -> ModelRc<T> {
    ModelRc::new(VecModel::from(items))
}

fn preview_icon(file_name: &str) -> Result<slint::Image, Box<dyn Error>> {
    let path = crate::project_root()
        .join("examples/preview/fixtures/icons")
        .join(file_name);
    if !path.is_file() {
        return Err(format!("preview icon fixture is missing: {}", path.display()).into());
    }
    slint::Image::load_from_path(&path).map_err(|error| {
        format!(
            "failed to load preview icon fixture {}: {error}",
            path.display()
        )
        .into()
    })
}

fn preview_text<'a>(english: &'a str, chinese: &'a str, german: &'a str) -> &'a str {
    match PREVIEW_LOCALE.get() {
        Locale::English => english,
        Locale::SimplifiedChinese => chinese,
        Locale::German => german,
    }
}

#[cfg(test)]
mod tests {
    use std::cell::{Cell, RefCell};
    use std::collections::HashSet;
    use std::error::Error;
    use std::rc::Rc;
    use std::time::Duration;

    use oksyd::ui::{
        ClipboardCleanup, ClipboardClearResult, ClipboardPrivacyAction, ClipboardPrivacyState,
        RemovalScope,
    };
    use slint::platform::{Key, WindowEvent};
    use slint::{ComponentHandle, LogicalPosition};
    use slint_snapshot::{
        RenderedFrame, SnapshotRuntime, frame::PixelRect, interaction::InteractionError,
    };

    use super::{
        ApplicationActionItem, ApplicationItem, I18n, LauncherActionItem, LauncherWindow,
        MainWindow, OksydTheme, PasskeyItem, ResultItem, SCENARIOS, ScreenshotTool,
        begin_pointer_drag, click_control, create_launcher, dispatch_pointer_drag,
        editor_with_fixture, find_scenario, model, preview_icon, sample_main_applications,
        sample_totp_items, settle_window,
    };

    const EDITOR_SIZE: (u32, u32) = (1280, 800);

    fn annotation_drag_start() -> slint::LogicalPosition {
        slint::LogicalPosition::new(420.0, 220.0)
    }

    fn annotation_drag_end() -> slint::LogicalPosition {
        slint::LogicalPosition::new(800.0, 420.0)
    }

    fn crop_drag_start() -> slint::LogicalPosition {
        slint::LogicalPosition::new(600.0, 330.0)
    }

    fn crop_drag_end() -> slint::LogicalPosition {
        slint::LogicalPosition::new(850.0, 500.0)
    }

    // Virtualized lists can either clip a row or remove it from the tree.
    // Duplicate IDs and other lookup errors must still fail the test.
    fn is_visible(
        runtime: &SnapshotRuntime,
        window: &slint::Window,
        id: &str,
    ) -> Result<bool, InteractionError> {
        match runtime.find_by_id(window, id) {
            Ok(item) => Ok(item.is_visible()),
            Err(InteractionError::Missing(_)) => Ok(false),
            Err(error) => Err(error),
        }
    }

    fn assert_selected_row(
        runtime: &SnapshotRuntime,
        window: &slint::Window,
        id: &str,
    ) -> Result<(), InteractionError> {
        use slint_snapshot::interaction::Role;
        let rows = runtime.find_all_by_role(window, Role::ListItem)?;
        // Other workspace pages keep their selection while hidden.
        let mut selected = rows
            .iter()
            .filter(|row| row.is_visible() && row.is_selected());
        let row = selected.next().expect("no visible selected list item");
        assert_eq!(row.id(), id);
        assert!(row.is_fully_visible(), "{row:?}");
        assert!(
            selected.next().is_none(),
            "multiple visible selected list items"
        );
        Ok(())
    }

    // Targeted clicks reject disabled controls. Verify the disabled state and
    // still send real pointer events to catch accidental click-through.
    fn probe_disabled_control(
        runtime: &SnapshotRuntime,
        window: &slint::Window,
        id: &str,
    ) -> Result<(), InteractionError> {
        let item = runtime.find_by_id(window, id)?;
        assert!(item.is_visible() && !item.is_enabled(), "{item:?}");
        dispatch_pointer_click(window, item.center());
        Ok(())
    }

    fn choose_workspace_menu(
        runtime: &SnapshotRuntime,
        window: &slint::Window,
        index: usize,
    ) -> Result<(), Box<dyn Error>> {
        click_control(runtime, window, "workspace-menu")?;
        settle_window(window)?;
        for _ in 0..index {
            runtime.press_key(window, Key::DownArrow)?;
        }
        runtime.press_key(window, Key::Return)?;
        Ok(())
    }

    fn dispatch_pointer_click(window: &slint::Window, position: slint::LogicalPosition) {
        window.dispatch_event(WindowEvent::PointerMoved { position });
        window.dispatch_event(WindowEvent::PointerPressed {
            position,
            button: slint::platform::PointerEventButton::Left,
        });
        window.dispatch_event(WindowEvent::PointerReleased {
            position,
            button: slint::platform::PointerEventButton::Left,
        });
    }

    fn assert_area_selection_is_empty(ui: &oksyd::ui::ScreenshotEditorWindow) {
        const TOLERANCE: f32 = 0.000_001;
        assert!(ui.get_selection_width().abs() < TOLERANCE);
        assert!(ui.get_selection_height().abs() < TOLERANCE);
    }

    fn assert_next_escape_dismisses_main(
        runtime: &SnapshotRuntime,
        ui: &MainWindow,
        dismissals: &Cell<u32>,
        expected: u32,
    ) -> Result<(), Box<dyn Error>> {
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(dismissals.get(), expected);
        Ok(())
    }

    fn screenshot_editor()
    -> Result<(SnapshotRuntime, oksyd::ui::ScreenshotEditorWindow), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = editor_with_fixture(&runtime, EDITOR_SIZE)?;
        Ok((runtime, ui))
    }

    #[test]
    fn clipboard_keys_distinguish_paste_copy_preview_and_delete() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Text, false)?;
        let choice = Rc::new(Cell::new(None));
        let capture = Rc::clone(&choice);
        ui.on_choose(move |id, paste| capture.set(Some((id.parse::<usize>().unwrap(), paste))));
        let removed = Rc::new(Cell::new(0));
        let capture = Rc::clone(&removed);
        let cleanup = ui.global::<ClipboardCleanup>();
        cleanup.on_remove(move |scope, id, _| {
            assert_eq!(scope, RemovalScope::Item);
            assert_eq!(id, "1");
            capture.set(capture.get() + 1);
            ClipboardClearResult::Cleared
        });
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(choice.take(), Some((1, true)));
        runtime.shortcut(ui.window(), &[Key::Control], Key::Return)?;
        assert_eq!(choice.take(), Some((1, false)));
        runtime.press_key(ui.window(), Key::DownArrow)?;
        assert_eq!(ui.get_selection(), 2);
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(choice.take(), Some((2, false)));
        runtime.press_key(ui.window(), Key::Tab)?;
        assert!(ui.get_expanded());
        runtime.press_key(ui.window(), Key::Escape)?;
        assert!(!ui.get_expanded());
        runtime.press_key(ui.window(), 'a')?;
        assert_eq!(ui.get_query(), "a");
        runtime.press_key(ui.window(), Key::Delete)?;
        assert_eq!(removed.get(), 0);
        assert_eq!(ui.get_selection(), 0);
        runtime.shortcut(ui.window(), &[Key::Shift], Key::Delete)?;
        assert_eq!(removed.get(), 0, "the first search result is pinned");
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.shortcut(ui.window(), &[Key::Shift], Key::Delete)?;
        settle_window(ui.window())?;
        assert!(cleanup.get_open());
        assert_eq!(removed.get(), 0);
        runtime.shortcut(ui.window(), &[Key::Control], Key::Return)?;
        settle_window(ui.window())?;
        assert_eq!(removed.get(), 1);
        assert_eq!(ui.get_query(), "a");
        ui.set_busy(true);
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(choice.take(), None);
        Ok(())
    }

    #[test]
    fn clipboard_pointer_copy_does_not_paste_and_navigation_skips_pins()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Saved, false)?;
        let window = ui.window();
        let choice = Rc::new(Cell::new(None));
        let capture = Rc::clone(&choice);
        ui.on_choose(move |id, paste| capture.set(Some((id.parse::<usize>().unwrap(), paste))));
        click_control(&runtime, window, "clipboard-copy-only")?;
        assert_eq!(choice.take(), Some((1, false)));
        click_control(&runtime, window, "clipboard-accept")?;
        assert_eq!(choice.take(), Some((1, true)));
        runtime.press_key(window, Key::End)?;
        assert_eq!(ui.get_selection(), 5);
        runtime.press_key(window, Key::Home)?;
        assert_eq!(ui.get_selection(), 0);
        runtime.shortcut(window, &[Key::Alt], Key::UpArrow)?;
        assert_eq!(ui.get_selection(), 1);
        ui.set_query("a".into());
        runtime.press_key(window, Key::End)?;
        assert_eq!(ui.get_selection(), 1, "End belongs to the search field");
        ui.set_can_paste(false);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-copy-only")?);
        Ok(())
    }

    #[test]
    fn clipboard_image_zoom_is_scoped_to_one_item() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::ImageFit, false)?;
        let window = ui.window();
        ui.on_dismiss(|| panic!("zoom must keep the palette open"));
        let image_width = || -> Result<f32, InteractionError> {
            Ok(runtime
                .find_by_id(window, "clipboard-preview-image")?
                .bounds()
                .width)
        };
        let fitted = image_width()?;
        assert!(fitted > 0. && fitted < 420.);
        click_control(&runtime, window, "clipboard-preview-actual")?;
        settle_window(window)?;
        assert!((image_width()? - 1440.).abs() < 1.);
        click_control(&runtime, window, "clipboard-preview-fit")?;
        settle_window(window)?;
        assert!((image_width()? - fitted).abs() < 1.);
        click_control(&runtime, window, "clipboard-preview-actual")?;
        settle_window(window)?;
        runtime.press_key(window, Key::DownArrow)?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-preview-text")?);
        runtime.press_key(window, Key::UpArrow)?;
        settle_window(window)?;
        assert!((image_width()? - fitted).abs() < 1.);
        Ok(())
    }

    #[test]
    fn clipboard_search_positions_the_complete_preview_at_the_match() -> Result<(), Box<dyn Error>>
    {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 3, "clipboard-match", (920, 610), 1, false)?;
        let window = ui.window();
        settle_window(window)?;
        let body = || -> Result<f32, InteractionError> {
            Ok(runtime
                .find_by_id(window, "clipboard-preview-text")?
                .bounds()
                .y)
        };
        let scrolled = body()?;
        assert!(
            scrolled < 0.,
            "expected to see the matching lines, got {scrolled}"
        );
        assert!(is_visible(&runtime, window, "clipboard-match-count")?);
        click_control(&runtime, window, "clipboard-match-next")?;
        settle_window(window)?;
        assert!(body()? < scrolled - 100.);
        runtime.shortcut(window, &[Key::Shift], Key::F3)?;
        settle_window(window)?;
        assert!((body()? - scrolled).abs() < 1.);
        runtime.press_key(window, Key::F3)?;
        settle_window(window)?;
        assert!(body()? < scrolled - 100.);
        click_control(&runtime, window, "clipboard-match-previous")?;
        settle_window(window)?;
        assert!((body()? - scrolled).abs() < 1.);
        runtime.shortcut(window, &[Key::Alt], Key::PageDown)?;
        settle_window(window)?;
        assert!(body()? < scrolled);
        runtime.shortcut(window, &[Key::Control], 'i')?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-details")?);
        runtime.press_key(window, Key::Escape)?;
        settle_window(window)?;
        assert_eq!(ui.get_clipboard_query(), "Release window");
        assert!(body()? < scrolled, "details must preserve our place");
        ui.set_clipboard_query("06/01".into());
        settle_window(window)?;
        assert!(body()? > 0., "changing the query must reset the offset");
        assert!(!is_visible(&runtime, window, "clipboard-match-next")?);
        Ok(())
    }

    #[test]
    fn palette_assembly_never_pastes_and_review_unwinds_separately() -> Result<(), Box<dyn Error>> {
        use oksyd::ui::{ClipboardComposer, ComposeStatus};
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Composing, false)?;
        let window = ui.window();
        let editor = ui.global::<ClipboardComposer>();
        ui.on_choose(|_, _| panic!("selecting text must never paste"));
        ui.global::<ClipboardCleanup>()
            .on_preview(|_, _| panic!("must not delete history while assembling"));
        ui.on_pin(|_| panic!("must not change pins while assembling"));
        ui.on_dismiss(|| panic!("Escape must unwind the composition first"));
        let log = Rc::new(RefCell::new(Vec::new()));
        let toggles = log.clone();
        editor.on_toggle(move |id| toggles.borrow_mut().push(id.to_string()));
        let result = Rc::new(Cell::new(None));
        let copied = result.clone();
        editor.on_submit(move |timed| copied.set(Some(timed)));
        let cancel = Rc::new(Cell::new(false));
        let action = cancel.clone();
        editor.on_cancel(move || action.set(true));
        let separator = Rc::new(Cell::new(-1));
        let action = separator.clone();
        editor.on_change_separator(move |index| action.set(index));

        assert!(!is_visible(&runtime, window, "clipboard-clear-unpinned")?);
        assert!(!is_visible(&runtime, window, "clipboard-accept")?);
        runtime.shortcut(window, &[Key::Control], 'j')?;
        runtime.shortcut(window, &[Key::Control], 'p')?;
        runtime.press_key(window, Key::Delete)?;
        click_control(&runtime, window, "clip-0")?;
        probe_disabled_control(&runtime, window, "clip-2")?;
        assert_eq!(&*log.borrow(), &["1", "0"]);
        runtime.press_key(window, Key::Return)?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-compose-preview")?);
        assert_eq!(result.get(), None);
        runtime.press_key(window, Key::RightArrow)?;
        assert_eq!(separator.get(), 1);
        runtime.press_key(window, Key::Return)?;
        assert_eq!(result.take(), Some(false));
        runtime.shortcut(window, &[Key::Control, Key::Shift], 'c')?;
        assert_eq!(result.take(), Some(true));
        editor.set_status(ComposeStatus::Protected);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-compose-preview")?);
        probe_disabled_control(&runtime, window, "clipboard-compose-copy")?;
        probe_disabled_control(&runtime, window, "clipboard-compose-temporary")?;
        runtime.press_key(window, Key::Return)?;
        assert_eq!(result.get(), None);
        runtime.press_key(window, Key::Escape)?;
        settle_window(window)?;
        assert!(!cancel.get());
        assert!(is_visible(
            &runtime,
            window,
            "clipboard-compose-review-open"
        )?);
        runtime.press_key(window, Key::Escape)?;
        assert!(cancel.get());
        Ok(())
    }

    #[test]
    fn composition_controls_address_the_ordered_items_even_at_minimum_size()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::{ClipboardComposer, ComposeStatus};
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::ReviewNarrow, false)?;
        let editor = ui.global::<ClipboardComposer>();
        let window = ui.window();
        let moved = Rc::new(Cell::new(None));
        let action = moved.clone();
        editor.on_move_item(move |index, delta| action.set(Some((index, delta))));
        let removed = Rc::new(Cell::new(false));
        let action = removed.clone();
        editor.on_toggle(move |id| action.set(id == "1"));
        let sep = Rc::new(Cell::new(-1));
        let action = sep.clone();
        editor.on_change_separator(move |index| action.set(index));
        click_control(&runtime, window, "clipboard-compose-down-1")?;
        assert_eq!(moved.take(), Some((0, 1)));
        click_control(&runtime, window, "clipboard-compose-up-4")?;
        assert_eq!(moved.take(), Some((1, -1)));
        click_control(&runtime, window, "clipboard-compose-remove-1")?;
        assert!(removed.get());
        for index in 0..5 {
            click_control(
                &runtime,
                window,
                &format!("clipboard-compose-separator-{index}"),
            )?;
            assert_eq!(sep.get(), index);
        }
        for status in [
            ComposeStatus::Missing,
            ComposeStatus::TooLarge,
            ComposeStatus::Incomplete,
        ] {
            editor.set_status(status);
            settle_window(window)?;
            probe_disabled_control(&runtime, window, "clipboard-compose-copy")?;
            assert!(is_visible(&runtime, window, "clipboard-compose-status")?);
        }
        editor.set_status(ComposeStatus::Failed);
        settle_window(window)?;
        assert!(
            runtime
                .find_by_id(window, "clipboard-compose-copy")?
                .is_enabled()
        );
        click_control(&runtime, window, "clipboard-compose-back")?;
        settle_window(window)?;
        assert!(is_visible(
            &runtime,
            window,
            "clipboard-compose-review-open"
        )?);
        Ok(())
    }

    #[test]
    fn workspace_composition_survives_an_empty_filter_and_stops_on_privacy()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ClipboardComposer;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 3, "clipboard-list", (760, 520), 1, false)?;
        ui.show()?;
        let window = ui.window();
        let editor = ui.global::<ClipboardComposer>();
        let toggled = Rc::new(Cell::new(0));
        let action = toggled.clone();
        editor.on_toggle(move |id| {
            assert_eq!(id, "1");
            action.set(action.get() + 1);
        });
        let copied = Rc::new(Cell::new(false));
        let action = copied.clone();
        editor.on_submit(move |timed| action.set(!timed));
        let cancelled = Rc::new(Cell::new(false));
        let action = cancelled.clone();
        editor.on_cancel(move || action.set(true));
        ui.on_copy_clipboard_item(|_| panic!("must not copy a single item"));
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-compose-start")?;
        runtime.shortcut(window, &[Key::Control], 'j')?;
        assert_eq!(toggled.get(), 2);
        super::preview_composition(&editor, &ui.get_clipboard_items());
        settle_window(window)?;
        let moved = Rc::new(Cell::new(None));
        let action = moved.clone();
        editor.on_move_item(move |from, delta| action.set(Some((from, delta))));
        runtime.shortcut(window, &[Key::Control, Key::Shift], Key::DownArrow)?;
        assert_eq!(moved.take(), Some((0, 1)));
        ui.set_clipboard_query("no matches".into());
        ui.set_clipboard_items(model(Vec::new()));
        ui.set_clipboard_pinned_count(0);
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-compose-preview")?);
        assert!(is_visible(&runtime, window, "clipboard-reset-search")?);
        runtime.shortcut(window, &[Key::Control], Key::Return)?;
        assert!(copied.get());
        assert!(!cancelled.get());
        ui.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..Default::default()
        });
        settle_window(window)?;
        assert!(cancelled.get());
        assert!(!is_visible(&runtime, window, "clipboard-compose-review")?);
        assert!(!is_visible(&runtime, window, "clipboard-compose-start")?);
        ui.hide()?;
        Ok(())
    }

    fn exercise_temporary_copy(
        runtime: &SnapshotRuntime,
        window: &slint::Window,
        timer: &oksyd::ui::ClipboardTimer<'_>,
        expected_id: &'static str,
    ) -> Result<(), Box<dyn Error>> {
        let copies = Rc::new(Cell::new(0));
        let count = copies.clone();
        timer.on_copy(move |id| {
            assert_eq!(id, expected_id);
            count.set(count.get() + 1);
        });
        let cancelled = Rc::new(Cell::new(false));
        let cancel = cancelled.clone();
        timer.on_cancel(move || cancel.set(true));
        settle_window(window)?;
        runtime.shortcut(window, &[Key::Control, Key::Shift], 'c')?;
        assert_eq!(copies.get(), 1);
        click_control(runtime, window, "clipboard-copy-temporary")?;
        assert_eq!(copies.get(), 2);
        timer.set_remaining(42);
        settle_window(window)?;
        assert!(is_visible(
            runtime,
            window,
            "clipboard-temporary-remaining"
        )?);
        let cleared = Rc::new(Cell::new(false));
        let clear = cleared.clone();
        timer.on_clear_now(move || clear.set(true));
        click_control(runtime, window, "clipboard-clear-temporary")?;
        assert!(cleared.get() && !cancelled.get());
        click_control(runtime, window, "clipboard-keep-copy")?;
        assert!(cancelled.get());
        timer.set_remaining(0);
        timer.on_copy(|_| panic!("temporary copy must be unavailable"));
        Ok(())
    }

    #[test]
    fn temporary_copy_is_explicit_and_excludes_images_and_hidden_items()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ClipboardTimer;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Text, false)?;
        let window = ui.window();
        exercise_temporary_copy(&runtime, window, &ui.global::<ClipboardTimer>(), "1")?;
        ui.set_selection(2);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-copy-temporary")?);
        runtime.shortcut(window, &[Key::Control, Key::Shift], 'c')?;
        ui.set_selection(1);
        ui.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..Default::default()
        });
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-copy-temporary")?);
        runtime.shortcut(window, &[Key::Control, Key::Shift], 'c')?;
        Ok(())
    }

    #[test]
    fn temporary_copy_works_in_the_workspace_and_launcher() -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ClipboardTimer;
        let runtime = crate::preview_runtime()?;
        let main = super::create_main(&runtime, 3, "clipboard-list", (760, 520), 1, false)?;
        main.show()?;
        settle_window(main.window())?;
        main.on_copy_clipboard_item(|_| panic!("normal copy should not run"));
        exercise_temporary_copy(
            &runtime,
            main.window(),
            &main.global::<ClipboardTimer>(),
            "1",
        )?;
        main.hide()?;
        let ui = create_launcher(&runtime, "clipboard-image", (520, 320), 1, false)?;
        let window = ui.window();
        assert!(!is_visible(&runtime, window, "clipboard-copy-temporary")?);
        ui.set_results(model(vec![super::clipboard_text_result()]));
        ui.set_selected_index(0);
        exercise_temporary_copy(&runtime, window, &ui.global::<ClipboardTimer>(), "7")?;
        ui.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..Default::default()
        });
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-copy-temporary")?);
        runtime.shortcut(window, &[Key::Control, Key::Shift], 'c')?;
        Ok(())
    }

    #[test]
    fn clipboard_clear_requires_review_when_counts_stay_equal() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 3, "", (760, 520), 1, false)?;
        let window = ui.window();
        ui.set_clipboard_history_enabled(true);
        let revision = Rc::new(Cell::new("first"));
        let current = revision.clone();
        ui.on_preview_clipboard_clear(move |_, _| oksyd::ui::ClipboardClearPreview {
            identity: current.get().into(),
            ..super::clear_fixture(2, 1, 1)
        });
        let calls = Rc::new(Cell::new(0));
        let log = calls.clone();
        ui.on_clear_clipboard_history(move |_, pins, system, identity| {
            assert!(!system && !pins);
            assert_eq!(identity, "replacement");
            log.set(log.get() + 1);
            // Simulate a final concurrent replacement in the history worker.
            match log.get() {
                1 => ClipboardClearResult::Changed,
                2 => ClipboardClearResult::Failed,
                _ => ClipboardClearResult::Cleared,
            }
        });
        ui.invoke_open_clipboard_preferences(true);
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-clear-breakdown")?);
        assert!(is_visible(&runtime, window, "clipboard-clear-pins-detail")?);
        click_control(&runtime, window, "clipboard-clear-system")?;
        revision.set("replacement");
        for expected in 0..=3 {
            click_control(&runtime, window, "clipboard-prompt-confirm")?;
            settle_window(window)?;
            assert_eq!(calls.get(), expected);
            assert_eq!(ui.get_modal_visible(), expected < 3);
            if expected < 3 {
                assert!(is_visible(&runtime, window, "clipboard-clear-revised")?);
            }
        }
        Ok(())
    }

    #[test]
    fn panel_rechecks_unpinned_entries_before_keyboard_confirmation() -> Result<(), Box<dyn Error>>
    {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Text, false)?;
        let window = ui.window();
        let cleanup = ui.global::<ClipboardCleanup>();
        let revision = Rc::new(Cell::new("first"));
        let current = revision.clone();
        cleanup.on_preview(move |_, _| oksyd::ui::ClipboardClearPreview {
            identity: current.get().into(),
            ..super::clear_fixture(2, 1, 1)
        });
        let cleared = Rc::new(Cell::new(false));
        let success = cleared.clone();
        let current = revision.clone();
        cleanup.on_remove(move |scope, id, identity| {
            assert_eq!(scope, RemovalScope::Unpinned);
            assert!(id.is_empty());
            if identity != current.get() {
                return ClipboardClearResult::Changed;
            }
            assert_eq!(identity, "replacement");
            success.set(true);
            ClipboardClearResult::Cleared
        });
        click_control(&runtime, window, "clipboard-clear-unpinned")?;
        settle_window(window)?;
        assert!(cleanup.get_open());
        revision.set("replacement");
        runtime.shortcut(window, &[Key::Control], Key::Return)?;
        settle_window(window)?;
        assert!(cleanup.get_open() && !cleared.get());
        assert!(is_visible(&runtime, window, "clipboard-unpinned-revised")?);
        runtime.shortcut(window, &[Key::Control], Key::Return)?;
        settle_window(window)?;
        assert!(!cleanup.get_open() && cleared.get());
        Ok(())
    }

    #[test]
    fn filtered_cleanup_keeps_the_filter_and_never_submits_a_single_row()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Filtered, false)?;
        let window = ui.window();
        ui.on_choose(|_, _| panic!("review must not activate a result"));
        let review = ui.global::<ClipboardCleanup>();
        let applied = Rc::new(Cell::new(false));
        let done = applied.clone();
        review.on_remove(move |scope, id, identity| {
            assert_eq!(scope, RemovalScope::Matches);
            assert_eq!(identity, "0-1-0");
            assert!(id.is_empty());
            done.set(true);
            ClipboardClearResult::Cleared
        });
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-clear-matches")?);
        click_control(&runtime, window, "clipboard-clear-matches")?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-removal-count")?);
        runtime.press_key(window, Key::Return)?;
        settle_window(window)?;
        assert!(!review.get_open() && !applied.get());
        runtime.shortcut(window, &[Key::Control, Key::Shift], Key::Delete)?;
        settle_window(window)?;
        assert!(review.get_open());
        runtime.shortcut(window, &[Key::Control], Key::Return)?;
        settle_window(window)?;
        assert!(applied.get() && !review.get_open());
        assert_eq!(ui.get_category(), oksyd::ui::ClipboardFilter::Images);
        Ok(())
    }

    #[test]
    fn removal_defaults_to_cancel_and_is_discarded_on_conceal_or_hide() -> Result<(), Box<dyn Error>>
    {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::RemoveItem, false)?;
        let window = ui.window();
        let review = ui.global::<ClipboardCleanup>();
        review.on_remove(|_, _, _| panic!("no deletion was authorized"));
        assert!(review.get_open());
        runtime.press_key(window, Key::Return)?;
        settle_window(window)?;
        assert!(!review.get_open());
        runtime.press_key(window, Key::Delete)?;
        settle_window(window)?;
        assert!(review.get_open());
        ui.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..Default::default()
        });
        settle_window(window)?;
        assert!(!review.get_open());
        assert!(review.get_reviewed().identity.is_empty());
        let main = super::create_main(&runtime, 3, "clipboard-list", (760, 520), 1, false)?;
        let launcher = create_launcher(&runtime, "clipboard-image", (520, 320), 1, false)?;
        let launcher_review = launcher.global::<ClipboardCleanup>();
        launcher_review.on_preview(|scope, id| super::preview_removal(scope, &id));
        launcher_review.invoke_request(RemovalScope::Item, "2".into());
        settle_window(launcher.window())?;
        assert!(is_visible(
            &runtime,
            launcher.window(),
            "clipboard-remove-dialog"
        )?);
        assert!(!main.get_modal_visible());
        launcher.invoke_prepare_for_hide();
        assert!(!launcher_review.get_open());
        click_control(&runtime, main.window(), "history-remove")?;
        settle_window(main.window())?;
        assert!(main.get_modal_visible());
        main.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..Default::default()
        });
        settle_window(main.window())?;
        assert!(!main.get_modal_visible());
        Ok(())
    }

    #[test]
    fn disappeared_removal_target_has_no_active_confirm_button() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::RemoveItem, false)?;
        let review = ui.global::<ClipboardCleanup>();
        let attempts = Rc::new(Cell::new(0));
        let calls = attempts.clone();
        review.on_preview(|_, _| oksyd::ui::ClipboardClearPreview::default());
        review.on_remove(move |_, _, _| {
            calls.set(calls.get() + 1);
            ClipboardClearResult::Changed
        });
        for _ in 0..2 {
            runtime.shortcut(ui.window(), &[Key::Control], Key::Return)?;
            settle_window(ui.window())?;
        }
        assert_eq!(attempts.get(), 1);
        assert!(review.get_open());
        assert!(!is_visible(
            &runtime,
            ui.window(),
            "clipboard-confirm-clear"
        )?);
        runtime.press_key(ui.window(), Key::Escape)?;
        settle_window(ui.window())?;
        assert!(!review.get_open());
        Ok(())
    }

    #[test]
    fn automatic_paste_follows_the_actual_clicked_row_and_never_an_image()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::PasteLimit;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Text, false)?;
        let window = ui.window();
        ui.on_paste_limit(|id| match id.as_str() {
            "1" => PasteLimit::Controls,
            "3" => PasteLimit::Multiline,
            "2" => panic!("an image must never be checked as text"),
            _ => PasteLimit::None,
        });
        let choices = Rc::new(RefCell::new(Vec::new()));
        let log = choices.clone();
        ui.on_choose(move |id, paste| log.borrow_mut().push((id.to_string(), paste)));
        ui.set_selection(0);
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-copy-only")?);
        click_control(&runtime, window, "clip-1")?;
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-copy-only")?);
        runtime.press_key(window, Key::DownArrow)?;
        runtime.press_key(window, Key::Return)?;
        runtime.press_key(window, Key::DownArrow)?;
        runtime.press_key(window, Key::Return)?;
        click_control(&runtime, window, "clip-0")?;
        assert_eq!(
            &*choices.borrow(),
            &[
                ("1".into(), false),
                ("2".into(), false),
                ("3".into(), false),
                ("0".into(), true)
            ]
        );
        Ok(())
    }

    #[test]
    fn transformation_keys_compare_without_pasting_or_replacing_the_original()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::{ClipboardTextTools, TransformMethod};
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Text, false)?;
        let window = ui.window();
        runtime.set_window_active(window, true)?;
        ui.on_dismiss(|| panic!("preview must retain focus"));
        ui.on_choose(|_, _| panic!("never restore or paste the whole item"));
        ui.global::<ClipboardCleanup>()
            .on_preview(|_, _| panic!("must not delete"));
        ui.global::<oksyd::ui::ClipboardTimer>()
            .on_copy(|_| panic!("must not copy the original"));
        ui.set_query("notes".into());
        let tools = ui.global::<ClipboardTextTools>();
        let source = super::transform_fixture(&tools, false);
        ui.on_preview_text(move |_| source.into());
        let copies = Rc::new(RefCell::new(Vec::new()));
        let log = copies.clone();
        tools.on_copy_transform(move |id, method, timed| {
            assert_eq!(id, "1");
            log.borrow_mut().push((method, timed));
        });
        super::show_transform(&runtime, window)?;
        assert!(is_visible(&runtime, window, "clipboard-transform-copy")?);
        assert!(!is_visible(&runtime, window, "clipboard-accept")?);
        runtime.press_key(window, Key::Return)?;
        runtime.press_key(window, Key::Delete)?;
        runtime.shortcut(window, &[Key::Control], Key::Return)?;
        assert_eq!(&*copies.borrow(), &[(TransformMethod::SingleLine, false)]);
        runtime.shortcut(window, &[Key::Alt], 'o')?;
        settle_window(window)?;
        probe_disabled_control(&runtime, window, "clipboard-transform-copy")?;
        runtime.shortcut(window, &[Key::Control, Key::Shift], 'c')?;
        assert_eq!(copies.borrow().len(), 1);
        click_control(&runtime, window, "clipboard-transform-compare")?;
        runtime.press_key(window, Key::RightArrow)?;
        runtime.shortcut(window, &[Key::Control, Key::Shift], 'c')?;
        assert_eq!(copies.borrow()[1], (TransformMethod::Dedent, true));
        runtime.shortcut(window, &[Key::Alt], '4')?;
        settle_window(window)?;
        probe_disabled_control(&runtime, window, "clipboard-transform-temporary")?;
        runtime.shortcut(window, &[Key::Control], Key::Return)?;
        assert_eq!(copies.borrow().len(), 2);
        runtime.press_key(window, Key::Escape)?;
        settle_window(window)?;
        assert_eq!(ui.get_query(), "notes");
        assert_eq!(ui.get_selection(), 1);
        assert!(ui.get_expanded());
        assert!(is_visible(&runtime, window, "clipboard-transform-open")?);
        click_control(&runtime, window, "clipboard-transform-open")?;
        settle_window(window)?;
        ui.set_selection(2);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-transform-copy")?);
        assert!(!is_visible(&runtime, window, "clipboard-transform-open")?);
        Ok(())
    }

    #[test]
    fn link_cleanup_and_workspace_privacy_are_independent() -> Result<(), Box<dyn Error>> {
        use oksyd::ui::{ClipboardTextTools, TransformMethod, TransformResult};
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::TransformLink, false)?;
        let did_copy = Rc::new(Cell::new(false));
        let log = did_copy.clone();
        ui.global::<ClipboardTextTools>()
            .on_copy_transform(move |id, method, timed| {
                assert_eq!(
                    (id.as_str(), method, timed),
                    ("0", TransformMethod::CleanLink, false)
                );
                log.set(true);
            });
        click_control(&runtime, ui.window(), "clipboard-transform-copy")?;
        assert!(did_copy.get());
        let main = super::create_main(&runtime, 3, "clipboard-list", (760, 520), 1, false)?;
        let window = main.window();
        main.show()?;
        main.on_copy_clipboard_item(|_| panic!("no whole item fallback"));
        let tools = main.global::<ClipboardTextTools>();
        tools.on_transform(|_, _| TransformResult {
            sensitive: true,
            ..Default::default()
        });
        tools.on_copy_transform(|_, _, _| panic!("must not copy a protected result"));
        super::show_transform(&runtime, window)?;
        assert!(!is_visible(&runtime, window, "history-copy")?);
        probe_disabled_control(&runtime, window, "clipboard-transform-copy")?;
        runtime.shortcut(window, &[Key::Control], Key::Return)?;
        runtime.shortcut(window, &[Key::Control, Key::Shift], 'c')?;
        main.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..Default::default()
        });
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-transform-copy")?);
        assert!(!is_visible(&runtime, window, "clipboard-transform-open")?);
        main.hide()?;
        Ok(())
    }

    #[test]
    fn palette_excerpt_navigation_never_selects_pastes_or_deletes_a_whole_item()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::{ClipboardTextTools, PassageResult};
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Text, false)?;
        let window = ui.window();
        ui.on_dismiss(|| panic!("local find must keep the panel open"));
        ui.on_choose(|_, _| panic!("must not copy or paste the entire entry"));
        ui.global::<ClipboardCleanup>()
            .on_preview(|_, _| panic!("deleting query text must not touch history"));
        ui.on_pin(|_| panic!("must not change pins during local find"));
        ui.global::<oksyd::ui::ClipboardTimer>()
            .on_copy(|_| panic!("must not time the entire entry"));
        ui.set_query("History".into());
        let finder = ui.global::<ClipboardTextTools>();
        let last = Rc::new(RefCell::new(None));
        let observed = last.clone();
        finder.on_locate(move |id, query, exact, unit, step, _| {
            assert_eq!(id, "1");
            *observed.borrow_mut() = Some((query.to_string(), exact, unit, step));
            PassageResult {
                start: step * 5,
                end: step * 5 + 3,
                count: 3,
                index: step + 1,
                characters: 3,
                line: 1,
                ready: true,
                ..Default::default()
            }
        });
        let copied = Rc::new(RefCell::new(Vec::new()));
        let action = copied.clone();
        finder.on_copy(move |id, start, end, timed| {
            action
                .borrow_mut()
                .push((id.to_string(), start, end, timed));
        });
        super::show_passage(&runtime, window, "two words")?;
        assert_eq!(
            last.borrow().clone(),
            Some(("two words".into(), false, 1, 0))
        );
        assert_eq!(ui.get_query(), "History");
        assert!(is_visible(&runtime, window, "clipboard-passage-query")?);
        assert!(!is_visible(&runtime, window, "clipboard-accept")?);
        runtime.press_key(window, Key::Return)?;
        settle_window(window)?;
        assert_eq!(last.borrow().as_ref().unwrap().3, 1);
        runtime.shortcut(window, &[Key::Control], Key::Return)?;
        runtime.shortcut(window, &[Key::Shift], Key::F3)?;
        runtime.shortcut(window, &[Key::Control, Key::Shift], 'c')?;
        assert_eq!(
            &*copied.borrow(),
            &[("1".to_owned(), 5, 8, false), ("1".to_owned(), 0, 3, true)]
        );
        runtime.press_key(window, Key::Home)?;
        runtime.press_key(window, Key::Delete)?;
        runtime.shortcut(window, &[Key::Alt], 'c')?;
        runtime.shortcut(window, &[Key::Alt], '3')?;
        settle_window(window)?;
        assert_eq!(last.borrow().clone(), Some(("wo words".into(), true, 2, 0)));
        runtime.press_key(window, Key::Escape)?;
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-passage-query")?);
        assert_eq!(ui.get_query(), "History");
        assert!(ui.get_expanded());
        click_control(&runtime, window, "clipboard-passage-open")?;
        settle_window(window)?;
        assert_eq!(last.borrow().clone(), Some((String::new(), false, 1, 0)));
        ui.set_selection(2);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-passage-query")?);
        assert!(!is_visible(&runtime, window, "clipboard-passage-open")?);
        Ok(())
    }

    #[test]
    fn workspace_excerpt_blocks_sensitive_content_and_hides_on_privacy()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::{ClipboardTextTools, PassageResult};
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 3, "clipboard-list", (760, 520), 1, false)?;
        ui.show()?;
        let window = ui.window();
        let finder = ui.global::<ClipboardTextTools>();
        let calls = Rc::new(Cell::new(false));
        let action = calls.clone();
        finder.on_copy(move |id, start, end, timed| {
            assert_eq!((id.as_str(), start, end, timed), ("1", 0, 4, false));
            action.set(true);
        });
        ui.on_copy_clipboard_item(|_| panic!("never fall back to copying the whole item"));
        finder.on_locate(|_, query, _, _, _, _| PassageResult {
            start: 0,
            end: 4,
            line: 1,
            characters: 4,
            index: 1,
            count: 1,
            ready: query == "okay",
            sensitive: query != "okay",
        });
        super::show_passage(&runtime, window, "hidden")?;
        assert!(!is_visible(&runtime, window, "history-copy")?);
        probe_disabled_control(&runtime, window, "clipboard-passage-copy")?;
        probe_disabled_control(&runtime, window, "clipboard-passage-temporary")?;
        runtime.shortcut(window, &[Key::Control], Key::Return)?;
        runtime.shortcut(window, &[Key::Control, Key::Shift], 'c')?;
        assert!(!calls.get());
        runtime.shortcut(window, &[Key::Control], 'g')?;
        runtime.type_text(window, "okay")?;
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-passage-copy")?;
        assert!(calls.get());
        assert!(ui.get_clipboard_query().is_empty());
        ui.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..Default::default()
        });
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-passage-query")?);
        runtime.shortcut(window, &[Key::Control], 'g')?;
        runtime.press_key(window, Key::F8)?;
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-passage-open")?);
        ui.hide()?;
        Ok(())
    }

    #[test]
    fn combined_preview_can_be_paged_from_both_windows() -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ClipboardComposer;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::ReviewNarrow, false)?;
        let main = super::create_main(&runtime, 3, "clipboard-combine", (760, 520), 1, false)?;
        main.show()?;
        for (window, editor) in [
            (ui.window(), ui.global::<ClipboardComposer>()),
            (main.window(), main.global::<ClipboardComposer>()),
        ] {
            editor.set_preview("example\n".repeat(48).into());
            settle_window(window)?;
            let y = || -> Result<f32, InteractionError> {
                Ok(runtime
                    .find_by_id(window, "clipboard-compose-preview")?
                    .bounds()
                    .y)
            };
            let initial = y()?;
            runtime.shortcut(window, &[Key::Alt], Key::PageDown)?;
            settle_window(window)?;
            assert!(y()? < initial);
            runtime.shortcut(window, &[Key::Alt], Key::PageUp)?;
            settle_window(window)?;
            assert!((y()? - initial).abs() < 1.);
        }
        main.hide()?;
        Ok(())
    }

    #[test]
    fn clipboard_names_edit_the_opened_item_and_keep_filtered_search() -> Result<(), Box<dyn Error>>
    {
        use oksyd::ui::{ClipboardFilter, ClipboardName, ClipboardNames, NameStatus};
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Named, false)?;
        let window = ui.window();
        ui.on_dismiss(|| panic!("a name editor must retain focus"));
        assert_eq!(ui.get_category(), ClipboardFilter::Named);
        let names = ui.global::<ClipboardNames>();
        super::preview_names(&names);
        names.on_load(|id| ClipboardName {
            id,
            label: "Desktop".into(),
            version: "2".into(),
        });
        let saves = Rc::new(RefCell::new(Vec::new()));
        let events = saves.clone();
        names.on_save(move |name, text| {
            assert_eq!(name.version, "2");
            events
                .borrow_mut()
                .push((name.id.to_string(), text.to_string()));
            if text == "blocked" {
                NameStatus::Protected
            } else {
                NameStatus::Saved
            }
        });
        ui.set_selection(2);
        ui.set_query("desk".into());
        runtime.press_key(window, Key::F2)?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-name-dialog")?);
        ui.set_selection(0);
        runtime.type_text(window, "blocked")?;
        runtime.press_key(window, Key::Return)?;
        settle_window(window)?;
        assert!(names.get_open());
        assert_eq!(saves.borrow()[0], ("2".into(), "blocked".into()));
        click_control(&runtime, window, "clipboard-name-clear")?;
        runtime.type_text(window, "Layout")?;
        runtime.press_key(window, Key::Return)?;
        settle_window(window)?;
        assert_eq!(saves.borrow()[1], ("2".into(), "Layout".into()));
        assert!(!names.get_open());
        assert_eq!(ui.get_query(), "desk");
        assert_eq!(ui.get_category(), ClipboardFilter::Named);
        runtime.press_key(window, Key::F2)?;
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-name-clear")?;
        click_control(&runtime, window, "clipboard-name-save")?;
        settle_window(window)?;
        assert_eq!(saves.borrow()[2], ("0".into(), String::new()));
        runtime.press_key(window, Key::F2)?;
        settle_window(window)?;
        runtime.type_text(window, "draft")?;
        ui.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..Default::default()
        });
        settle_window(window)?;
        assert!(!names.get_open());
        assert_eq!(names.get_item().label, "");
        assert_eq!(ui.get_category(), ClipboardFilter::All);
        runtime.press_key(window, Key::F2)?;
        assert!(!names.get_open());
        assert_eq!(saves.borrow().len(), 3);
        Ok(())
    }

    #[test]
    fn name_dialog_in_details_and_launcher_does_not_commit_a_stale_edit()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::{ClipboardNames, NameStatus};
        let runtime = crate::preview_runtime()?;
        let main = super::create_main(&runtime, 3, "clipboard-named", (860, 560), 1, false)?;
        let names = main.global::<ClipboardNames>();
        super::preview_names(&names);
        names.on_save(|_, _| NameStatus::Changed);
        let window = main.window();
        click_control(&runtime, window, "clipboard-rename")?;
        settle_window(window)?;
        assert!(names.get_open());
        runtime.type_text(window, "Review")?;
        runtime.press_key(window, Key::Return)?;
        settle_window(window)?;
        assert!(names.get_open());
        assert!(!is_visible(&runtime, window, "clipboard-name-save")?);
        runtime.press_key(window, Key::Escape)?;
        settle_window(window)?;
        assert!(!names.get_open());
        assert!(is_visible(&runtime, window, "clipboard-details")?);
        let launcher = create_launcher(&runtime, "clipboard-image", (520, 320), 1, false)?;
        let names = launcher.global::<ClipboardNames>();
        super::preview_names(&names);
        let window = launcher.window();
        runtime.press_key(window, Key::F2)?;
        settle_window(window)?;
        assert_eq!(names.get_item().id, "1");
        runtime.type_text(window, "Image")?;
        runtime.press_key(window, Key::Escape)?;
        settle_window(window)?;
        assert_eq!(launcher.get_query(), ";");
        assert!(!names.get_open());
        Ok(())
    }

    #[test]
    fn clipboard_inspection_is_keyboard_reachable_and_unwinds_to_search()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Text, false)?;
        let window = ui.window();
        ui.on_dismiss(|| panic!("inspection must not close the palette"));
        ui.set_query("notes".into());
        runtime.shortcut(window, &[Key::Control], 'i')?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-captured-at")?);
        assert!(is_visible(&runtime, window, "clipboard-expiry")?);
        runtime.press_key(window, Key::Escape)?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-preview-text")?);
        assert!(is_visible(&runtime, window, "clipboard-content-size")?);
        runtime.press_key(window, Key::Escape)?;
        assert!(!ui.get_expanded());
        assert_eq!(ui.get_query(), "notes");
        runtime.press_key(window, Key::F3)?;
        settle_window(window)?;
        assert!(ui.get_expanded());
        click_control(&runtime, window, "clipboard-details-toggle")?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-details")?);
        runtime.press_key(window, Key::DownArrow)?;
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-details")?);
        assert!(is_visible(&runtime, window, "clipboard-preview-actual")?);
        Ok(())
    }

    #[test]
    fn clipboard_unpin_defaults_to_cancel_and_requires_fresh_consent() -> Result<(), Box<dyn Error>>
    {
        use oksyd::ui::{ClipboardPins, UnpinEffect, UnpinRequest};
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Text, false)?;
        let window = ui.window();
        runtime.set_window_active(window, true)?;
        ui.on_dismiss(|| panic!("unpin confirmation dismissed the whole palette"));
        ui.on_choose(|_, _| panic!("modal must not activate history"));
        let pins = ui.global::<ClipboardPins>();
        let decisions = Rc::new(Cell::new(0));
        let count = Rc::clone(&decisions);
        pins.on_change(move |request| {
            assert_eq!(request.id, "0");
            match request.effect {
                UnpinEffect::None => UnpinRequest {
                    effect: UnpinEffect::RemoveOther,
                    displaced_id: "2".into(),
                    ..request
                },
                UnpinEffect::RemoveOther if request.displaced_id == "2" => UnpinRequest {
                    displaced_id: "3".into(),
                    ..request
                },
                _ => {
                    assert_eq!(request.displaced_id, "3");
                    count.set(count.get() + 1);
                    UnpinRequest::default()
                }
            }
        });
        runtime.press_key(window, Key::Home)?;
        for key in [Key::Escape, Key::Return] {
            runtime.shortcut(window, &[Key::Control], 'p')?;
            settle_window(window)?;
            assert!(is_visible(&runtime, window, "clipboard-unpin-dialog")?);
            runtime.press_key(window, key)?;
            settle_window(window)?;
            assert!(!pins.get_open());
            assert_eq!(decisions.get(), 0);
        }
        runtime.shortcut(window, &[Key::Control], 'p')?;
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-unpin-confirm")?;
        settle_window(window)?;
        assert!(pins.get_open() && pins.get_revised());
        assert_eq!(decisions.get(), 0);
        click_control(&runtime, window, "clipboard-unpin-confirm")?;
        settle_window(window)?;
        assert_eq!(decisions.get(), 1);
        assert!(!pins.get_open());
        runtime.shortcut(window, &[Key::Control], 'p')?;
        settle_window(window)?;
        assert!(pins.get_open());
        ui.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..ui.get_privacy()
        });
        settle_window(window)?;
        assert!(!pins.get_open());
        assert_eq!(decisions.get(), 1);
        Ok(())
    }

    #[test]
    fn launcher_and_workspace_do_not_share_an_unpin_confirmation() -> Result<(), Box<dyn Error>> {
        use oksyd::ui::{ClipboardPins, UnpinEffect, UnpinRequest};
        let runtime = crate::preview_runtime()?;
        let main = super::create_main(&runtime, 3, "clipboard-list", (760, 520), 1, false)?;
        let launcher = create_launcher(&runtime, "clipboard-image", (520, 320), 1, false)?;
        let pins = main.global::<ClipboardPins>();
        let launcher_pins = launcher.global::<ClipboardPins>();
        let pending = |request: UnpinRequest| UnpinRequest {
            effect: UnpinEffect::RemoveSaved,
            ..request
        };
        pins.on_change(pending);
        launcher_pins.on_change(pending);
        main.set_clipboard_selection(0);
        click_control(&runtime, main.window(), "history-pin")?;
        settle_window(main.window())?;
        assert!(pins.get_open() && main.get_modal_visible());
        assert!(!launcher_pins.get_open());
        runtime.press_key(main.window(), Key::Escape)?;
        settle_window(main.window())?;
        assert!(!pins.get_open());
        launcher_pins.invoke_toggle("1".into());
        settle_window(launcher.window())?;
        assert!(is_visible(
            &runtime,
            launcher.window(),
            "clipboard-unpin-dialog"
        )?);
        launcher.invoke_prepare_for_hide();
        assert!(!launcher_pins.get_open());
        Ok(())
    }

    #[test]
    fn launcher_only_reads_the_selected_unmasked_preview() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = create_launcher(&runtime, "clipboard-image", (650, 410), 1, false)?;
        let window = ui.window();
        let read = Rc::new(RefCell::new(Vec::new()));
        let capture = Rc::clone(&read);
        ui.on_clipboard_preview_text(move |id, query| {
            assert_eq!(query, ";");
            capture.borrow_mut().push(id.to_string());
            "sample".into()
        });
        ui.set_results(model(
            ["4", "5"]
                .map(|id| ResultItem {
                    id: format!("clipboard-{id}").into(),
                    clipboard_id: id.into(),
                    kind: super::ResultKind::Clipboard,
                    ..Default::default()
                })
                .to_vec(),
        ));
        ui.set_selected_index(0);
        settle_window(window)?;
        assert_selected_row(&runtime, window, "launcher-result-clipboard-4")?;
        assert_eq!(&*read.borrow(), &["4"]);
        ui.set_selected_index(1);
        settle_window(window)?;
        assert_selected_row(&runtime, window, "launcher-result-clipboard-5")?;
        assert_eq!(&*read.borrow(), &["4", "5"]);
        ui.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..ui.get_privacy()
        });
        ui.set_selected_index(0);
        settle_window(window)?;
        assert_eq!(&*read.borrow(), &["4", "5"]);
        ui.set_results(model(Vec::new()));
        ui.invoke_present_status("Could not copy".into(), true);
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "launcher-status")?);
        Ok(())
    }

    #[test]
    fn clipboard_retry_preserves_the_current_search_and_prevents_double_clicks()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ClipboardStorageStatus;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::StorageFailed, false)?;
        let window = ui.window();
        let weak = ui.as_weak();
        ui.on_retry_storage(move || {
            weak.unwrap()
                .set_storage_status(ClipboardStorageStatus::Retrying);
        });
        ui.set_query("notes".into());
        let original = ui.get_selection();
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-storage-retry")?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-storage-state")?);
        assert!(!is_visible(&runtime, window, "clipboard-storage-retry")?);
        ui.set_storage_status(ClipboardStorageStatus::Ready);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-storage-state")?);
        assert_eq!(ui.get_selection(), original);
        assert_eq!(ui.get_query(), "notes");
        Ok(())
    }

    #[test]
    fn clipboard_quick_search_keeps_focus_and_unwinds_one_layer_at_a_time()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ClipboardFilter;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Narrow, false)?;
        let window = ui.window();
        runtime.set_window_active(window, true)?;
        let dismissed = Rc::new(Cell::new(false));
        let flag = dismissed.clone();
        ui.on_dismiss(move || flag.set(true));
        runtime.press_key(window, Key::PageUp)?;
        assert_eq!(ui.get_selection(), 0);
        runtime.press_key(window, Key::PageDown)?;
        assert!(ui.get_selection() > 1);
        runtime.shortcut(window, &[Key::Alt], Key::DownArrow)?;
        settle_window(window)?;
        for _ in 0..2 {
            runtime.press_key(window, Key::DownArrow)?;
        }
        runtime.press_key(window, Key::Return)?;
        settle_window(window)?;
        assert_eq!(ui.get_category(), ClipboardFilter::Images);
        assert!(!is_visible(&runtime, window, "clipboard-clear-unpinned")?);
        runtime.press_key(window, 'x')?;
        runtime.shortcut(window, &[Key::Control], 'f')?;
        assert!(
            runtime
                .find_by_id(window, "clipboard-panel-search")?
                .has_focus()
        );
        runtime.press_key(window, 'y')?;
        assert_eq!(ui.get_query(), "y");
        runtime.press_key(window, Key::Tab)?;
        runtime.press_key(window, Key::Escape)?;
        assert_eq!(ui.get_query(), "y");
        runtime.press_key(window, Key::Escape)?;
        assert!(ui.get_query().is_empty());
        assert_eq!(ui.get_category(), ClipboardFilter::Images);
        runtime.press_key(window, Key::Escape)?;
        assert_eq!(ui.get_category(), ClipboardFilter::All);
        settle_window(window)?;
        assert!(!dismissed.get());
        runtime.press_key(window, Key::Escape)?;
        assert!(dismissed.get());
        Ok(())
    }

    #[test]
    fn clipboard_no_matches_reset_and_masking_also_reset_the_type_filter()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ClipboardFilter;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Filtered, false)?;
        let window = ui.window();
        ui.set_items(model(vec![]));
        runtime.press_key(window, 'z')?;
        settle_window(window)?;
        assert_eq!(ui.get_category(), ClipboardFilter::Images);
        click_control(&runtime, window, "clipboard-reset-search")?;
        assert!(ui.get_query().is_empty());
        assert_eq!(ui.get_category(), ClipboardFilter::All);
        click_control(&runtime, window, "clipboard-panel-filter")?;
        settle_window(window)?;
        runtime.press_key(window, Key::DownArrow)?;
        runtime.press_key(window, Key::Return)?;
        assert_eq!(ui.get_category(), ClipboardFilter::Text);
        ui.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..Default::default()
        });
        settle_window(window)?;
        assert_eq!(ui.get_category(), ClipboardFilter::All);
        assert!(!is_visible(&runtime, window, "clipboard-panel-filter")?);
        Ok(())
    }

    #[test]
    fn hidden_clipboard_rows_keep_pixels_and_accessible_names_private() -> Result<(), Box<dyn Error>>
    {
        use slint::Model;

        let runtime = crate::preview_runtime()?;
        super::initialize_locale(crate::cli::Locale::English)?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Protected, false)?;
        let window = ui.window();
        let items = ui.get_items();
        let rows = [(1, "Text", "Private note"), (2, "Image", "Private picture")];
        for (index, kind, name) in rows {
            let id = format!("clip-{index}");
            let row = runtime.find_by_id(window, &id)?;
            assert!(row.is_fully_visible(), "{row:?}");
            assert_eq!(row.accessible_name(), Some(kind));
            let before = runtime.render_element(&row)?;

            // Keep the public metadata (age, type and pin) unchanged.
            let mut item = items.row_data(index).unwrap();
            item.label = name.into();
            item.title = "Private title".into();
            item.snippet = "Private excerpt".into();
            if item.is_image {
                item.thumbnail = preview_icon("browser.svg")?;
            }
            items.set_row_data(index, item);
            let updated = runtime.find_by_id(window, &id)?;
            assert_eq!(updated.accessible_name(), Some(kind));
            assert_same_pixels(&before, &runtime.render_element(&updated)?, &id);
        }
        // Child text can have its own accessible name, even on a labelled row.
        for element in runtime.inspect_layout(window)?.elements() {
            if let Some(label) = element.accessible_name() {
                assert!(!label.contains("Private "), "{element:?}");
            }
        }
        ui.set_privacy(ClipboardPrivacyState::default());
        settle_window(window)?;
        for (index, _, name) in rows {
            let row = runtime.find_by_id(window, &format!("clip-{index}"))?;
            assert_eq!(row.accessible_name(), Some(name));
            assert!(row.is_visible());
        }
        Ok(())
    }

    #[test]
    fn clipboard_panel_reveals_only_the_held_item() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Preview, false)?;
        let window = ui.window();
        runtime.set_window_active(window, true)?;
        ui.set_query("old search".into());
        ui.set_privacy(ClipboardPrivacyState {
            active: true,
            ..ui.get_privacy()
        });
        settle_window(window)?;
        assert!(ui.get_query().is_empty());
        assert!(!ui.get_expanded());
        assert!(!is_visible(&runtime, window, "clipboard-content-preview")?);
        assert!(!is_visible(&runtime, window, "clipboard-panel-search")?);
        assert!(!is_visible(&runtime, window, "clip-edit-2")?);

        let viewed = Rc::new(RefCell::new(Vec::new()));
        let calls = Rc::clone(&viewed);
        ui.on_preview_image(move |id| {
            calls.borrow_mut().push(id.to_string());
            super::screenshot_fixture()
        });
        ui.on_preview_text(|_| panic!("never reveal a second row while holding F8"));
        ui.on_choose(|_, _| panic!("masked rows must not copy or paste"));
        ui.on_edit(|_| panic!("masked rows must not open the editor"));
        click_control(&runtime, window, "clip-2")?;
        assert_eq!(ui.get_selection(), 2);
        runtime.press_key(window, 'a')?;
        runtime.press_key(window, Key::Tab)?;
        runtime.press_key(window, Key::Return)?;
        runtime.shortcut(window, &[Key::Control], Key::Return)?;
        runtime.shortcut(window, &[Key::Control], 'e')?;
        settle_window(window)?;
        assert!(ui.get_query().is_empty());
        assert!(viewed.borrow().is_empty());
        runtime.key_down(window, Key::F8)?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-content-preview")?);
        assert_eq!(&*viewed.borrow(), &["2"]);
        assert!(!is_visible(&runtime, window, "clipboard-preview-actual")?);
        assert!(!is_visible(&runtime, window, "clipboard-details-toggle")?);
        assert!(!is_visible(&runtime, window, "clipboard-content-size")?);
        runtime.press_key(window, Key::DownArrow)?;
        settle_window(window)?;
        assert_eq!(ui.get_selection(), 3);
        assert!(!is_visible(&runtime, window, "clipboard-content-preview")?);
        // OS auto-repeat while F8 is still held must not reveal the new row.
        runtime.key_repeat(window, Key::F8)?;
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-content-preview")?);
        assert_eq!(&*viewed.borrow(), &["2"]);
        runtime.key_up(window, Key::F8)?;
        runtime.press_key(window, Key::UpArrow)?;
        ui.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..ui.get_privacy()
        });
        runtime.key_down(window, Key::F8)?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-content-preview")?);
        // Leaving privacy mode keeps the independent preview mask enabled.
        ui.set_privacy(ClipboardPrivacyState {
            active: false,
            ..ui.get_privacy()
        });
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-content-preview")?);
        runtime.key_up(window, Key::F8)?;
        Ok(())
    }

    #[test]
    fn clipboard_privacy_menu_routes_actions_without_dismissing_the_panel()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Narrow, false)?;
        let window = ui.window();
        runtime.set_window_active(window, true)?;
        let action = Rc::new(Cell::new(None));
        let capture = action.clone();
        ui.on_privacy_action(move |id| capture.set(Some(id)));
        ui.on_dismiss(|| panic!("opening a popup must not dismiss the clipboard panel"));
        click_control(&runtime, window, "clipboard-privacy")?;
        assert_eq!(action.take(), Some(ClipboardPrivacyAction::Toggle));
        for (paused, privacy, index, expected) in [
            (false, false, 0, ClipboardPrivacyAction::PauseTimed),
            (false, false, 1, ClipboardPrivacyAction::PauseManual),
            (true, false, 0, ClipboardPrivacyAction::Resume),
            (true, false, 1, ClipboardPrivacyAction::TogglePreviews),
            (false, false, 3, ClipboardPrivacyAction::Clear),
            (true, true, 2, ClipboardPrivacyAction::Settings),
        ] {
            ui.set_privacy(ClipboardPrivacyState {
                paused,
                active: privacy,
                hidden: privacy,
                ..ClipboardPrivacyState::default()
            });
            settle_window(window)?;
            if privacy {
                runtime.shortcut(window, &[Key::Shift], Key::F10)?;
            } else {
                click_control(&runtime, window, "clipboard-privacy-menu")?;
            }
            settle_window(window)?;
            for _ in 0..index {
                runtime.press_key(window, Key::DownArrow)?;
            }
            runtime.press_key(window, Key::Return)?;
            settle_window(window)?;
            assert_eq!(action.take(), Some(expected));
        }
        Ok(())
    }

    #[test]
    fn clipboard_workspace_conceals_on_release_escape_and_blur() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 3, "clipboard-list", (760, 520), 1, false)?;
        let window = ui.window();
        runtime.set_window_active(window, true)?;
        ui.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..ui.get_privacy()
        });
        ui.on_copy_clipboard_item(|_| panic!("masked rows must not copy"));
        ui.on_dismiss(|| panic!("Escape should only conceal the preview"));
        settle_window(window)?;
        for id in [
            "history-copy",
            "clipboard-search",
            "clipboard-content-preview",
        ] {
            assert!(!is_visible(&runtime, window, id)?);
        }
        click_control(&runtime, window, "clip-1")?;
        runtime.press_key(window, Key::Return)?;
        runtime.shortcut(window, &[Key::Control], 'f')?;
        runtime.key_down(window, ' ')?;
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-content-preview")?);
        runtime.key_up(window, ' ')?;
        let hold = runtime.find_by_id(window, "clipboard-hold-preview")?;
        runtime.press(&hold)?;
        settle_window(window)?;
        let focus = runtime.focused_element(window)?.expect("hold button focus");
        assert_eq!(focus.id(), hold.id());
        assert!(is_visible(&runtime, window, "clipboard-content-preview")?);
        runtime.release(&hold)?;
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-content-preview")?);
        for reason in ["release", "escape", "privacy", "blur"] {
            runtime.key_down(window, Key::F8)?;
            settle_window(window)?;
            assert!(is_visible(&runtime, window, "clipboard-content-preview")?);
            match reason {
                "release" => runtime.key_up(window, Key::F8)?,
                "escape" => runtime.press_key(window, Key::Escape)?,
                "privacy" => ui.set_privacy(ClipboardPrivacyState {
                    active: true,
                    ..ui.get_privacy()
                }),
                _ => runtime.set_window_active(window, false)?,
            }
            settle_window(window)?;
            assert!(
                !is_visible(&runtime, window, "clipboard-content-preview")?,
                "{reason}"
            );
            if reason != "release" {
                runtime.key_up(window, Key::F8)?;
            }
        }
        runtime.set_window_active(window, true)?;
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-content-preview")?);
        Ok(())
    }

    #[test]
    fn launcher_clipboard_empty_state_offers_the_applicable_next_action()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = create_launcher(&runtime, "clipboard-off", (520, 320), 1, false)?;
        let window = ui.window();
        let action = Rc::new(Cell::new(None));
        let capture = action.clone();
        ui.on_privacy_action(move |id| capture.set(Some(id)));
        let empty = "launcher-clipboard-empty";
        settle_window(window)?;
        click_control(&runtime, window, empty)?;
        assert_eq!(action.take(), Some(ClipboardPrivacyAction::Settings));
        ui.set_clipboard_history_enabled(true);
        ui.set_privacy(ClipboardPrivacyState {
            paused: true,
            ..Default::default()
        });
        ui.set_query(";no matches".into());
        settle_window(window)?;
        click_control(&runtime, window, empty)?;
        assert_eq!(ui.get_query(), ";");
        assert_eq!(action.take(), None);
        settle_window(window)?;
        click_control(&runtime, window, empty)?;
        assert_eq!(action.take(), Some(ClipboardPrivacyAction::Resume));
        Ok(())
    }

    #[test]
    fn launcher_blocks_stale_clipboard_actions_and_offers_explicit_reveal()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = create_launcher(&runtime, "clipboard-image", (520, 320), 1, false)?;
        let window = ui.window();
        let action = Rc::new(Cell::new(None));
        let capture = action.clone();
        ui.on_privacy_action(move |id| capture.set(Some(id)));
        ui.on_activate_result(|_| panic!("a stale result must not be activated"));
        ui.on_activate_secondary(|_, _| panic!("a stale action must not be activated"));
        ui.on_accept_search(|| panic!("a masked search must not be accepted"));
        ui.set_action_mode(true);
        ui.set_privacy(ClipboardPrivacyState {
            hidden: true,
            ..ui.get_privacy()
        });
        settle_window(window)?;
        assert!(!ui.get_action_mode());
        assert!(!is_visible(
            &runtime,
            window,
            "launcher-result-clipboard-1"
        )?);
        click_control(&runtime, window, "launcher-search")?;
        runtime.press_key(window, Key::Return)?;
        runtime.shortcut(window, &[Key::Control], Key::Return)?;
        runtime.shortcut(window, &[Key::Alt], Key::Return)?;
        ui.set_search_pending(true);
        runtime.press_key(window, Key::Return)?;
        click_control(&runtime, window, "launcher-show-clipboard")?;
        assert_eq!(action.take(), Some(ClipboardPrivacyAction::TogglePreviews));
        ui.set_results(model(Vec::new()));
        ui.set_search_pending(false);
        ui.set_privacy(ClipboardPrivacyState {
            active: true,
            ..ui.get_privacy()
        });
        settle_window(window)?;
        click_control(&runtime, window, "launcher-show-clipboard")?;
        assert_eq!(action.take(), Some(ClipboardPrivacyAction::Toggle));
        ui.set_query("fi".into());
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "launcher-show-clipboard")?);
        Ok(())
    }

    fn navigation_panel(
        runtime: &SnapshotRuntime,
    ) -> Result<super::ClipboardWindow, Box<dyn Error>> {
        use slint::Model;
        let ui = super::create_clipboard(runtime, super::ClipboardState::Narrow, false)?;
        let mut all: Vec<_> = ui.get_items().iter().collect();
        // The first unpinned row arrives while the search has no matches.
        let mut incoming = all[1].clone();
        incoming.id = "6".into();
        all.insert(1, incoming);
        let weak = ui.as_weak();
        ui.on_filter(move |_| {
            let ui = weak.unwrap();
            let rows = match ui.get_query().as_str() {
                "" => all.clone(),
                "z" => vec![all[2].clone()],
                _ => vec![],
            };
            ui.set_pinned_count(i32::from(ui.get_query().is_empty()));
            ui.set_items(model(rows));
            ui.set_selection(0);
            ui.invoke_reveal_selection();
        });
        Ok(ui)
    }

    #[test]
    fn clearing_a_search_restores_the_original_row_and_scroll_offset_after_an_insertion()
    -> Result<(), Box<dyn Error>> {
        use slint::Model;
        let runtime = crate::preview_runtime()?;
        for pointer in [false, true] {
            let ui = navigation_panel(&runtime)?;
            let window = ui.window();
            ui.on_dismiss(|| panic!("clearing a search must keep the panel open"));
            runtime.press_key(window, Key::End)?;
            runtime.press_key(window, Key::UpArrow)?;
            settle_window(window)?;
            assert_eq!(ui.get_selection(), 4);
            let row = runtime.find_by_id(window, "clip-4")?;
            runtime.scroll(&row, 0., 18.)?;
            settle_window(window)?;
            let y = runtime.find_by_id(window, "clip-4")?.bounds().y;
            assert!(y > row.bounds().y);
            runtime.press_key(window, 'z')?;
            assert_eq!(ui.get_items().row_count(), 1);
            runtime.press_key(window, 'z')?;
            settle_window(window)?;
            assert_eq!(ui.get_items().row_count(), 0);
            if pointer {
                click_control(&runtime, window, "clipboard-panel-search-clear")?;
            } else {
                runtime.press_key(window, Key::Escape)?;
            }
            settle_window(window)?;
            let selected = ui
                .get_items()
                .row_data(usize::try_from(ui.get_selection())?)
                .unwrap();
            assert_eq!(selected.id, "4");
            assert!((runtime.find_by_id(window, "clip-4")?.bounds().y - y).abs() < 1.);
            runtime.press_key(window, 'z')?;
            assert_eq!(ui.get_query(), "z");
        }
        Ok(())
    }

    #[test]
    fn workspace_unwinds_query_then_category_to_their_own_selections() -> Result<(), Box<dyn Error>>
    {
        use oksyd::ui::ClipboardFilter;
        use slint::Model;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 3, "clipboard-list", (920, 610), 1, false)?;
        let window = ui.window();
        settle_window(window)?;
        let mut all: Vec<_> = ui.get_clipboard_items().iter().collect();
        let mut second_image = all[2].clone();
        second_image.id = "6".into();
        all.push(second_image);
        ui.set_clipboard_items(model(all.clone()));
        settle_window(window)?;
        let weak = ui.as_weak();
        ui.on_refresh_clipboard(move |_| {
            let ui = weak.unwrap();
            let images = ui.get_clipboard_filter() == ClipboardFilter::Images;
            let mut rows = all.clone();
            rows.retain(|item| !images || item.is_image);
            if !ui.get_clipboard_query().is_empty() {
                rows.truncate(1);
            }
            ui.set_clipboard_pinned_count(i32::from(!images));
            ui.set_clipboard_items(model(rows));
            ui.set_clipboard_selection(0);
            ui.invoke_reveal_clipboard_selection();
        });
        click_control(&runtime, window, "clip-3")?;
        assert_eq!(ui.get_clipboard_selection(), 3);
        runtime.shortcut(window, &[Key::Alt], Key::DownArrow)?;
        settle_window(window)?;
        runtime.press_key(window, Key::DownArrow)?;
        runtime.press_key(window, Key::DownArrow)?;
        runtime.press_key(window, Key::Return)?;
        settle_window(window)?;
        assert_eq!(ui.get_clipboard_filter(), ClipboardFilter::Images);
        click_control(&runtime, window, "clip-6")?;
        assert_eq!(ui.get_clipboard_selection(), 1);
        runtime.press_key(window, '1')?;
        assert_eq!(ui.get_clipboard_items().row_count(), 1);
        runtime.press_key(window, Key::Escape)?;
        assert_eq!(ui.get_clipboard_filter(), ClipboardFilter::Images);
        assert_eq!(ui.get_clipboard_selection(), 1);
        runtime.press_key(window, Key::Escape)?;
        assert_eq!(ui.get_clipboard_filter(), ClipboardFilter::All);
        assert_eq!(ui.get_clipboard_selection(), 3);
        Ok(())
    }

    #[test]
    fn closing_or_masking_discards_the_previous_search_position() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        for close in [false, true] {
            let ui = navigation_panel(&runtime)?;
            let window = ui.window();
            runtime.press_key(window, Key::End)?;
            runtime.press_key(window, 'z')?;
            assert_eq!(ui.get_query(), "z");
            if close {
                ui.invoke_prepare_for_hide();
                ui.set_query("".into());
                ui.set_items(model(vec![]));
                ui.invoke_filter("".into());
                ui.invoke_prepare_for_show();
            } else {
                ui.set_privacy(ClipboardPrivacyState {
                    hidden: true,
                    ..Default::default()
                });
                settle_window(window)?;
                ui.set_privacy(ClipboardPrivacyState::default());
            }
            settle_window(window)?;
            assert!(ui.get_query().is_empty());
            assert_eq!(ui.get_selection(), 0);
            runtime.press_key(window, Key::DownArrow)?;
            runtime.press_key(window, 'z')?;
            runtime.press_key(window, Key::Escape)?;
            assert_eq!(ui.get_selection(), 1);
        }
        Ok(())
    }

    #[test]
    fn clipboard_search_controls_fit_in_every_locale() -> Result<(), Box<dyn Error>> {
        use crate::cli::Locale;
        let runtime = crate::preview_runtime()?;
        for locale in [Locale::English, Locale::SimplifiedChinese, Locale::German] {
            super::initialize_locale(locale)?;
            let ui = super::create_clipboard(&runtime, super::ClipboardState::Matches, false)?;
            let window = ui.window();
            for (size, scale) in [((420, 554), 1.), ((380, 374), 1.), ((380, 374), 1.25)] {
                runtime.set_size(window, size, scale)?;
                settle_window(window)?;
                let counter = runtime.find_by_id(window, "clipboard-search-position")?;
                let clear = runtime.find_by_id(window, "clipboard-panel-search-clear")?;
                assert!(
                    clear.is_fully_visible() && counter.is_fully_visible(),
                    "search controls clipped for {locale:?} at {size:?} × {scale}"
                );
                assert!(
                    clear.bounds().x < counter.bounds().x && clear.overlap(&counter).is_none(),
                    "search controls out of order or overlapping for {locale:?} at {size:?} × {scale}"
                );
                let layout = runtime.inspect_layout(window)?;
                layout.assert_no_text_overflow();
                layout.assert_no_unexpected_clipping();
            }
        }
        Ok(())
    }

    #[test]
    fn clipboard_selection_stays_reachable_with_status_banners() -> Result<(), Box<dyn Error>> {
        use oksyd::ui::{ClipboardStorageStatus, ClipboardTimer};
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Matches, false)?;
        let window = ui.window();
        runtime.set_size(window, (380, 374), 1.)?;
        ui.set_storage_status(ClipboardStorageStatus::Failed);
        ui.set_privacy(ClipboardPrivacyState {
            paused: true,
            ..Default::default()
        });
        ui.global::<ClipboardTimer>().set_remaining(12);
        settle_window(window)?;
        runtime.press_key(window, Key::UpArrow)?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-accept")?);
        assert!(!is_visible(&runtime, window, "clipboard-return-selection")?);
        runtime.press_key(window, Key::Escape)?;
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-search-position")?);
        Ok(())
    }

    #[test]
    fn clipboard_scrolled_away_requires_a_visible_selection_before_enter()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Away, false)?;
        let window = ui.window();
        let copies = Rc::new(RefCell::new(Vec::new()));
        let log = copies.clone();
        ui.on_choose(move |id, paste| log.borrow_mut().push((id.to_string(), paste)));
        ui.global::<oksyd::ui::ClipboardTimer>()
            .on_copy(|_| panic!("hidden selection"));
        for key in 0..4 {
            assert!(is_visible(&runtime, window, "clipboard-return-selection")?);
            assert!(!is_visible(&runtime, window, "clipboard-accept")?);
            match key {
                0 => runtime.press_key(window, Key::Return)?,
                1 => runtime.shortcut(window, &[Key::Control], Key::Return)?,
                2 => runtime.shortcut(window, &[Key::Control, Key::Shift], 'c')?,
                _ => click_control(&runtime, window, "clipboard-return-selection")?,
            }
            settle_window(window)?;
            assert!(copies.borrow().is_empty());
            assert!(is_visible(&runtime, window, "clipboard-accept")?);
            assert_eq!(ui.get_selection(), 1);
            if key != 3 {
                runtime.scroll(&runtime.find_by_id(window, "clip-1")?, 0., -400.)?;
                settle_window(window)?;
            }
        }
        runtime.press_key(window, Key::Return)?;
        assert_eq!(&*copies.borrow(), &[("1".to_owned(), true)]);
        Ok(())
    }

    #[test]
    fn clipboard_refresh_keeps_visible_selection_but_respects_manual_scroll()
    -> Result<(), Box<dyn Error>> {
        use slint::Model;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Narrow, false)?;
        let window = ui.window();
        runtime.press_key(window, Key::Home)?;
        runtime.press_key(window, Key::DownArrow)?;
        assert_eq!(ui.get_selection(), 1);
        settle_window(window)?;
        assert_eq!(ui.invoke_save_list_scroll(), -1);
        let mut items = ui.get_items().iter().collect::<Vec<_>>();
        for id in ["11", "12", "13"] {
            items.insert(
                1,
                super::ClipboardItem {
                    id: id.into(),
                    ..Default::default()
                },
            );
        }
        ui.set_items(model(items));
        ui.set_selection(4);
        ui.invoke_restore_list_scroll(-1, -1);
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-accept")?);
        let selected = runtime.find_by_id(window, "clip-1")?;
        assert!(selected.center().y < 300.);
        runtime.scroll(&selected, 0., 600.)?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-return-selection")?);
        assert_eq!(ui.invoke_save_list_scroll(), -1);
        ui.invoke_restore_list_scroll(-1, -1);
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-return-selection")?);
        let copied = Rc::new(Cell::new(None));
        let on_copy = copied.clone();
        ui.on_choose(move |id, _| on_copy.set(Some(id.to_string())));
        click_control(&runtime, window, "clip-13")?;
        assert_eq!(ui.get_selection(), 1);
        assert_eq!(copied.take().as_deref(), Some("13"));
        Ok(())
    }

    #[test]
    fn clipboard_keyboard_actions_follow_the_selected_row_after_scrolling()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Narrow, true)?;
        let clicked = Rc::new(Cell::new(None));
        let calls = Rc::clone(&clicked);
        ui.on_choose(move |id, paste| calls.set(Some(("copy", id.to_string(), paste))));
        let calls = Rc::clone(&clicked);
        ui.on_edit(move |id| calls.set(Some(("edit", id.to_string(), false))));
        let calls = Rc::clone(&clicked);
        ui.on_pin(move |id| calls.set(Some(("pin", id.to_string(), false))));
        runtime.shortcut(ui.window(), &[Key::Control], 'e')?;
        assert_eq!(clicked.take(), Some(("edit", "2".to_owned(), false)));
        runtime.key_down(ui.window(), Key::DownArrow)?;
        for expected in [4, 5, 5] {
            runtime.key_repeat(ui.window(), Key::DownArrow)?;
            assert_eq!(ui.get_selection(), expected);
        }
        runtime.key_up(ui.window(), Key::DownArrow)?;
        settle_window(ui.window())?;
        assert_selected_row(&runtime, ui.window(), "clip-5")?;
        runtime.shortcut(ui.window(), &[Key::Control], 'p')?;
        assert_eq!(clicked.take(), Some(("pin", "5".to_owned(), false)));
        ui.set_can_paste(false);
        dispatch_pointer_click(ui.window(), LogicalPosition::new(80., 278.));
        assert_eq!(clicked.take(), Some(("copy", "5".to_owned(), false)));
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(clicked.take(), Some(("copy", "5".to_owned(), false)));
        Ok(())
    }

    #[test]
    fn clipboard_mouse_targets_and_focus_loss() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_clipboard(&runtime, super::ClipboardState::Text, false)?;
        runtime.set_window_active(ui.window(), true)?;
        settle_window(ui.window())?;
        let choice = Rc::new(Cell::new(None));
        let capture = Rc::clone(&choice);
        ui.on_choose(move |id, paste| capture.set(Some((id.parse::<usize>().unwrap(), paste))));
        let action = Rc::new(Cell::new(None));
        let capture = Rc::clone(&action);
        ui.on_pin(move |id| capture.set(Some(("pin", id.parse::<usize>().unwrap()))));
        let capture = Rc::clone(&action);
        ui.global::<ClipboardCleanup>()
            .on_remove(move |scope, id, _| {
                assert_eq!(scope, RemovalScope::Item);
                capture.set(Some(("remove", id.parse::<usize>().unwrap())));
                ClipboardClearResult::Cleared
            });
        let capture = Rc::clone(&action);
        ui.on_edit(move |id| capture.set(Some(("edit", id.parse::<usize>().unwrap()))));
        let dismissed = Rc::new(Cell::new(0));
        let capture = Rc::clone(&dismissed);
        ui.on_dismiss(move || capture.set(capture.get() + 1));
        click_control(&runtime, ui.window(), "clip-0")?;
        assert_eq!(choice.take(), Some((0, true)));
        runtime.hover(&runtime.find_by_id(ui.window(), "clip-1")?)?;
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "clip-pin-1")?;
        assert_eq!(action.take(), Some(("pin", 1)));
        click_control(&runtime, ui.window(), "clip-remove-1")?;
        settle_window(ui.window())?;
        assert_eq!(action.get(), None);
        click_control(&runtime, ui.window(), "clipboard-confirm-clear")?;
        settle_window(ui.window())?;
        assert_eq!(action.take(), Some(("remove", 1)));
        runtime.hover(&runtime.find_by_id(ui.window(), "clip-2")?)?;
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "clip-edit-2")?;
        assert_eq!(action.take(), Some(("edit", 2)));
        assert_eq!(choice.take(), None);
        settle_window(ui.window())?;
        assert_eq!(dismissed.get(), 0);
        ui.window()
            .dispatch_event(WindowEvent::WindowActiveChanged(false));
        // This runs Slint's change handlers inside draw_contents, just like
        // a Wayland redraw before the next event-loop turn.
        let _ = ui.window().take_snapshot()?;
        assert_eq!(dismissed.get(), 0, "must not hide while rendering");
        slint::platform::update_timers_and_animations();
        assert_eq!(dismissed.get(), 1);
        slint::platform::update_timers_and_animations();
        assert_eq!(dismissed.get(), 1);
        Ok(())
    }

    #[test]
    fn clipboard_confirmation_and_disabled_view_never_activate_a_row() -> Result<(), Box<dyn Error>>
    {
        let runtime = crate::preview_runtime()?;
        for state in [
            super::ClipboardState::Confirm,
            super::ClipboardState::Disabled,
        ] {
            let ui = super::create_clipboard(&runtime, state, false)?;
            let counts = Rc::new(Cell::new((0, 0)));
            let calls = Rc::clone(&counts);
            ui.global::<oksyd::ui::ClipboardCleanup>()
                .on_remove(move |_, _, _| {
                    calls.set((calls.get().0 + 1, calls.get().1));
                    ClipboardClearResult::Cleared
                });
            let calls = Rc::clone(&counts);
            ui.on_enable_history(move || calls.set((calls.get().0, calls.get().1 + 1)));
            ui.on_choose(|_, _| panic!("this view must not choose a history item"));
            runtime.press_key(ui.window(), Key::Return)?;
            assert_eq!(
                counts.get(),
                if ui.get_history_enabled() {
                    (0, 0)
                } else {
                    (0, 1)
                }
            );
        }
        Ok(())
    }

    #[test]
    fn scrolled_actions_use_the_final_scrollbar_geometry() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = create_launcher(&runtime, "scrolled-actions", (650, 410), 1, false)?;
        let initial = runtime.render(ui.window())?;
        runtime.advance_time(Duration::from_millis(250))?;
        // Force a second paint even if Slint did not request a redraw.
        ui.window().request_redraw();
        let settled = runtime.render(ui.window())?;
        assert_same_pixels(&initial, &settled, "scrolled action bar");
        Ok(())
    }

    #[test]
    fn launcher_secondary_buttons_and_action_palette_are_pointer_reachable()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = LauncherWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (650, 410), 1.0)?;
        ui.set_query("file".into());
        ui.set_results(model(vec![ResultItem {
            id: "file:test".into(),
            title: "Design notes.png".into(),
            subtitle: "/tmp".into(),
            badge: "FILE".into(),
            glyph: "▤".into(),
            secondary_action: "Show file location".into(),
            secondary_glyph: "↗".into(),
            ..Default::default()
        }]));
        ui.set_result_actions(model(vec![
            LauncherActionItem {
                label: "Show file location".into(),
                glyph: "↗".into(),
            },
            LauncherActionItem {
                label: "Copy path".into(),
                glyph: "⧉".into(),
            },
        ]));
        ui.set_selected_index(0);

        let primary_activations = Rc::new(Cell::new(0_u32));
        let secondary_activations = Rc::new(Cell::new(0_u32));
        let last_secondary = Rc::new(Cell::new(-1_i32));
        let dismissals = Rc::new(Cell::new(0_u32));
        let callbacks = Rc::clone(&primary_activations);
        ui.on_activate_result(move |_| callbacks.set(callbacks.get() + 1));
        let callbacks = Rc::clone(&secondary_activations);
        let last = Rc::clone(&last_secondary);
        ui.on_activate_secondary(move |_, index| {
            callbacks.set(callbacks.get() + 1);
            last.set(index);
        });
        let callbacks = Rc::clone(&dismissals);
        ui.on_dismiss(move || callbacks.set(callbacks.get() + 1));

        settle_window(ui.window())?;

        runtime.hover(&runtime.find_by_id(ui.window(), "launcher-result-file:test")?)?;
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "result-secondary-file:test")?;
        assert_eq!(primary_activations.get(), 0);
        assert_eq!(secondary_activations.get(), 1);
        assert_eq!(last_secondary.get(), 0);

        click_control(&runtime, ui.window(), "result-more-file:test")?;
        assert!(ui.get_action_mode());
        assert_eq!(primary_activations.get(), 0);

        runtime.press_key(ui.window(), Key::Escape)?;
        assert!(!ui.get_action_mode());
        assert_eq!(dismissals.get(), 0, "Escape must close actions first");

        click_control(&runtime, ui.window(), "result-more-file:test")?;
        runtime.press_key(ui.window(), Key::RightArrow)?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(secondary_activations.get(), 2);
        assert_eq!(last_secondary.get(), 1);
        assert_eq!(primary_activations.get(), 0);
        Ok(())
    }

    #[test]
    fn non_modal_status_feedback_has_an_explicit_lifecycle() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let launcher = LauncherWindow::new()?;
        let main = MainWindow::new()?;
        runtime.set_size(launcher.window(), (650, 410), 1.0)?;
        runtime.set_size(main.window(), (960, 640), 1.0)?;

        launcher.invoke_present_status("Copied".into(), false);
        assert!(launcher.get_status_visible());
        assert!(!launcher.get_status_error());
        assert_eq!(launcher.get_status_text(), "Copied");
        main.invoke_present_status("Setting saved".into(), false);
        assert!(main.get_status_visible());
        assert!(!main.get_status_error());
        runtime.wait_until(Duration::from_secs(3), || {
            !launcher.get_status_visible() && !main.get_status_visible()
        })?;

        launcher.invoke_present_status("Copy failed".into(), true);
        main.invoke_present_status("Setting failed".into(), true);
        // Errors must outlive the automatic dismissal of success messages.
        runtime.advance_time(Duration::from_secs(4))?;
        slint::platform::update_timers_and_animations();
        assert!(launcher.get_status_visible());
        assert!(launcher.get_status_error());
        launcher.invoke_present_status("".into(), false);
        assert!(!launcher.get_status_visible());
        assert!(main.get_status_visible());
        assert!(main.get_status_error());
        Ok(())
    }

    #[test]
    fn launcher_focus_and_shell_context_do_not_swallow_or_leak_actions()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = LauncherWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (650, 410), 1.0)?;
        ui.set_query("file".into());
        ui.set_results(model(vec![ResultItem {
            id: "file:test".into(),
            title: "Design notes.png".into(),
            subtitle: "/tmp".into(),
            badge: "FILE".into(),
            glyph: "▤".into(),
            pinnable: true,
            ..Default::default()
        }]));

        let primary_activations = Rc::new(Cell::new(0_u32));
        let secondary_activations = Rc::new(Cell::new(0_u32));
        let pin_toggles = Rc::new(Cell::new(0_u32));
        let cancellations = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&primary_activations);
        ui.on_activate_result(move |_| callback.set(callback.get() + 1));
        let callback = Rc::clone(&secondary_activations);
        ui.on_activate_secondary(move |_, _| callback.set(callback.get() + 1));
        let callback = Rc::clone(&pin_toggles);
        ui.on_toggle_pin(move |_| callback.set(callback.get() + 1));
        let callback = Rc::clone(&cancellations);
        ui.on_cancel_shell(move || callback.set(callback.get() + 1));

        settle_window(ui.window())?;
        ui.invoke_focus_search();
        runtime.press_key(ui.window(), Key::Tab)?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert!(
            ui.get_show_shortcuts(),
            "Tab without result actions must use standard focus traversal"
        );
        assert_eq!(primary_activations.get(), 0);
        runtime.press_key(ui.window(), Key::Escape)?;

        ui.set_result_actions(model(vec![LauncherActionItem {
            label: "Show file location".into(),
            glyph: "↗".into(),
        }]));
        ui.invoke_focus_search();
        runtime.press_key(ui.window(), Key::Tab)?;
        assert!(ui.get_action_mode());
        runtime.shortcut(ui.window(), &[Key::Shift], Key::Tab)?;
        assert!(!ui.get_action_mode());

        ui.set_query("> long-running-command".into());
        ui.set_shell_output("working\n".into());
        ui.set_show_shell_output(true);
        ui.set_busy(true);
        settle_window(ui.window())?;
        ui.invoke_focus_search();
        runtime.press_key(ui.window(), 'X')?;
        assert_eq!(ui.get_query(), "> long-running-command");

        runtime.press_key(ui.window(), Key::Return)?;
        runtime.shortcut(ui.window(), &[Key::Control], Key::Return)?;
        runtime.shortcut(ui.window(), &[Key::Alt], Key::Return)?;
        runtime.shortcut(ui.window(), &[Key::Control, Key::Shift], 'p')?;
        runtime.press_key(ui.window(), Key::Tab)?;
        assert_eq!(primary_activations.get(), 0);
        assert_eq!(secondary_activations.get(), 0);
        assert_eq!(pin_toggles.get(), 0);
        assert!(!ui.get_action_mode());

        runtime.shortcut(ui.window(), &[Key::Control], 'c')?;
        assert_eq!(cancellations.get(), 1);
        ui.set_busy(false);
        runtime.shortcut(ui.window(), &[Key::Control], 'l')?;
        assert!(ui.get_shell_output().is_empty());
        // Switch away while the command is read-only. Returning to search
        // must keep the selection and accept text without an extra click.
        ui.invoke_focus_search();
        runtime.set_window_active(ui.window(), false)?;
        runtime.set_window_active(ui.window(), true)?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert!(!ui.get_show_shell_output());
        settle_window(ui.window())?;
        runtime.type_text(ui.window(), "中文")?;
        assert_eq!(ui.get_query(), "中文");
        Ok(())
    }

    #[test]
    fn launcher_local_overlays_restore_search_focus_before_escape_dismisses()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = LauncherWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (650, 410), 1.0)?;

        let dismissals = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&dismissals);
        ui.on_dismiss(move || callback.set(callback.get() + 1));

        settle_window(ui.window())?;
        ui.invoke_focus_search();
        runtime.shortcut(ui.window(), &[Key::Control], '/')?;
        assert!(ui.get_show_shortcuts());
        settle_window(ui.window())?;
        runtime.shortcut(ui.window(), &[Key::Control], '/')?;
        assert!(!ui.get_show_shortcuts());
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(dismissals.get(), 1);

        ui.set_totp_secret("JBSWY3DPEHPK3PXP".into());
        ui.set_totp_form_error("Invalid secret".into());
        ui.set_totp_secret_visible(true);
        ui.set_show_totp_parameters(true);
        ui.set_show_totp_form(true);
        ui.set_busy(true);
        assert!(ui.get_close_blocked());
        ui.set_busy(false);
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert!(!ui.get_show_totp_form());
        assert!(ui.get_totp_secret().is_empty());
        assert!(ui.get_totp_form_error().is_empty());
        assert!(!ui.get_totp_secret_visible());
        assert!(!ui.get_show_totp_parameters());
        assert_eq!(dismissals.get(), 1);
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(dismissals.get(), 2);

        ui.set_show_shell_output(true);
        ui.set_busy(true);
        assert!(!ui.get_close_blocked());
        ui.set_busy(false);
        ui.set_show_shell_output(false);

        let imported_secrets = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&imported_secrets);
        ui.on_import_totp_uri(move |_| callback.set(callback.get() + 1));
        ui.invoke_open_totp_form("otpauth://totp/Example".into());
        assert!(ui.get_show_totp_form());
        assert_eq!(ui.get_totp_secret(), "otpauth://totp/Example");
        assert_eq!(imported_secrets.get(), 1);
        ui.set_totp_name("work@example.com".into());
        ui.set_totp_issuer("Example".into());
        ui.set_totp_secret_visible(true);
        ui.set_show_totp_parameters(true);
        ui.set_show_shortcuts(true);
        ui.set_action_mode(true);
        ui.set_selected_action_index(2);
        ui.invoke_prepare_for_hide();
        assert!(!ui.get_show_shortcuts());
        assert!(!ui.get_show_totp_form());
        assert!(ui.get_totp_name().is_empty());
        assert!(ui.get_totp_issuer().is_empty());
        assert!(ui.get_totp_secret().is_empty());
        assert!(!ui.get_totp_secret_visible());
        assert!(!ui.get_show_totp_parameters());
        assert!(!ui.get_action_mode());
        assert_eq!(ui.get_selected_action_index(), 0);

        ui.set_totp_secret("stale secret".into());
        ui.set_totp_secret_visible(true);
        ui.set_show_shortcuts(true);
        ui.invoke_reset_for_show();
        assert!(!ui.get_show_shortcuts());
        assert!(ui.get_totp_secret().is_empty());
        assert!(!ui.get_totp_secret_visible());
        Ok(())
    }

    #[test]
    fn shell_output_follows_only_while_the_reader_is_at_the_bottom() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = LauncherWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (520, 320), 1.0)?;
        ui.set_show_shell_output(true);
        ui.set_shell_output("first line\n".repeat(80).into());
        settle_window(ui.window())?;
        ui.invoke_jump_shell_output_latest();
        settle_window(ui.window())?;

        let initial_bottom = ui.get_shell_output_viewport_y();
        assert!(initial_bottom < -100.0, "long output must be scrollable");
        assert!(ui.get_shell_follow_output());

        runtime.scroll(&runtime.find_by_id(ui.window(), "shell-output")?, 0.0, 96.0)?;
        let reading_position = ui.get_shell_output_viewport_y();
        assert!(reading_position > initial_bottom);
        assert!(!ui.get_shell_follow_output());

        ui.set_shell_output(format!("{}new line\n", ui.get_shell_output()).into());
        settle_window(ui.window())?;
        assert!(
            (ui.get_shell_output_viewport_y() - reading_position).abs() < 0.5,
            "streaming output must not steal the reader's scroll position"
        );

        ui.invoke_jump_shell_output_latest();
        settle_window(ui.window())?;
        assert!(ui.get_shell_follow_output());
        assert!(ui.get_shell_output_viewport_y() < reading_position);
        let followed_bottom = ui.get_shell_output_viewport_y();
        ui.set_shell_output(format!("{}{}", ui.get_shell_output(), "tail\n".repeat(12)).into());
        settle_window(ui.window())?;
        assert!(
            ui.get_shell_output_viewport_y() < followed_bottom,
            "streaming output must stay pinned when the reader is already at the bottom"
        );

        let cancellations = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&cancellations);
        ui.on_cancel_shell(move || callback.set(callback.get() + 1));
        ui.set_busy(true);
        settle_window(ui.window())?;
        dispatch_pointer_click(ui.window(), LogicalPosition::new(460.0, 102.0));
        assert_eq!(cancellations.get(), 1, "Stop must remain pointer reachable");
        runtime.shortcut(ui.window(), &[Key::Control], 'c')?;
        assert_eq!(cancellations.get(), 2);

        ui.set_busy(false);
        runtime.shortcut(ui.window(), &[Key::Control], 'l')?;
        assert!(ui.get_shell_output().is_empty());
        assert!(ui.get_shell_output_viewport_y().abs() < f32::EPSILON);
        assert!(ui.get_shell_follow_output());
        Ok(())
    }

    #[test]
    fn launcher_totp_parameters_are_visible_editable_and_committed_at_minimum_size()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = LauncherWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (520, 320), 1.0)?;
        ui.set_totp_issuer("GitHub".into());
        ui.set_totp_name("work@example.com".into());
        ui.set_totp_secret("JBSWY3DPEHPK3PXP".into());
        ui.set_show_totp_form(true);

        let saved_parameters = Rc::new(Cell::new((-1_i32, -1_i32, -1_i32, false)));
        let callback = Rc::clone(&saved_parameters);
        ui.on_save_totp(move |_, _, _, _, algorithm, digits, period, copy_after| {
            callback.set((algorithm, digits, period, copy_after));
        });

        settle_window(ui.window())?;

        // The collapsed form always exposes the parsed parameter summary and
        // a direct pointer target at the minimum 520×320 launcher size.
        click_control(&runtime, ui.window(), "launcher-parameters")?;
        assert!(ui.get_show_totp_parameters());
        let _ = ui.window().take_snapshot()?;

        ui.set_busy(true);
        dispatch_pointer_click(ui.window(), LogicalPosition::new(292.0, 119.0));
        assert_eq!(ui.get_totp_algorithm(), 0);
        ui.set_busy(false);
        dispatch_pointer_click(ui.window(), LogicalPosition::new(292.0, 119.0));
        dispatch_pointer_click(ui.window(), LogicalPosition::new(264.0, 160.0));
        dispatch_pointer_click(ui.window(), LogicalPosition::new(432.0, 160.0));
        assert_eq!(ui.get_totp_algorithm(), 1);
        assert_eq!(ui.get_totp_digits(), 8);
        assert_eq!(ui.get_totp_period(), 60);

        // A click on the static summary must not fall through to the scrim.
        dispatch_pointer_click(ui.window(), LogicalPosition::new(145.0, 76.0));
        assert!(ui.get_show_totp_form());
        assert!(ui.get_show_totp_parameters());
        click_control(&runtime, ui.window(), "launcher-parameters")?;
        assert!(!ui.get_show_totp_parameters());
        assert!(ui.get_show_totp_form());
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "launcher-save-copy")?;
        assert_eq!(saved_parameters.get(), (1, 8, 60, true));
        Ok(())
    }

    #[test]
    fn main_totp_form_keeps_errors_local_and_locks_the_submitted_state()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (760, 520), 1.0)?;
        ui.set_active_page(1);
        ui.set_totp_issuer("GitHub".into());
        ui.set_totp_name("work@example.com".into());
        ui.set_totp_secret("JBSWY3DPEHPK3PXP".into());
        ui.set_totp_form_error("Couldn't add the TOTP account".into());
        ui.set_show_totp_form(true);

        let qr_requests = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&qr_requests);
        ui.on_scan_totp_qr_clipboard(move || callback.set(callback.get() + 1));

        settle_window(ui.window())?;

        click_control(&runtime, ui.window(), "totp-qr-clipboard")?;
        assert_eq!(qr_requests.get(), 1, "QR button must be pointer reachable");
        qr_requests.set(0);
        ui.set_totp_form_error("Couldn't add the TOTP account".into());

        ui.set_busy(true);
        probe_disabled_control(&runtime, ui.window(), "totp-issuer")?;
        runtime.press_key(ui.window(), 'X')?;
        probe_disabled_control(&runtime, ui.window(), "totp-sha256")?;
        probe_disabled_control(&runtime, ui.window(), "totp-qr-clipboard")?;
        assert_eq!(ui.get_totp_issuer(), "GitHub");
        assert_eq!(ui.get_totp_algorithm(), 0);
        assert_eq!(qr_requests.get(), 0);
        assert_eq!(
            ui.get_totp_form_error(),
            "Couldn't add the TOTP account",
            "busy-state pointer and keyboard input must not clear the submitted error"
        );

        ui.set_busy(false);
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "totp-sha256")?;
        assert_eq!(ui.get_totp_algorithm(), 1);
        assert!(ui.get_totp_form_error().is_empty());
        ui.window().request_redraw();
        let _ = ui.window().take_snapshot()?;
        click_control(&runtime, ui.window(), "totp-qr-clipboard")?;
        assert_eq!(qr_requests.get(), 1);
        Ok(())
    }

    #[test]
    fn header_cycles_in_display_order_and_keeps_the_lock_screen_navigable()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 0, "", (760, 520), 1, false)?;
        let captures = Rc::new(Cell::new(0));
        let callback = captures.clone();
        ui.on_capture_area(move || callback.set(callback.get() + 1));
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "navigation-capture")?;
        assert_eq!(captures.get(), 1);
        assert_eq!(ui.get_active_page(), 0);
        for (key, expected) in [('2', 3), ('3', 1), ('4', 4), ('1', 0)] {
            runtime.shortcut(ui.window(), &[Key::Control], key)?;
            settle_window(ui.window())?;
            assert_eq!(ui.get_active_page(), expected);
        }
        for expected in [3, 1, 4, 0] {
            runtime.shortcut(ui.window(), &[Key::Control], Key::Tab)?;
            settle_window(ui.window())?;
            assert_eq!(ui.get_active_page(), expected);
            assert!(
                !ui.get_modal_visible(),
                "locked vault must not trap navigation"
            );
        }
        runtime.shortcut(ui.window(), &[Key::Control, Key::Shift], Key::Tab)?;
        settle_window(ui.window())?;
        assert_eq!(ui.get_active_page(), 4);
        click_control(&runtime, ui.window(), "vault-password")?;
        runtime.press_key(ui.window(), 'x')?;
        assert_eq!(ui.get_passkey_manager_password(), "x");
        click_control(&runtime, ui.window(), "navigation-applications")?;
        settle_window(ui.window())?;
        assert_eq!(ui.get_active_page(), 0);
        assert!(ui.get_passkey_manager_password().is_empty());
        runtime.shortcut(ui.window(), &[Key::Control], ',')?;
        assert_eq!(ui.get_active_page(), 2);
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "settings-done")?;
        assert_eq!(ui.get_active_page(), 0);
        Ok(())
    }

    fn check_window_corners(
        runtime: &SnapshotRuntime,
        window: &slint::Window,
        rounded: bool,
    ) -> Result<(), Box<dyn Error>> {
        let frame = runtime.render(window)?;
        let pixels = frame.rgba8().as_chunks::<4>().0;
        let width = usize::try_from(frame.width())?;
        let edge = pixels[width / 2];
        assert_eq!(edge[3], 255);
        let last = pixels.len() - 1;
        for inset in [0, 3, 8] {
            let left = inset * width + inset;
            let right = inset * width + width - 1 - inset;
            for index in [left, right, last - right, last - left] {
                if !rounded && inset == 0 {
                    assert_eq!(pixels[index], edge, "corner at pixel {index}");
                } else {
                    let alpha = if rounded && inset < 8 { 0 } else { 255 };
                    assert_eq!(pixels[index][3], alpha, "corner at pixel {index}");
                }
            }
        }
        Ok(())
    }

    #[test]
    fn window_corners_match_the_surface_and_window_state() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        for dark in [false, true] {
            let ui = super::create_main(&runtime, 0, "", (760, 520), 1, dark)?;
            let check_corners = |rounded| check_window_corners(&runtime, ui.window(), rounded);
            check_corners(true)?;
            ui.set_opaque_surface(true);
            check_corners(false)?;
            ui.set_opaque_surface(false);
            ui.window().set_maximized(true);
            check_corners(false)?;
            ui.window().set_maximized(false);
            ui.window().set_fullscreen(true);
            check_corners(false)?;
            ui.window().set_fullscreen(false);
            check_corners(true)?;
        }
        Ok(())
    }

    #[test]
    fn popup_corners_clip_content_and_modal_scrims() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        for dark in [false, true] {
            let launcher = create_launcher(&runtime, "", (680, 436), 1, dark)?;
            let clipboard = super::create_clipboard(&runtime, super::ClipboardState::Text, dark)?;
            for opaque in [false, true] {
                launcher.set_opaque_surface(opaque);
                clipboard.set_opaque_surface(opaque);
                check_window_corners(&runtime, launcher.window(), !opaque)?;
                check_window_corners(&runtime, clipboard.window(), !opaque)?;
            }
            launcher.set_opaque_surface(false);
            launcher.set_show_totp_form(true);
            check_window_corners(&runtime, launcher.window(), true)?;
            launcher.set_show_totp_form(false);
            launcher.set_show_shortcuts(true);
            check_window_corners(&runtime, launcher.window(), true)?;
        }
        Ok(())
    }

    #[test]
    fn title_bar_uses_the_window_lifecycle_and_respects_blocking_operations()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 0, "", (920, 608), 1, false)?;
        let requests = Rc::new(Cell::new(0));
        let callback = requests.clone();
        ui.window().on_close_requested(move || {
            callback.set(callback.get() + 1);
            slint::CloseRequestResponse::KeepWindowShown
        });
        ui.show()?;
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "window-maximize")?;
        assert!(ui.window().is_maximized());
        click_control(&runtime, ui.window(), "window-maximize")?;
        assert!(!ui.window().is_maximized());
        click_control(&runtime, ui.window(), "window-minimize")?;
        assert!(ui.window().is_minimized());
        ui.window().set_minimized(false);

        ui.set_passkey_manager_busy(true);
        settle_window(ui.window())?;
        probe_disabled_control(&runtime, ui.window(), "window-close")?;
        assert_eq!(requests.get(), 0);
        ui.set_passkey_manager_busy(false);
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "window-close")?;
        assert_eq!(requests.get(), 1);
        assert!(ui.window().is_visible());
        ui.hide()?;
        Ok(())
    }

    #[test]
    fn inline_vault_clears_unsubmitted_input_and_blocks_reentry_while_unlocking()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 4, "passkey-locked", (760, 520), 1, false)?;
        let requests = Rc::new(Cell::new(0));
        let callback = requests.clone();
        ui.on_unlock_passkey_manager(move |value| {
            assert_eq!(value, "test");
            callback.set(callback.get() + 1);
        });
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "vault-password")?;
        runtime.type_text(ui.window(), "test")?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(requests.get(), 1);
        ui.set_passkey_manager_busy(true);
        settle_window(ui.window())?;
        probe_disabled_control(&runtime, ui.window(), "vault-submit")?;
        probe_disabled_control(&runtime, ui.window(), "navigation-applications")?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(requests.get(), 1);
        assert_eq!(ui.get_active_page(), 4);

        ui.set_passkey_manager_busy(false);
        ui.invoke_dismiss_passkey_manager();
        assert!(ui.get_passkey_manager_password().is_empty());
        ui.set_passkey_vault_created(false);
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "vault-confirm-password")?;
        runtime.press_key(ui.window(), 'x')?;
        assert_eq!(ui.get_passkey_manager_password_confirmation(), "x");
        ui.invoke_navigate_to(1);
        settle_window(ui.window())?;
        assert!(ui.get_passkey_manager_password_confirmation().is_empty());
        Ok(())
    }

    #[test]
    fn grid_navigation_respects_partial_sections_and_escape_clears_search_first()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 0, "", (760, 520), 1, false)?;
        let launches = Rc::new(RefCell::new(Vec::new()));
        let callback = launches.clone();
        ui.on_launch_application(move |id| callback.borrow_mut().push(id.to_string()));
        let dismissals = Rc::new(Cell::new(0));
        let callback = dismissals.clone();
        ui.on_dismiss(move || callback.set(callback.get() + 1));
        settle_window(ui.window())?;
        runtime.shortcut(ui.window(), &[Key::Control], 'f')?;
        runtime.press_key(ui.window(), Key::RightArrow)?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::Return)?;
        runtime.press_key(ui.window(), Key::UpArrow)?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(
            &*launches.borrow(),
            &[
                "org.gnome.Calculator.desktop",
                "org.gnome.TextEditor.desktop"
            ]
        );
        runtime.press_key(ui.window(), 'a')?;
        assert_eq!(ui.get_application_query(), "a");
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(ui.get_application_query(), "");
        assert_eq!(dismissals.get(), 0);
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(dismissals.get(), 1);
        Ok(())
    }

    #[test]
    fn grid_keeps_the_selected_tile_visible_when_scrolling_across_sections()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 0, "dense", (760, 520), 1, false)?;
        let launch = Rc::new(RefCell::new(String::new()));
        let callback = launch.clone();
        ui.on_launch_application(move |id| *callback.borrow_mut() = id.to_string());
        settle_window(ui.window())?;
        let first = "application-firefox.desktop";
        let last = "application-org.oksyd.Mock18.desktop";
        assert!(!is_visible(&runtime, ui.window(), last)?);

        runtime.shortcut(ui.window(), &[Key::Control], 'f')?;
        // A three-row page crosses the short Favorites row. Stay in column two.
        runtime.press_key(ui.window(), Key::RightArrow)?;
        runtime.press_key(ui.window(), Key::PageDown)?;
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(&*launch.borrow(), "org.oksyd.Mock11.desktop");
        runtime.press_key(ui.window(), Key::PageUp)?;
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(&*launch.borrow(), "org.gnome.TextEditor.desktop");

        runtime.press_key(ui.window(), Key::End)?;
        settle_window(ui.window())?;
        assert!(!is_visible(&runtime, ui.window(), first)?);
        click_control(&runtime, ui.window(), last)?;
        assert_eq!(&*launch.borrow(), "org.oksyd.Mock18.desktop");

        runtime.press_key(ui.window(), Key::Home)?;
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), first)?;
        assert_eq!(&*launch.borrow(), "firefox.desktop");
        Ok(())
    }

    #[test]
    fn grid_scroll_only_samples_the_new_row_in_both_directions() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 0, "", (920, 608), 1, false)?;
        let items = (0..96)
            .map(|index| ApplicationItem {
                id: format!("app-{index}").into(),
                title: format!("Application {index}").into(),
                icon: slint::Image::from_rgba8(slint::SharedPixelBuffer::new(8, 8)),
                bitmap_icon: true,
                ..Default::default()
            })
            .collect();
        ui.set_application_favorite_count(0);
        ui.set_applications(model(items));
        let samples = Rc::new(Cell::new(0));
        let callback = samples.clone();
        ui.global::<oksyd::ui::IconSampler>()
            .on_fit(move |icon, _| {
                callback.set(callback.get() + 1);
                icon
            });
        let window = ui.window();
        settle_window(window)?;
        // Six tiles per row at this size. Measure the actual pitch, not a
        // hard-coded scroll distance, and count work instead of timing CI.
        let top = runtime.find_by_id(window, "application-app-0")?.center().y;
        let pitch = runtime.find_by_id(window, "application-app-6")?.center().y - top;
        assert!(pitch > 0.0 && samples.get() > 6);
        let grid = runtime.find_by_id(window, "application-grid")?;
        for (step, id) in [(-pitch, 6), (-pitch, 12), (pitch, 6), (pitch, 0)] {
            samples.set(0);
            runtime.scroll(&grid, 0.0, step)?;
            settle_window(window)?;
            let y = runtime
                .find_by_id(window, &format!("application-app-{id}"))?
                .center()
                .y;
            assert!((y - top).abs() < 1.0);
            assert!(samples.get() <= 6, "resampled {} tiles", samples.get());
        }
        Ok(())
    }

    #[test]
    fn grid_keyboard_scroll_reaches_the_end_and_can_be_interrupted_by_search()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 0, "dense", (760, 520), 1, false)?;
        ui.global::<OksydTheme>().set_reduce_motion(false);
        let window = ui.window();
        settle_window(window)?;
        runtime.shortcut(window, &[Key::Control], 'f')?;
        runtime.press_key(window, Key::End)?;
        runtime.render_until_stable(window, Duration::from_millis(600))?;
        assert_selected_row(&runtime, window, "application-org.oksyd.Mock18.desktop")?;
        runtime.press_key(window, Key::Home)?;
        runtime.advance_time(Duration::from_millis(40))?;
        settle_window(window)?;
        runtime.press_key(window, 'f')?;
        runtime.advance_time(Duration::from_millis(600))?;
        settle_window(window)?;
        assert_eq!(ui.get_application_query(), "f");
        assert!(is_visible(&runtime, window, "application-firefox.desktop")?);
        Ok(())
    }

    #[test]
    fn grid_context_menu_after_scrolling_keeps_the_tile_under_the_pointer()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 0, "dense", (760, 520), 1, false)?;
        let launched = Rc::new(RefCell::new(String::new()));
        let callback = launched.clone();
        ui.on_launch_application(move |id| *callback.borrow_mut() = id.to_string());
        let window = ui.window();
        settle_window(window)?;
        runtime.scroll(
            &runtime.find_by_id(window, "application-grid")?,
            0.0,
            -176.0,
        )?;
        settle_window(window)?;
        let id = "application-org.gnome.Calculator.desktop";
        let tile = runtime.find_by_id(window, id)?;
        let position = tile.center();
        runtime.click_with_button(&tile, slint::platform::PointerEventButton::Right)?;
        settle_window(window)?;
        runtime.press_key(window, Key::Return)?;
        settle_window(window)?;
        assert_eq!(&*launched.borrow(), "org.gnome.Calculator.desktop");
        assert!((runtime.find_by_id(window, id)?.center().y - position.y).abs() < 1.0);
        Ok(())
    }

    #[test]
    fn grid_bitmap_sampling_tracks_the_physical_tile_size() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 0, "", (920, 608), 1, false)?;
        let mut apps = sample_main_applications("")?;
        apps[0].bitmap_icon = true;
        ui.set_applications(model(apps));
        let pixels = Rc::new(Cell::new(0));
        let callback = pixels.clone();
        ui.global::<oksyd::ui::IconSampler>()
            .on_fit(move |icon, edge| {
                callback.set(edge);
                icon
            });
        settle_window(ui.window())?;
        assert_eq!(pixels.get(), 62);
        runtime.set_size(ui.window(), (920, 608), 2.0)?;
        settle_window(ui.window())?;
        assert_eq!(pixels.get(), 124);
        runtime.set_size(ui.window(), (760, 520), 1.0)?;
        settle_window(ui.window())?;
        assert_eq!(pixels.get(), 52);
        Ok(())
    }

    #[test]
    fn application_actions_target_the_same_desktop_entry_from_menu_and_search()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 0, "", (920, 608), 1, false)?;
        let requests = Rc::new(RefCell::new(Vec::new()));
        let callback = requests.clone();
        ui.on_launch_application_action(move |id, action| {
            callback
                .borrow_mut()
                .push((id.to_string(), action.to_string()));
        });
        let defaults = Rc::new(Cell::new(0));
        let callback = defaults.clone();
        ui.on_launch_application(move |_| callback.set(callback.get() + 1));
        settle_window(ui.window())?;

        // The menu must work without focusing search. Shortcuts and the icon
        // both target the selected entry, never the next result in the list.
        runtime.shortcut(ui.window(), &[Key::Shift], Key::F10)?;
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(requests.borrow().len(), 1);

        click_control(&runtime, ui.window(), "application-more-firefox.desktop")?;
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::Return)?;
        settle_window(ui.window())?;
        ui.set_application_query("fi".into());
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "application-action-new-window")?;
        assert_eq!(
            &*requests.borrow(),
            &[
                ("firefox.desktop".to_owned(), "new-window".to_owned()),
                ("firefox.desktop".to_owned(), "private-window".to_owned()),
                ("firefox.desktop".to_owned(), "new-window".to_owned()),
            ]
        );
        assert_eq!(defaults.get(), 0);

        click_control(
            &runtime,
            ui.window(),
            "application-org.gnome.TextEditor.desktop",
        )?;
        settle_window(ui.window())?;
        assert_eq!(
            defaults.get(),
            0,
            "selecting a search result must not launch it"
        );
        click_control(&runtime, ui.window(), "application-open")?;
        assert_eq!(defaults.get(), 1);
        Ok(())
    }

    #[test]
    fn selecting_another_account_revokes_the_previous_code_and_never_copies()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 1, "", (760, 520), 1, false)?;
        let copied = Rc::new(RefCell::new(Vec::new()));
        let callback = copied.clone();
        ui.on_copy_totp(move |id| callback.borrow_mut().push(id.to_string()));
        ui.show()?;
        runtime.set_window_active(ui.window(), true)?;
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "totp-reveal-github")?;
        ui.set_totp_revealed_value("000 000".into());
        let generation = ui.get_totp_reveal_generation();
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "totp-account-cloudflare")?;
        settle_window(ui.window())?;
        assert_ne!(ui.get_totp_reveal_generation(), generation);
        assert!(ui.get_totp_revealed_id().is_empty());
        assert!(ui.get_totp_revealed_value().is_empty());
        assert!(copied.borrow().is_empty());

        click_control(&runtime, ui.window(), "totp-copy")?;
        click_control(&runtime, ui.window(), "totp-quick-copy-cloudflare")?;
        assert_eq!(&*copied.borrow(), &["cloudflare", "cloudflare"]);
        ui.hide()?;
        Ok(())
    }

    #[test]
    fn clipboard_filter_is_local_to_the_workspace_and_escape_unwinds_it()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ClipboardFilter;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 3, "clipboard-image", (760, 520), 1, false)?;
        let refreshes = Rc::new(Cell::new(0));
        let callback = refreshes.clone();
        ui.on_refresh_clipboard(move |_| callback.set(callback.get() + 1));
        let actions = Rc::new(RefCell::new(Vec::new()));
        let callback = actions.clone();
        ui.on_pin_clipboard_item(move |id| callback.borrow_mut().push(("pin", id.to_string())));
        let callback = actions.clone();
        ui.global::<ClipboardCleanup>()
            .on_remove(move |scope, id, _| {
                assert_eq!(scope, RemovalScope::Item);
                callback.borrow_mut().push(("remove", id.to_string()));
                ClipboardClearResult::Cleared
            });
        let callback = actions.clone();
        ui.on_copy_clipboard_item(move |id| callback.borrow_mut().push(("copy", id.to_string())));
        let callback = actions.clone();
        ui.on_edit_clipboard_item(move |id| callback.borrow_mut().push(("edit", id.to_string())));
        settle_window(ui.window())?;
        assert_eq!(
            refreshes.replace(0),
            1,
            "opening the workspace loads history once"
        );
        click_control(&runtime, ui.window(), "history-pin")?;
        click_control(&runtime, ui.window(), "history-edit")?;
        click_control(&runtime, ui.window(), "history-copy")?;
        click_control(&runtime, ui.window(), "history-remove")?;
        settle_window(ui.window())?;
        assert!(ui.get_modal_visible());
        click_control(&runtime, ui.window(), "clipboard-confirm-clear")?;
        settle_window(ui.window())?;
        assert_eq!(
            &*actions.borrow(),
            &[
                ("pin", "2".to_owned()),
                ("edit", "2".to_owned()),
                ("copy", "2".to_owned()),
                ("remove", "2".to_owned()),
            ]
        );
        click_control(&runtime, ui.window(), "clipboard-filter")?;
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::Return)?;
        settle_window(ui.window())?;
        assert_eq!(ui.get_clipboard_filter(), ClipboardFilter::Images);
        assert!(!is_visible(
            &runtime,
            ui.window(),
            "clipboard-clear-unpinned"
        )?);
        ui.set_clipboard_query("1440".into());
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(ui.get_clipboard_query(), "");
        assert_eq!(ui.get_clipboard_filter(), ClipboardFilter::Images);
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(ui.get_clipboard_filter(), ClipboardFilter::All);
        assert_eq!(refreshes.get(), 3);
        Ok(())
    }

    #[test]
    fn compact_main_navigation_keeps_primary_actions_pointer_reachable()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (760, 520), 1.0)?;
        ui.set_totp_accounts(model(sample_totp_items()));

        let launcher_requests = Rc::new(Cell::new(0_u32));
        let selected_language = Rc::new(Cell::new(-1_i32));
        let callback = Rc::clone(&launcher_requests);
        ui.on_open_launcher(move || callback.set(callback.get() + 1));
        let callback = Rc::clone(&selected_language);
        ui.on_set_language(move |language| callback.set(language));

        settle_window(ui.window())?;

        choose_workspace_menu(&runtime, ui.window(), 0)?;
        assert_eq!(launcher_requests.get(), 1);

        click_control(&runtime, ui.window(), "navigation-totp")?;
        assert_eq!(ui.get_active_page(), 1);
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "totp-add")?;
        assert!(ui.get_show_totp_form());
        ui.set_show_totp_form(false);

        settle_window(ui.window())?;
        choose_workspace_menu(&runtime, ui.window(), 2)?;
        assert_eq!(ui.get_active_page(), 2);
        settle_window(ui.window())?;

        // The fourth language remains reachable on the minimum-width page.
        ui.invoke_present_status(ui.global::<I18n>().invoke_setting_saved(), false);
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "settings-language")?;
        settle_window(ui.window())?;
        for _ in 0..3 {
            runtime.press_key(ui.window(), Key::DownArrow)?;
        }
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(selected_language.get(), 3);
        Ok(())
    }

    #[test]
    fn totp_arrangement_row_activation_never_copies_a_code() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (760, 520), 1.0)?;
        ui.set_active_page(1);
        ui.set_totp_accounts(model(sample_totp_items()));
        ui.set_totp_arrange_mode(true);

        let selections = Rc::new(Cell::new(0_u32));
        let copies = Rc::new(Cell::new(0_u32));
        let selected_value = Rc::new(Cell::new(false));
        let callback = Rc::clone(&selections);
        let callback_value = Rc::clone(&selected_value);
        ui.on_select_totp(move |_, selected| {
            callback.set(callback.get() + 1);
            callback_value.set(selected);
        });
        let callback = Rc::clone(&copies);
        ui.on_copy_totp(move |_| callback.set(callback.get() + 1));

        settle_window(ui.window())?;

        click_control(&runtime, ui.window(), "totp-account-github")?;
        assert_eq!(selections.get(), 1);
        assert!(selected_value.get());
        assert_eq!(copies.get(), 0);

        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(selections.get(), 2);
        assert_eq!(copies.get(), 0);

        ui.set_totp_arrange_mode(false);
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(copies.get(), 1);
        Ok(())
    }

    #[test]
    fn hidden_application_row_keeps_details_available_without_a_dead_launch_action()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (760, 520), 1.0)?;
        ui.set_applications(model(vec![ApplicationItem {
            id: "hidden.desktop".into(),
            title: "Hidden application".into(),
            subtitle: "Excluded from launcher results".into(),
            glyph: "H".into(),
            hidden: true,
            ..Default::default()
        }]));

        let launches = Rc::new(Cell::new(0_u32));
        let inspections = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&launches);
        ui.on_launch_application(move |_| callback.set(callback.get() + 1));
        let callback = Rc::clone(&inspections);
        ui.on_inspect_application(move |_| callback.set(callback.get() + 1));

        settle_window(ui.window())?;

        // A hidden application cannot launch from the row, but either target
        // can open the inspector so that it may be made visible again.
        click_control(&runtime, ui.window(), "application-hidden.desktop")?;
        assert_eq!(launches.get(), 0);
        assert_eq!(inspections.get(), 1);

        click_control(&runtime, ui.window(), "application-details-hidden.desktop")?;
        assert_eq!(launches.get(), 0);
        assert_eq!(inspections.get(), 2);
        Ok(())
    }

    #[test]
    fn application_details_submit_only_an_actual_draft() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (960, 640), 1.0)?;
        ui.set_selected_application(ApplicationItem {
            id: "firefox.desktop".into(),
            title: "Firefox".into(),
            glyph: "F".into(),
            ..Default::default()
        });
        ui.set_application_alias("".into());
        ui.set_application_saved_alias("".into());
        ui.set_application_keywords("browser, web".into());
        ui.set_application_saved_keywords("browser, web".into());
        ui.set_application_hidden(false);
        ui.set_application_saved_hidden(false);
        ui.set_show_application_details(true);

        let saves = Rc::new(Cell::new(0_u32));
        let submitted_alias = Rc::new(RefCell::new(String::new()));
        let count = Rc::clone(&saves);
        let alias = Rc::clone(&submitted_alias);
        ui.on_save_application_preference(move |_, value, _, _| {
            count.set(count.get() + 1);
            *alias.borrow_mut() = value.to_string();
        });

        settle_window(ui.window())?;
        assert!(!ui.get_application_details_dirty());
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(saves.get(), 0);

        ui.set_application_alias("Daily browser".into());
        settle_window(ui.window())?;
        assert!(ui.get_application_details_dirty());
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(saves.get(), 1);
        assert_eq!(&*submitted_alias.borrow(), "Daily browser");

        ui.set_application_alias("".into());
        assert!(!ui.get_application_details_dirty());
        ui.set_application_keywords("browser".into());
        assert!(ui.get_application_details_dirty());
        ui.set_application_keywords("browser, web".into());
        assert!(!ui.get_application_details_dirty());
        ui.set_application_hidden(true);
        assert!(ui.get_application_details_dirty());
        ui.set_application_hidden(false);
        assert!(!ui.get_application_details_dirty());

        ui.set_application_alias("Temporary".into());
        ui.invoke_close_application_details();
        assert!(!ui.get_show_application_details());
        assert!(!ui.get_application_details_dirty());
        Ok(())
    }

    #[test]
    fn main_management_searches_support_keyboard_selection_and_primary_action()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (760, 520), 1.0)?;
        ui.set_applications(model(vec![
            ApplicationItem {
                id: "first.desktop".into(),
                title: "First".into(),
                glyph: "F".into(),
                ..Default::default()
            },
            ApplicationItem {
                id: "second.desktop".into(),
                title: "Second".into(),
                glyph: "S".into(),
                ..Default::default()
            },
            ApplicationItem {
                id: "third.desktop".into(),
                title: "Third".into(),
                glyph: "T".into(),
                ..Default::default()
            },
        ]));
        ui.set_totp_accounts(model(sample_totp_items()));

        let launched_application = Rc::new(Cell::new(0_i32));
        let copied_account = Rc::new(Cell::new(0_i32));
        let callback = Rc::clone(&launched_application);
        ui.on_launch_application(move |id| {
            callback.set(match id.as_str() {
                "first.desktop" => 1,
                "second.desktop" => 2,
                "third.desktop" => 3,
                _ => -1,
            });
        });
        let callback = Rc::clone(&copied_account);
        ui.on_copy_totp(move |id| {
            callback.set(match id.as_str() {
                "github" => 1,
                "cloudflare" => 2,
                "aws" => 3,
                _ => -1,
            });
        });

        settle_window(ui.window())?;
        runtime.shortcut(ui.window(), &[Key::Control], 'f')?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(
            launched_application.get(),
            3,
            "application selection must clamp at the final row"
        );

        ui.set_applications(model(vec![ApplicationItem {
            id: "hidden.desktop".into(),
            title: "Hidden".into(),
            glyph: "H".into(),
            hidden: true,
            ..Default::default()
        }]));
        settle_window(ui.window())?;
        runtime.shortcut(ui.window(), &[Key::Control], 'f')?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(
            launched_application.get(),
            3,
            "management search must not bypass a hidden application's launch restriction"
        );

        runtime.shortcut(ui.window(), &[Key::Control], '3')?;
        assert_eq!(ui.get_active_page(), 1);
        settle_window(ui.window())?;
        runtime.shortcut(ui.window(), &[Key::Control], 'f')?;
        runtime.press_key(ui.window(), 'x')?;
        assert_eq!(
            ui.get_totp_query(),
            "x",
            "Ctrl+F must focus the visible page"
        );
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(copied_account.get(), 2);

        ui.set_totp_accounts(model(Vec::new()));
        settle_window(ui.window())?;
        runtime.shortcut(ui.window(), &[Key::Control], 'f')?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(
            copied_account.get(),
            2,
            "an empty result list must never repeat the previous action"
        );
        Ok(())
    }

    #[test]
    fn search_clear_controls_are_pointer_reachable_and_restore_input_focus()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let launcher = LauncherWindow::new()?;
        launcher.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(launcher.window(), (650, 410), 1.0)?;
        launcher.set_query("fire".into());

        let launcher_edits = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&launcher_edits);
        launcher.on_query_edited(move |_| callback.set(callback.get() + 1));

        settle_window(launcher.window())?;
        let clear = runtime.find_by_id(launcher.window(), "launcher-search-clear")?;
        runtime.click(&clear)?;
        assert_eq!(launcher.get_query(), "");
        assert_eq!(launcher_edits.get(), 1);
        runtime.press_key(launcher.window(), 'x')?;
        assert_eq!(launcher.get_query(), "x");
        assert_eq!(launcher_edits.get(), 2);

        launcher.set_query("> printf ready".into());
        launcher.set_show_shell_output(true);
        settle_window(launcher.window())?;
        dispatch_pointer_click(launcher.window(), clear.center());
        assert_eq!(launcher.get_query(), "> printf ready");
        assert_eq!(
            launcher_edits.get(),
            2,
            "the read-only shell command must not expose an invisible clear action"
        );

        let main = MainWindow::new()?;
        main.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(main.window(), (960, 640), 1.0)?;
        main.set_application_query("calc".into());

        let application_edits = Rc::new(Cell::new(0_u32));
        let totp_edits = Rc::new(Cell::new(0_u32));
        let passkey_edits = Rc::new(Cell::new(0_u32));
        let reindex_requests = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&application_edits);
        main.on_application_query_edited(move |_| callback.set(callback.get() + 1));
        let callback = Rc::clone(&totp_edits);
        main.on_totp_query_edited(move |_| callback.set(callback.get() + 1));
        let callback = Rc::clone(&passkey_edits);
        main.on_passkey_query_edited(move |_| callback.set(callback.get() + 1));
        let callback = Rc::clone(&reindex_requests);
        main.on_reindex(move || callback.set(callback.get() + 1));

        settle_window(main.window())?;
        click_control(&runtime, main.window(), "application-search-clear")?;
        assert_eq!(main.get_application_query(), "");
        assert_eq!(application_edits.get(), 1);
        assert_eq!(reindex_requests.get(), 0, "clear must not activate refresh");
        runtime.press_key(main.window(), 'x')?;
        assert_eq!(main.get_application_query(), "x");
        assert_eq!(application_edits.get(), 2);

        main.set_active_page(1);
        main.set_totp_query("git".into());
        settle_window(main.window())?;
        click_control(&runtime, main.window(), "totp-search-clear")?;
        assert_eq!(main.get_totp_query(), "");
        assert_eq!(totp_edits.get(), 1);
        runtime.press_key(main.window(), 'x')?;
        assert_eq!(main.get_totp_query(), "x");
        assert_eq!(totp_edits.get(), 2);

        main.set_active_page(4);
        main.set_passkey_vault_created(true);
        main.set_passkey_manager_unlocked(true);
        main.set_passkey_manager_mode(1);
        main.set_passkey_query("github".into());
        main.set_passkey_credentials(model(vec![PasskeyItem {
            id: "github-work".into(),
            title: "work@example.com".into(),
            subtitle: "github.com".into(),
            ..Default::default()
        }]));
        main.set_show_passkey_manager(true);
        settle_window(main.window())?;
        click_control(&runtime, main.window(), "passkey-search-clear")?;
        assert_eq!(main.get_passkey_query(), "");
        assert_eq!(passkey_edits.get(), 1);
        runtime.press_key(main.window(), 'x')?;
        assert_eq!(main.get_passkey_query(), "x");
        assert_eq!(passkey_edits.get(), 2);
        Ok(())
    }

    #[test]
    fn update_proxy_edits_require_explicit_save() -> Result<(), Box<dyn Error>> {
        use oksyd::ui::Updates;
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        runtime.set_size(ui.window(), (760, 520), 1.0)?;
        ui.set_active_page(2);
        ui.set_settings_section(6);
        let updates = ui.global::<Updates>();
        let saved = Rc::new(Cell::new(false));
        let flag = Rc::clone(&saved);
        updates.on_save_proxy(move |value| flag.set(value == "localhost:8080"));
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "updates-proxy")?;
        runtime.type_text(ui.window(), "localhost:8080")?;
        settle_window(ui.window())?;
        assert!(updates.get_proxy_dirty());
        assert!(!saved.get());
        click_control(&runtime, ui.window(), "settings-section-3")?;
        settle_window(ui.window())?;
        ui.set_shell_executable("/draft".into());
        click_control(&runtime, ui.window(), "settings-done")?;
        settle_window(ui.window())?;
        runtime.shortcut(ui.window(), &[Key::Control], ',')?;
        settle_window(ui.window())?;
        assert_eq!(ui.get_shell_executable(), "/draft");
        click_control(&runtime, ui.window(), "settings-section-6")?;
        settle_window(ui.window())?;
        assert_eq!(updates.get_proxy_draft(), "localhost:8080");
        assert!(!saved.get());
        probe_disabled_control(&runtime, ui.window(), "updates-check")?;
        click_control(&runtime, ui.window(), "updates-proxy-cancel")?;
        settle_window(ui.window())?;
        assert!(!updates.get_proxy_dirty());
        assert!(!saved.get());
        click_control(&runtime, ui.window(), "updates-proxy")?;
        runtime.type_text(ui.window(), "localhost:8080")?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert!(saved.get());
        Ok(())
    }

    #[test]
    fn managed_shortcuts_open_the_desktop_even_without_a_binding() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(
            &runtime,
            2,
            "settings-system-shortcuts",
            (760, 520),
            1,
            false,
        )?;
        let window = ui.window();
        let requests = Rc::new(Cell::new(0_u32));
        let count = Rc::clone(&requests);
        ui.on_configure_shortcuts(move || count.set(count.get() + 1));
        let recorded = Rc::new(Cell::new(false));
        let flag = Rc::clone(&recorded);
        ui.on_set_hotkey(move |_, _, _, _, _, _| flag.set(true));
        settle_window(window)?;
        for id in ["settings-hotkey", "settings-clipboard-hotkey"] {
            assert!(is_visible(&runtime, window, &format!("{id}-value"))?);
            assert!(!is_visible(&runtime, window, &format!("{id}-authorize"))?);
            click_control(&runtime, window, id)?;
            runtime.shortcut(window, &[Key::Meta], 'v')?;
        }
        assert_eq!(requests.get(), 2);
        assert!(!recorded.get());

        let value = "settings-clipboard-hotkey-value";
        let previous = runtime.find_by_id(window, value)?.bounds();
        ui.set_clipboard_shortcut("Super + V".into());
        settle_window(window)?;
        let updated = runtime.find_by_id(window, value)?;
        assert!(updated.is_visible() && updated.bounds().width < previous.width);

        ui.set_clipboard_shortcut("".into());
        ui.set_clipboard_shortcut_error(true);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, value)?);
        assert!(!is_visible(
            &runtime,
            window,
            "settings-clipboard-hotkey-authorize"
        )?);
        click_control(&runtime, window, "settings-clipboard-hotkey")?;
        assert_eq!(requests.get(), 3);
        ui.set_busy(true);
        settle_window(window)?;
        probe_disabled_control(&runtime, window, "settings-hotkey")?;
        assert_eq!(requests.get(), 3);
        Ok(())
    }

    #[test]
    fn first_shortcut_requires_explicit_authorization_and_blocks_reentry()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ShortcutTarget;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 2, "settings-shortcut-setup", (760, 520), 1, false)?;
        let window = ui.window();
        let requests = Rc::new(RefCell::new(Vec::new()));
        let log = Rc::clone(&requests);
        ui.on_authorize_shortcut(move |target| log.borrow_mut().push(target));
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "settings-clipboard-hotkey")?);
        assert!(!is_visible(&runtime, window, "settings-hotkey-value")?);
        assert!(is_visible(&runtime, window, "settings-hotkey-suggestion")?);
        assert!(requests.borrow().is_empty());
        click_control(&runtime, window, "settings-hotkey-authorize")?;
        ui.set_shortcuts_pending(true);
        settle_window(window)?;
        probe_disabled_control(&runtime, window, "settings-hotkey")?;
        probe_disabled_control(&runtime, window, "settings-hotkey-authorize")?;
        assert_eq!(requests.borrow().as_slice(), &[ShortcutTarget::Launcher]);
        ui.set_hotkey_display("Ctrl + Space".into());
        ui.set_launcher_managed(true);
        ui.set_shortcuts_pending(false);
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "settings-hotkey-value")?);
        assert!(!is_visible(&runtime, window, "settings-hotkey-suggestion")?);
        assert!(!is_visible(&runtime, window, "settings-hotkey-authorize")?);
        Ok(())
    }

    #[test]
    fn screenshot_suggestion_needs_explicit_approval_then_follows_the_desktop()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ShortcutTarget;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 2, "settings-shortcut-setup", (760, 520), 1, false)?;
        let window = ui.window();
        let edit = "settings-screenshot-hotkey";
        let submit = "settings-screenshot-hotkey-authorize";
        let suggestion = "settings-screenshot-hotkey-suggestion";
        let disabled = "settings-screenshot-hotkey-disabled";
        let requests = Rc::new(RefCell::new(Vec::new()));
        let log = requests.clone();
        ui.on_authorize_shortcut(move |target| log.borrow_mut().push(target));
        let recorded = Rc::new(Cell::new(None));
        let result = recorded.clone();
        ui.on_set_hotkey(move |target, _, _, _, _, _| result.set(Some(target)));
        let configured = Rc::new(Cell::new(false));
        let flag = configured.clone();
        ui.on_configure_shortcuts(move || flag.set(true));
        settle_window(window)?;
        assert!(is_visible(&runtime, window, suggestion)?);
        assert!(!is_visible(&runtime, window, disabled)?);
        click_control(&runtime, window, edit)?;
        settle_window(window)?;
        assert!(ui.get_settings_recording_shortcut());
        assert!(!runtime.find_by_id(window, submit)?.is_enabled());
        runtime.shortcut(window, &[Key::Alt], 's')?;
        assert_eq!(recorded.get(), Some(ShortcutTarget::Screenshot));
        ui.set_screenshot_suggestion("Alt + S".into());
        settle_window(window)?;
        assert!(requests.borrow().is_empty());
        click_control(&runtime, window, submit)?;
        ui.set_shortcuts_pending(true);
        settle_window(window)?;
        probe_disabled_control(&runtime, window, submit)?;
        assert_eq!(requests.borrow().as_slice(), &[ShortcutTarget::Screenshot]);

        ui.set_shortcuts_pending(false);
        ui.set_screenshot_managed(true);
        ui.set_screenshot_shortcut("Alt + S".into());
        settle_window(window)?;
        assert!(is_visible(
            &runtime,
            window,
            "settings-screenshot-hotkey-value"
        )?);
        assert!(!is_visible(&runtime, window, suggestion)?);
        assert!(!is_visible(&runtime, window, submit)?);
        assert!(!is_visible(
            &runtime,
            window,
            "settings-screenshot-hotkey-disable"
        )?);
        ui.set_screenshot_shortcut("".into());
        settle_window(window)?;
        assert!(is_visible(&runtime, window, disabled)?);
        click_control(&runtime, window, edit)?;
        assert!(configured.get());
        assert!(!ui.get_settings_recording_shortcut());
        Ok(())
    }

    #[test]
    fn native_screenshot_shortcut_can_be_disabled_and_recorded_again() -> Result<(), Box<dyn Error>>
    {
        use oksyd::ui::ShortcutTarget;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 2, "", (760, 520), 1, false)?;
        let window = ui.window();
        let edit = "settings-screenshot-hotkey";
        let disable_button = "settings-screenshot-hotkey-disable";
        let disabled = "settings-screenshot-hotkey-disabled";
        let cleared = Rc::new(Cell::new(false));
        let flag = cleared.clone();
        ui.on_disable_screenshot_shortcut(move || flag.set(true));
        let edits = Rc::new(RefCell::new(Vec::new()));
        let log = edits.clone();
        ui.on_set_hotkey(move |target, key, ctrl, alt, shift, meta| {
            log.borrow_mut()
                .push((target, key, [ctrl, alt, shift, meta]));
        });
        settle_window(window)?;
        click_control(&runtime, window, disable_button)?;
        assert!(cleared.get());
        ui.set_screenshot_shortcut("".into());
        settle_window(window)?;
        assert!(is_visible(&runtime, window, disabled)?);
        assert!(!is_visible(&runtime, window, disable_button)?);
        click_control(&runtime, window, edit)?;
        runtime.press_key(window, Key::Escape)?;
        settle_window(window)?;
        assert!(!ui.get_settings_recording_shortcut());
        assert!(is_visible(&runtime, window, disabled)?);
        click_control(&runtime, window, edit)?;
        runtime.shortcut(window, &[Key::Control, Key::Alt], 's')?;
        assert_eq!(
            edits.borrow().as_slice(),
            &[(
                ShortcutTarget::Screenshot,
                "s".into(),
                [true, true, false, false]
            )]
        );
        ui.set_screenshot_shortcut_error(true);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, disabled)?);
        Ok(())
    }

    #[test]
    fn clipboard_storage_requires_opt_in_and_allows_retry_after_disable()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ClipboardStorageStatus;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 2, "settings-shortcut-setup", (760, 520), 1, false)?;
        let window = ui.window();
        let persistent = "clipboard-scope-2";
        let retry = "settings-clipboard-storage-retry";
        let changes = Rc::new(RefCell::new(Vec::new()));
        let log = changes.clone();
        let weak = ui.as_weak();
        ui.on_set_clipboard_scope(move |scope, include| {
            let ui = weak.unwrap();
            ui.set_clipboard_persistent(scope != 0);
            ui.set_clipboard_pinned_only(scope == 1);
            log.borrow_mut().push((scope, include));
        });
        let weak = ui.as_weak();
        ui.on_set_clipboard_history(move |enabled| {
            weak.unwrap().set_clipboard_history_enabled(enabled);
        });
        let retention = Rc::new(Cell::new(-1));
        let value = retention.clone();
        ui.on_set_clipboard_retention(move |index| value.set(index));
        let limit = Rc::new(Cell::new(-1));
        let value = limit.clone();
        ui.on_set_clipboard_limit(move |index| value.set(index));
        let retries = Rc::new(Cell::new(0_u32));
        let count = retries.clone();
        ui.on_retry_clipboard_storage(move || count.set(count.get() + 1));

        settle_window(window)?;
        click_control(&runtime, window, "settings-section-2")?;
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, persistent)?);
        click_control(&runtime, window, "settings-clipboard-history")?;
        settle_window(window)?;
        assert!(!ui.get_clipboard_persistent());
        assert!(changes.borrow().is_empty());
        click_control(&runtime, window, "clipboard-retention-4")?;
        click_control(&runtime, window, "clipboard-limit-2")?;
        assert_eq!((retention.get(), limit.get()), (3, 2));
        click_control(&runtime, window, persistent)?;
        settle_window(window)?;
        assert!(!ui.get_clipboard_persistent());
        runtime.press_key(window, Key::Escape)?;
        settle_window(window)?;
        assert!(changes.borrow().is_empty());
        click_control(&runtime, window, "clipboard-scope-1")?;
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-prompt-confirm")?;
        settle_window(window)?;
        assert!(ui.get_clipboard_pinned_only());
        click_control(&runtime, window, persistent)?;
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-include")?;
        click_control(&runtime, window, "clipboard-prompt-confirm")?;
        settle_window(window)?;
        assert!(ui.get_clipboard_persistent());
        assert!(!is_visible(&runtime, window, retry)?);
        ui.set_clipboard_storage_status(ClipboardStorageStatus::WaitingForKeyring);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, retry)?);
        ui.set_clipboard_storage_status(ClipboardStorageStatus::Failed);
        settle_window(window)?;
        click_control(&runtime, window, retry)?;
        click_control(&runtime, window, "clipboard-scope-0")?;
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-prompt-confirm")?;
        settle_window(window)?;
        assert_eq!(
            changes.borrow().as_slice(),
            [(1, false), (2, true), (0, false)]
        );
        click_control(&runtime, window, "settings-clipboard-history")?;
        settle_window(window)?;
        assert!(ui.get_clipboard_history_enabled());
        click_control(&runtime, window, "clipboard-prompt-confirm")?;
        settle_window(window)?;
        assert!(!ui.get_clipboard_history_enabled());
        assert!(!is_visible(&runtime, window, persistent)?);
        click_control(&runtime, window, retry)?;
        assert_eq!(retries.get(), 2);
        ui.set_clipboard_storage_status(ClipboardStorageStatus::Ready);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, retry)?);
        Ok(())
    }

    #[test]
    fn clipboard_cleanup_defaults_to_last_quarter_hour_and_protects_pins()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 3, "", (760, 520), 1, false)?;
        let window = ui.window();
        ui.set_clipboard_history_enabled(true);
        let changes = Rc::new(RefCell::new(Vec::new()));
        let log = changes.clone();
        ui.on_preview_clipboard_clear(|range, _| super::clear_fixture(i32::from(range != 0), 0, 0));
        ui.on_clear_clipboard_history(move |range, pins, system, _| {
            log.borrow_mut().push((range, pins, system));
            ClipboardClearResult::Cleared
        });
        let checked = |id| runtime.find_by_id(window, id).map(|item| item.is_checked());
        for select_all in [false, true] {
            ui.invoke_open_clipboard_preferences(true);
            settle_window(window)?;
            assert!(ui.get_modal_visible());
            assert!(checked("clipboard-range-1")?);
            assert!(!checked("clipboard-include")?);
            assert!(!checked("clipboard-clear-system")?);
            if select_all {
                click_control(&runtime, window, "clipboard-range-0")?;
                settle_window(window)?;
                probe_disabled_control(&runtime, window, "clipboard-prompt-confirm")?;
                click_control(&runtime, window, "clipboard-range-3")?;
                settle_window(window)?;
                click_control(&runtime, window, "clipboard-include")?;
                click_control(&runtime, window, "clipboard-clear-system")?;
                assert!(checked("clipboard-range-3")?);
                assert!(checked("clipboard-include")?);
                assert!(checked("clipboard-clear-system")?);
            }
            click_control(&runtime, window, "clipboard-prompt-confirm")?;
            settle_window(window)?;
            assert!(!ui.get_modal_visible());
            assert_eq!(ui.get_active_page(), 3);
        }
        assert_eq!(
            changes.borrow().as_slice(),
            [(1, false, false), (3, true, true)]
        );
        Ok(())
    }

    #[test]
    fn clipboard_cleanup_rechecks_consent_and_distinguishes_unloaded_items()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ClipboardStorageStatus;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 3, "", (760, 520), 1, false)?;
        let window = ui.window();
        ui.set_clipboard_history_enabled(true);
        ui.set_clipboard_persistent(true);
        ui.set_clipboard_storage_status(ClipboardStorageStatus::Failed);
        ui.on_preview_clipboard_clear(|range, _| super::clear_fixture(i32::from(range != 0), 0, 0));
        let result = Rc::new(Cell::new(None));
        let action = result.clone();
        ui.on_clear_clipboard_history(move |range, pins, system, _| {
            action.set(Some((range, pins, system)));
            ClipboardClearResult::Cleared
        });
        ui.invoke_open_clipboard_preferences(true);
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-matching-count")?);
        assert!(is_visible(&runtime, window, "clipboard-deferred-cleanup")?);
        click_control(&runtime, window, "clipboard-clear-system")?;
        click_control(&runtime, window, "clipboard-range-3")?;
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-prompt-confirm")?;
        assert_eq!(result.take(), Some((3, false, false)));
        ui.invoke_open_clipboard_preferences(true);
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-range-0")?;
        settle_window(window)?;
        probe_disabled_control(&runtime, window, "clipboard-clear-system")?;
        ui.set_clipboard_storage_status(ClipboardStorageStatus::Ready);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "clipboard-deferred-cleanup")?);
        probe_disabled_control(&runtime, window, "clipboard-prompt-confirm")?;
        assert_eq!(result.take(), None);
        Ok(())
    }

    #[test]
    fn clipboard_settings_show_the_effect_of_a_shorter_retention_before_saving()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 2, "settings-clipboard", (920, 1000), 1, false)?;
        let window = ui.window();
        ui.on_count_pruned(|retention, index| if retention && index == 4 { 3 } else { 0 });
        let saved = Rc::new(Cell::new(None));
        let result = saved.clone();
        ui.on_set_clipboard_retention(move |index| result.set(Some(index)));
        let action = Rc::new(Cell::new(None));
        let capture = action.clone();
        ui.on_privacy_action(move |id| {
            capture.set(Some(id));
            true
        });
        settle_window(window)?;
        click_control(&runtime, window, "settings-clipboard-privacy")?;
        assert_eq!(action.take(), Some(ClipboardPrivacyAction::Toggle));
        ui.set_privacy(ClipboardPrivacyState {
            paused: true,
            hidden: true,
            ..Default::default()
        });
        settle_window(window)?;
        click_control(&runtime, window, "settings-clipboard-resume")?;
        assert_eq!(action.take(), Some(ClipboardPrivacyAction::Resume));
        click_control(&runtime, window, "settings-clipboard-show-previews")?;
        assert_eq!(action.take(), Some(ClipboardPrivacyAction::TogglePreviews));
        click_control(&runtime, window, "clipboard-retention-0")?;
        settle_window(window)?;
        assert!(is_visible(&runtime, window, "clipboard-matching-count")?);
        assert_eq!(saved.take(), None);
        runtime.press_key(window, Key::Escape)?;
        assert_eq!(saved.take(), None);
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-retention-0")?;
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-prompt-confirm")?;
        assert_eq!(saved.take(), Some(4));
        Ok(())
    }

    #[test]
    fn clipboard_image_storage_changes_wait_for_explicit_confirmation() -> Result<(), Box<dyn Error>>
    {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 2, "settings-clipboard", (920, 1000), 1, false)?;
        let window = ui.window();
        ui.set_clipboard_persistent(true);
        let changes = Rc::new(RefCell::new(Vec::new()));
        let log = changes.clone();
        let weak = ui.as_weak();
        ui.on_set_clipboard_images_in_memory(move |memory, include| {
            weak.unwrap().set_clipboard_images_in_memory(memory);
            log.borrow_mut().push((memory, include));
        });
        let weak = ui.as_weak();
        ui.on_set_clipboard_record_images(move |enabled| {
            weak.unwrap().set_clipboard_record_images(enabled);
        });
        let weak = ui.as_weak();
        ui.on_set_clipboard_protect_remote(move |enabled| {
            weak.unwrap().set_clipboard_protect_remote(enabled);
        });
        settle_window(window)?;
        assert!(is_visible(
            &runtime,
            window,
            "settings-clipboard-secrets-detail"
        )?);
        click_control(&runtime, window, "settings-record-images")?;
        click_control(&runtime, window, "settings-protect-remote")?;
        assert!(!ui.get_clipboard_record_images() && !ui.get_clipboard_protect_remote());
        for confirm in [false, true, true] {
            click_control(&runtime, window, "settings-images-in-memory")?;
            settle_window(window)?;
            if confirm {
                if ui.get_clipboard_images_in_memory() {
                    click_control(&runtime, window, "clipboard-include")?;
                }
                click_control(&runtime, window, "clipboard-prompt-confirm")?;
            } else {
                click_control(&runtime, window, "clipboard-prompt-cancel")?;
                assert!(changes.borrow().is_empty());
            }
            settle_window(window)?;
        }
        assert_eq!(changes.borrow().as_slice(), [(true, false), (false, true)]);
        assert!(!ui.get_clipboard_record_images());
        Ok(())
    }

    #[test]
    fn clipboard_suggestions_are_editable_across_authorization_retries()
    -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ShortcutTarget;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 2, "settings-shortcut-setup", (760, 520), 1, false)?;
        let window = ui.window();
        let requests = Rc::new(RefCell::new(Vec::new()));
        let log = Rc::clone(&requests);
        ui.on_authorize_shortcut(move |target| log.borrow_mut().push(target));
        let edits = Rc::new(RefCell::new(Vec::new()));
        let log = Rc::clone(&edits);
        ui.on_set_hotkey(move |target, key, ctrl, alt, shift, meta| {
            log.borrow_mut()
                .push((target, key, [ctrl, alt, shift, meta]));
        });
        let enabled = Rc::new(Cell::new(false));
        let flag = Rc::clone(&enabled);
        ui.on_set_clipboard_history(move |on| flag.set(on));
        let edit = "settings-clipboard-hotkey";
        let submit = "settings-clipboard-hotkey-authorize";
        let suggestion = "settings-clipboard-hotkey-suggestion";
        settle_window(window)?;
        click_control(&runtime, window, "settings-section-2")?;
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, edit)?);
        click_control(&runtime, window, "settings-clipboard-history")?;
        settle_window(window)?;
        assert!(enabled.get());
        assert!(is_visible(&runtime, window, suggestion)?);
        assert!(requests.borrow().is_empty());
        click_control(&runtime, window, edit)?;
        settle_window(window)?;
        assert!(!runtime.find_by_id(window, submit)?.is_enabled());
        runtime.shortcut(window, &[Key::Meta], 'v')?;
        assert_eq!(
            edits.borrow().as_slice(),
            &[(
                ShortcutTarget::Clipboard,
                "v".into(),
                [false, false, false, true]
            )]
        );
        ui.set_clipboard_suggestion("Super + V".into());
        settle_window(window)?;
        assert!(requests.borrow().is_empty());
        click_control(&runtime, window, submit)?;
        ui.set_shortcuts_pending(true);
        settle_window(window)?;
        probe_disabled_control(&runtime, window, edit)?;
        probe_disabled_control(&runtime, window, submit)?;

        ui.set_shortcuts_pending(false);
        ui.set_clipboard_shortcut_error(true);
        settle_window(window)?;
        assert!(is_visible(&runtime, window, suggestion)?);
        click_control(&runtime, window, edit)?;
        runtime.shortcut(window, &[Key::Alt], 'c')?;
        assert_eq!(edits.borrow().len(), 2);
        ui.set_clipboard_suggestion("Alt + C".into());
        settle_window(window)?;
        click_control(&runtime, window, submit)?;
        assert_eq!(
            requests.borrow().as_slice(),
            &[ShortcutTarget::Clipboard; 2]
        );
        ui.set_clipboard_shortcut_error(false);
        ui.set_clipboard_managed(true);
        ui.set_clipboard_shortcut("Alt + C".into());
        settle_window(window)?;
        assert!(is_visible(&runtime, window, edit)?);
        assert!(is_visible(
            &runtime,
            window,
            "settings-clipboard-hotkey-value"
        )?);
        assert!(!is_visible(&runtime, window, suggestion)?);
        assert!(!is_visible(&runtime, window, submit)?);
        click_control(&runtime, window, "settings-section-0")?;
        settle_window(window)?;
        assert!(is_visible(
            &runtime,
            window,
            "settings-clipboard-hotkey-value"
        )?);
        assert!(!is_visible(&runtime, window, submit)?);
        Ok(())
    }

    #[test]
    fn enabling_history_from_the_workspace_does_not_authorize_a_shortcut()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 3, "settings-shortcut-setup", (760, 520), 1, false)?;
        let window = ui.window();
        let requests = Rc::new(Cell::new(0_u32));
        let count = Rc::clone(&requests);
        ui.on_authorize_shortcut(move |_| count.set(count.get() + 1));
        let weak = ui.as_weak();
        ui.on_set_clipboard_history(move |enabled| {
            weak.unwrap().set_clipboard_history_enabled(enabled);
        });
        settle_window(window)?;
        click_control(&runtime, window, "clipboard-enable-history")?;
        assert!(ui.get_clipboard_history_enabled());
        ui.set_active_page(2);
        settle_window(window)?;
        assert!(is_visible(
            &runtime,
            window,
            "settings-clipboard-hotkey-suggestion"
        )?);
        assert!(!is_visible(
            &runtime,
            window,
            "settings-clipboard-hotkey-value"
        )?);
        ui.set_clipboard_shortcut_error(true);
        ui.set_clipboard_history_enabled(false);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "settings-clipboard-hotkey")?);
        assert_eq!(requests.get(), 0);
        Ok(())
    }

    #[test]
    fn shortcut_editors_capture_their_own_chord_and_cancel_cleanly() -> Result<(), Box<dyn Error>> {
        use oksyd::ui::ShortcutTarget;
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 2, "", (760, 520), 1, false)?;
        let submissions = Rc::new(RefCell::new(Vec::new()));
        let log = submissions.clone();
        ui.on_set_hotkey(move |action, key, ctrl, alt, shift, meta| {
            log.borrow_mut()
                .push((action, key.to_string(), [ctrl, alt, shift, meta]));
        });
        settle_window(ui.window())?;
        assert!(!is_visible(
            &runtime,
            ui.window(),
            "settings-hotkey-authorize"
        )?);
        click_control(&runtime, ui.window(), "settings-clipboard-hotkey")?;
        runtime.shortcut(ui.window(), &[Key::Control], '2')?;
        assert_eq!(ui.get_active_page(), 2);
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "settings-clipboard-hotkey")?;
        runtime.shortcut(ui.window(), &[Key::Meta], 'v')?;
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "settings-hotkey")?;
        runtime.press_key(ui.window(), Key::Escape)?;
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "settings-hotkey")?;
        runtime.shortcut(ui.window(), &[Key::Alt], 'g')?;
        assert_eq!(
            submissions.borrow().as_slice(),
            &[
                (
                    ShortcutTarget::Clipboard,
                    "2".to_owned(),
                    [true, false, false, false]
                ),
                (
                    ShortcutTarget::Clipboard,
                    "v".to_owned(),
                    [false, false, false, true]
                ),
                (
                    ShortcutTarget::Launcher,
                    "g".to_owned(),
                    [false, true, false, false]
                ),
            ]
        );
        Ok(())
    }

    #[test]
    fn manual_updates_explain_the_reason_and_only_link_to_the_release() -> Result<(), Box<dyn Error>>
    {
        use oksyd::ui::{UpdateDelivery, Updates};
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 2, "settings-update-manual", (760, 520), 1, false)?;
        let window = ui.window();
        let updates = ui.global::<Updates>();
        assert!(updates.get_automatic());
        let visits = Rc::new(Cell::new(0_u32));
        let count = Rc::clone(&visits);
        updates.on_view_release(move || count.set(count.get() + 1));

        let mut explanations = HashSet::new();
        for reason in [
            UpdateDelivery::MutableRelease,
            UpdateDelivery::UnsupportedBuild,
            UpdateDelivery::MissingPackage,
            UpdateDelivery::InvalidPackage,
            UpdateDelivery::MissingDigest,
        ] {
            updates.set_delivery(reason);
            settle_window(window)?;
            assert!(updates.get_available() && !updates.get_can_install());
            let detail = updates.get_detail();
            assert!(!detail.is_empty() && explanations.insert(detail.to_string()));
            assert!(
                is_visible(&runtime, window, "updates-detail")?,
                "{reason:?}"
            );
            for id in [
                "updates-progress",
                "updates-download",
                "updates-install",
                "updates-cancel",
            ] {
                assert!(!is_visible(&runtime, window, id)?, "{reason:?} {id}");
            }
            let previous = visits.get();
            click_control(&runtime, window, "updates-release")?;
            assert_eq!(visits.get(), previous + 1);
        }
        Ok(())
    }

    #[test]
    fn update_actions_follow_the_download_state() -> Result<(), Box<dyn Error>> {
        use oksyd::ui::{UpdateDelivery, UpdateStatus, Updates};
        // A byte count times 100 can exceed i32 even for a valid installer.
        const TOTAL: i32 = 256 * 1024 * 1024;
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (760, 520), 1.0)?;
        let updates = ui.global::<Updates>();
        updates.set_version("0.2.0".into());
        updates.set_delivery(UpdateDelivery::InApp);
        let started = Rc::new(Cell::new(false));
        let cancelled = Rc::new(Cell::new(false));
        let flag = started.clone();
        updates.on_download(move || flag.set(true));
        let flag = cancelled.clone();
        updates.on_cancel(move || flag.set(true));
        settle_window(ui.window())?;
        choose_workspace_menu(&runtime, ui.window(), 2)?;
        settle_window(ui.window())?;
        assert_eq!(ui.get_active_page(), 2);
        assert_eq!(ui.get_settings_section(), 0);
        choose_workspace_menu(&runtime, ui.window(), 4)?;
        settle_window(ui.window())?;
        assert_eq!(ui.get_settings_section(), 6);
        click_control(&runtime, ui.window(), "updates-download")?;
        assert!(started.get());
        let window = ui.window();
        assert_eq!(updates.get_progress(), 0);
        updates.set_total_bytes(TOTAL);
        for (status, bytes, percent) in [
            (UpdateStatus::Preparing, 0, 0),
            (UpdateStatus::Retrying, 0, 0),
            (UpdateStatus::Downloading, TOTAL / 4 * 3, 75),
            (UpdateStatus::Verifying, TOTAL, 100),
        ] {
            updates.set_status(status);
            updates.set_downloaded_bytes(bytes);
            settle_window(window)?;
            assert!(updates.get_busy() && updates.get_downloading());
            assert_eq!(updates.get_progress(), percent);
            if status == UpdateStatus::Downloading {
                assert!(updates.get_menu_label().contains("75"));
                let detail = updates.get_detail();
                assert!(detail.contains("75") && detail.contains("192") && detail.contains("256"));
            }
            assert!(is_visible(&runtime, window, "updates-detail")?);
            assert_eq!(
                is_visible(&runtime, window, "updates-progress")?,
                status == UpdateStatus::Downloading
            );
            for id in ["updates-download", "updates-install", "updates-check"] {
                assert!(!is_visible(&runtime, window, id)?);
            }
            cancelled.set(false);
            click_control(&runtime, window, "updates-cancel")?;
            assert!(cancelled.get());
        }
        for status in [
            UpdateStatus::DownloadCancelled,
            UpdateStatus::DownloadFailed,
        ] {
            updates.set_status(status);
            started.set(false);
            settle_window(window)?;
            assert!(!updates.get_busy());
            assert!(is_visible(&runtime, window, "updates-detail")?);
            assert!(!is_visible(&runtime, window, "updates-progress")?);
            assert!(!is_visible(&runtime, window, "updates-install")?);
            click_control(&runtime, window, "updates-download")?;
            assert!(started.get());
        }
        Ok(())
    }

    #[test]
    fn update_installation_requires_a_click_and_cannot_run_twice() -> Result<(), Box<dyn Error>> {
        use oksyd::ui::{UpdateDelivery, UpdateStatus, Updates};
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        let window = ui.window();
        runtime.set_size(window, (760, 520), 1.0)?;
        ui.set_active_page(2);
        ui.set_settings_section(6);
        let updates = ui.global::<Updates>();
        updates.set_version("0.2.0".into());
        let installs = Rc::new(Cell::new(0_u32));
        let count = Rc::clone(&installs);
        updates.on_install(move || count.set(count.get() + 1));
        let restarted = Rc::new(Cell::new(false));
        let flag = Rc::clone(&restarted);
        updates.on_restart(move || flag.set(true));

        settle_window(window)?;
        assert!(is_visible(&runtime, window, "updates-release")?);
        assert!(!is_visible(&runtime, window, "updates-download")?);
        assert!(!is_visible(&runtime, window, "updates-install")?);

        updates.set_delivery(UpdateDelivery::InApp);
        for status in [
            UpdateStatus::Ready,
            UpdateStatus::InstallCancelled,
            UpdateStatus::InstallFailed,
        ] {
            let before = installs.get();
            updates.set_status(status);
            settle_window(window)?;
            assert!(!is_visible(&runtime, window, "updates-download")?);
            assert_eq!(installs.get(), before);
            click_control(&runtime, window, "updates-install")?;
            assert_eq!(installs.get(), before + 1);
            updates.set_status(UpdateStatus::Installing);
            settle_window(window)?;
            assert!(updates.get_busy());
            for id in [
                "updates-install",
                "updates-check",
                "updates-cancel",
                "updates-restart",
            ] {
                assert!(!is_visible(&runtime, window, id)?);
            }
            probe_disabled_control(&runtime, window, "updates-automatic")?;
        }

        updates.set_status(UpdateStatus::RestartRequired);
        settle_window(window)?;
        assert!(!is_visible(&runtime, window, "updates-install")?);
        assert!(!is_visible(&runtime, window, "updates-download")?);
        assert!(!restarted.get());
        click_control(&runtime, window, "updates-restart")?;
        assert!(restarted.get());
        Ok(())
    }

    #[test]
    fn busy_surfaces_block_dismissal_and_visible_reentry_paths() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (960, 640), 1.0)?;
        ui.set_active_page(2);
        ui.set_busy(true);

        let dismissals = Rc::new(Cell::new(0_u32));
        let launcher_requests = Rc::new(Cell::new(0_u32));
        let theme_changes = Rc::new(Cell::new(0_u32));
        let reindex_requests = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&dismissals);
        ui.on_dismiss(move || callback.set(callback.get() + 1));
        let callback = Rc::clone(&launcher_requests);
        ui.on_open_launcher(move || callback.set(callback.get() + 1));
        let callback = Rc::clone(&theme_changes);
        ui.on_set_theme(move |_| callback.set(callback.get() + 1));
        let callback = Rc::clone(&reindex_requests);
        ui.on_reindex(move || callback.set(callback.get() + 1));

        settle_window(ui.window())?;
        assert!(ui.get_close_blocked());
        runtime.press_key(ui.window(), Key::Escape)?;
        probe_disabled_control(&runtime, ui.window(), "workspace-menu")?;
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Return)?;
        probe_disabled_control(&runtime, ui.window(), "theme-1")?;
        probe_disabled_control(&runtime, ui.window(), "settings-section-1")?;
        assert_eq!(ui.get_settings_section(), 0);
        ui.set_settings_section(1);
        settle_window(ui.window())?;
        probe_disabled_control(&runtime, ui.window(), "settings-refresh")?;
        ui.set_settings_section(0);
        settle_window(ui.window())?;
        assert_eq!(dismissals.get(), 0);
        assert_eq!(launcher_requests.get(), 0);
        assert_eq!(theme_changes.get(), 0);
        assert_eq!(reindex_requests.get(), 0);

        ui.set_busy(false);
        settle_window(ui.window())?;
        assert!(!ui.get_close_blocked());
        choose_workspace_menu(&runtime, ui.window(), 0)?;
        click_control(&runtime, ui.window(), "theme-1")?;
        click_control(&runtime, ui.window(), "settings-section-1")?;
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "settings-refresh")?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(launcher_requests.get(), 1);
        assert_eq!(theme_changes.get(), 1);
        assert_eq!(reindex_requests.get(), 1);
        assert_eq!(dismissals.get(), 1);

        let launcher = LauncherWindow::new()?;
        launcher.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(launcher.window(), (520, 320), 1.0)?;
        launcher.set_show_totp_form(true);
        launcher.set_busy(true);
        let launcher_dismissals = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&launcher_dismissals);
        launcher.on_dismiss(move || callback.set(callback.get() + 1));

        settle_window(launcher.window())?;
        assert!(launcher.get_close_blocked());
        runtime.press_key(launcher.window(), Key::Escape)?;
        assert_eq!(launcher_dismissals.get(), 0);
        assert!(launcher.get_show_totp_form());

        launcher.set_busy(false);
        settle_window(launcher.window())?;
        assert!(!launcher.get_close_blocked());
        runtime.press_key(launcher.window(), Key::Escape)?;
        assert!(!launcher.get_show_totp_form());
        assert_eq!(launcher_dismissals.get(), 0);
        settle_window(launcher.window())?;
        runtime.press_key(launcher.window(), Key::Escape)?;
        assert_eq!(launcher_dismissals.get(), 1);
        Ok(())
    }

    #[test]
    fn page_changes_share_transaction_guards_and_lock_an_open_vault() -> Result<(), Box<dyn Error>>
    {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 0, "application-details", (1040, 700), 1, false)?;
        settle_window(ui.window())?;
        ui.set_application_alias("Draft alias".into());
        assert!(ui.get_application_details_dirty());
        ui.invoke_navigate_to(1);
        runtime.shortcut(ui.window(), &[Key::Control], '2')?;
        assert_eq!(ui.get_active_page(), 0);
        assert_eq!(ui.get_application_alias(), "Draft alias");
        ui.invoke_close_application_details();
        ui.set_busy(true);
        ui.invoke_navigate_to(2);
        assert_eq!(ui.get_active_page(), 0);
        ui.set_busy(false);
        ui.invoke_navigate_to(4);
        settle_window(ui.window())?;
        assert_eq!(ui.get_active_page(), 4);
        assert!(ui.get_show_passkey_manager());
        let closes = Rc::new(Cell::new(0));
        let capture = Rc::clone(&closes);
        ui.on_close_passkey_manager(move || capture.set(capture.get() + 1));
        ui.set_passkey_manager_password("temporary".into());
        ui.set_passkey_query("example".into());
        ui.set_passkey_manager_unlocked(true);
        ui.set_passkey_manager_mode(1);
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "vault-browser-settings")?;
        settle_window(ui.window())?;
        assert_eq!(ui.get_active_page(), 2);
        assert_eq!(ui.get_settings_section(), 4);
        assert_eq!(closes.get(), 1);
        assert!(!ui.get_show_passkey_manager());
        assert!(!ui.get_passkey_manager_unlocked());
        assert!(ui.get_passkey_manager_password().is_empty());
        assert!(ui.get_passkey_query().is_empty());
        Ok(())
    }

    #[test]
    fn revealed_code_expires_on_focus_loss_search_and_hide() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 1, "", (1040, 700), 1, false)?;
        let weak = ui.as_weak();
        ui.on_reveal_totp(move || {
            let main = weak.upgrade().unwrap();
            assert_eq!(main.get_totp_revealed_id(), "github");
            main.set_totp_revealed_value("123 456".into());
        });
        ui.show()?;
        runtime.set_window_active(ui.window(), true)?;
        settle_window(ui.window())?;
        for reason in ["focus", "search", "hide"] {
            click_control(&runtime, ui.window(), "totp-reveal-github")?;
            settle_window(ui.window())?;
            assert_eq!(ui.get_totp_revealed_id(), "github");
            assert_eq!(ui.get_totp_revealed_value(), "123 456");
            let generation = ui.get_totp_reveal_generation();
            match reason {
                "focus" => runtime.set_window_active(ui.window(), false)?,
                "search" => ui.set_totp_query("github".into()),
                _ => ui.invoke_prepare_for_hide(),
            }
            settle_window(ui.window())?;
            assert!(ui.get_totp_revealed_id().is_empty(), "{reason}");
            assert!(ui.get_totp_revealed_value().is_empty(), "{reason}");
            assert_ne!(ui.get_totp_reveal_generation(), generation);
            runtime.set_window_active(ui.window(), true)?;
            settle_window(ui.window())?;
        }
        ui.hide()?;
        Ok(())
    }

    #[test]
    fn menus_commit_by_keyboard_and_escape_does_not_close_the_workspace()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 0, "", (960, 640), 1, false)?;
        let dismissed = Rc::new(Cell::new(false));
        let capture = Rc::clone(&dismissed);
        ui.on_dismiss(move || capture.set(true));
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "application-filter")?;
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(ui.get_application_filter(), 1);
        ui.invoke_navigate_to(1);
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "totp-list-actions")?;
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Return)?;
        settle_window(ui.window())?;
        assert!(ui.get_show_totp_backup());
        assert_eq!(ui.get_totp_backup_mode(), 1);
        assert!(!ui.get_show_totp_form());
        runtime.press_key(ui.window(), Key::Escape)?;
        settle_window(ui.window())?;
        assert!(!ui.get_show_totp_backup());
        click_control(&runtime, ui.window(), "totp-more-github")?;
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert!(!dismissed.get());
        assert!(!ui.get_show_totp_form());
        click_control(&runtime, ui.window(), "totp-more-github")?;
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert!(ui.get_show_totp_form());
        Ok(())
    }

    #[test]
    fn capture_overflow_targets_the_existing_selection_and_keeps_the_editor_open()
    -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        ui.set_capture_mode(true);
        ui.invoke_begin_area_selection();
        settle_window(ui.window())?;
        dispatch_pointer_drag(ui.window(), crop_drag_start(), crop_drag_end());
        let bounds = || {
            (
                ui.get_selection_x(),
                ui.get_selection_y(),
                ui.get_selection_width(),
                ui.get_selection_height(),
            )
        };
        let original = bounds();
        let recognized = Rc::new(Cell::new(None));
        let capture = Rc::clone(&recognized);
        ui.on_copy_recognized_text(move |x, y, w, h| capture.set(Some((x, y, w, h))));
        let open = || -> Result<(), Box<dyn Error>> {
            settle_window(ui.window())?;
            click_control(&runtime, ui.window(), "capture-more")?;
            settle_window(ui.window())
        };
        open()?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(bounds(), original);
        assert_eq!(ui.get_active_tool(), 0);
        open()?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(ui.get_active_tool(), 4);
        open()?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(recognized.get(), Some(original));
        assert_eq!(bounds(), original);
        // A shortcut still reaches the editor after the popup closes.
        runtime.press_key(ui.window(), 'r')?;
        assert_eq!(ui.get_active_tool(), 1);
        Ok(())
    }

    #[test]
    fn workspace_history_uses_selection_and_hides_private_content_on_exit()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::create_main(&runtime, 3, "clipboard-list", (760, 520), 1, false)?;
        let action = Rc::new(Cell::new(None));
        let capture = Rc::clone(&action);
        ui.on_copy_clipboard_item(move |id| {
            capture.set(Some(("copy", id.parse::<usize>().unwrap())));
        });
        let capture = Rc::clone(&action);
        ui.on_edit_clipboard_item(move |id| {
            capture.set(Some(("edit", id.parse::<usize>().unwrap())));
        });
        ui.show()?;
        settle_window(ui.window())?;
        assert!(ui.get_clipboard_visible());
        runtime.shortcut(ui.window(), &[Key::Control], 'f')?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(action.take(), Some(("copy", 1)));
        runtime.press_key(ui.window(), Key::DownArrow)?;
        runtime.shortcut(ui.window(), &[Key::Control], 'e')?;
        assert_eq!(action.take(), Some(("edit", 2)));
        click_control(&runtime, ui.window(), "clipboard-clear-unpinned")?;
        settle_window(ui.window())?;
        assert!(ui.get_modal_visible());
        runtime.press_key(ui.window(), Key::Return)?;
        settle_window(ui.window())?;
        assert_eq!(action.take(), None);
        assert!(!ui.get_modal_visible());
        ui.set_clipboard_query("private".into());
        ui.invoke_prepare_for_hide();
        ui.hide()?;
        slint::platform::update_timers_and_animations();
        assert!(!ui.get_clipboard_visible());
        assert!(ui.get_clipboard_query().is_empty());
        assert_eq!(ui.get_clipboard_selection(), 0);
        assert_eq!(slint::Model::row_count(&ui.get_clipboard_items()), 0);
        assert!(ui.get_clipboard_history_enabled());
        ui.invoke_prepare_entrance();
        assert!(ui.get_clipboard_visible());
        Ok(())
    }

    #[test]
    fn passkey_enter_respects_focused_actions_and_blocked_requests() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::PasskeyPrompt::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        ui.set_show_choices(true);
        ui.set_choices(model(vec![super::PasskeyChoice::default(); 5]));
        runtime.use_preferred_size(ui.window(), 1.0)?;
        let action = Rc::new(Cell::new(None));
        let capture = Rc::clone(&action);
        ui.on_approve(move |_, _, index| capture.set(Some(("approve", index))));
        let capture = Rc::clone(&action);
        ui.on_use_firefox(move || capture.set(Some(("fallback", 0))));
        let capture = Rc::clone(&action);
        ui.on_cancel(move || capture.set(Some(("cancel", 0))));
        ui.invoke_focus_primary_control();
        settle_window(ui.window())?;
        for _ in 0..5 {
            runtime.press_key(ui.window(), Key::DownArrow)?;
        }
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(action.take(), Some(("approve", 4)));
        for expected in [("approve", 4), ("fallback", 0), ("cancel", 0)] {
            runtime.press_key(ui.window(), Key::Tab)?;
            runtime.press_key(ui.window(), Key::Return)?;
            assert_eq!(action.take(), Some(expected));
        }
        ui.set_blocking_message("Unavailable".into());
        ui.invoke_focus_primary_control();
        settle_window(ui.window())?;
        assert!(!ui.get_can_submit());
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(action.take(), None);
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(action.take(), Some(("cancel", 0)));
        Ok(())
    }

    #[test]
    fn main_transactions_lock_navigation_without_treating_indexing_as_modal()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (960, 640), 1.0)?;
        ui.set_active_page(0);
        ui.set_applications(model(sample_main_applications("")?));
        ui.set_busy(true);

        let launcher_requests = Rc::new(Cell::new(0_u32));
        let launches = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&launcher_requests);
        ui.on_open_launcher(move || callback.set(callback.get() + 1));
        let callback = Rc::clone(&launches);
        ui.on_launch_application(move |_| callback.set(callback.get() + 1));

        settle_window(ui.window())?;
        probe_disabled_control(&runtime, ui.window(), "workspace-menu")?;
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Return)?;
        probe_disabled_control(&runtime, ui.window(), "navigation-totp")?;
        probe_disabled_control(&runtime, ui.window(), "application-firefox.desktop")?;
        runtime.shortcut(ui.window(), &[Key::Control], '2')?;
        runtime.shortcut(ui.window(), &[Key::Control], 'f')?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(launcher_requests.get(), 0);
        assert_eq!(launches.get(), 0);
        assert_eq!(ui.get_active_page(), 0);

        ui.set_busy(false);
        ui.set_indexing(true);
        settle_window(ui.window())?;
        runtime.shortcut(ui.window(), &[Key::Control], 'f')?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(launches.get(), 1, "indexing must not freeze browsing");
        click_control(&runtime, ui.window(), "navigation-totp")?;
        choose_workspace_menu(&runtime, ui.window(), 0)?;
        assert_eq!(ui.get_active_page(), 1);
        assert_eq!(launcher_requests.get(), 1);
        Ok(())
    }

    #[test]
    fn totp_delete_stays_transactional_and_blocks_page_reentry() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (760, 520), 1.0)?;
        ui.set_active_page(1);
        ui.set_totp_accounts(model(sample_totp_items()));
        ui.set_busy(true);

        let copies = Rc::new(Cell::new(0_u32));
        let deletions = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&copies);
        ui.on_copy_totp(move |_| callback.set(callback.get() + 1));
        let callback = Rc::clone(&deletions);
        ui.on_delete_totp(move |_| callback.set(callback.get() + 1));

        settle_window(ui.window())?;
        runtime.shortcut(ui.window(), &[Key::Control], 'n')?;
        dispatch_pointer_click(ui.window(), LogicalPosition::new(660.0, 48.0));
        dispatch_pointer_click(ui.window(), LogicalPosition::new(220.0, 178.0));
        assert!(!ui.get_show_totp_form());
        assert_eq!(copies.get(), 0);

        ui.set_pending_delete_id("github".into());
        ui.set_pending_delete_title("GitHub".into());
        ui.set_show_delete_confirmation(true);
        settle_window(ui.window())?;
        dispatch_pointer_click(ui.window(), LogicalPosition::new(554.0, 316.0));
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(deletions.get(), 0);
        assert!(ui.get_show_delete_confirmation());

        ui.set_busy(false);
        ui.set_totp_delete_error(ui.global::<I18n>().invoke_totp_delete_failed());
        settle_window(ui.window())?;
        dispatch_pointer_click(ui.window(), LogicalPosition::new(554.0, 316.0));
        assert_eq!(deletions.get(), 1);
        assert!(ui.get_show_delete_confirmation());
        assert!(!ui.get_totp_delete_error().is_empty());

        ui.set_busy(true);
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert!(ui.get_show_delete_confirmation());
        ui.set_busy(false);
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert!(!ui.get_show_delete_confirmation());
        assert!(ui.get_totp_delete_error().is_empty());
        assert!(ui.get_pending_delete_id().is_empty());
        Ok(())
    }

    #[test]
    fn shell_settings_keep_path_drafts_separate_from_timeout_commits() -> Result<(), Box<dyn Error>>
    {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (760, 520), 1.0)?;
        ui.set_active_page(2);
        ui.set_settings_section(3);
        ui.set_shell_executable("/bin/bash".into());
        ui.set_shell_saved_executable("/bin/bash".into());
        ui.set_shell_timeout_seconds(30);

        let path_submissions = Rc::new(Cell::new(0_u32));
        let submitted_path = Rc::new(RefCell::new(String::new()));
        let timeout_submissions = Rc::new(Cell::new(0_u32));
        let submitted_timeout = Rc::new(Cell::new(0_i32));
        let count = Rc::clone(&path_submissions);
        let value = Rc::clone(&submitted_path);
        ui.on_save_shell_executable(move |path| {
            count.set(count.get() + 1);
            *value.borrow_mut() = path.to_string();
        });
        let count = Rc::clone(&timeout_submissions);
        let value = Rc::clone(&submitted_timeout);
        ui.on_set_shell_timeout(move |timeout| {
            count.set(count.get() + 1);
            value.set(timeout);
        });

        settle_window(ui.window())?;
        probe_disabled_control(&runtime, ui.window(), "shell-save")?;
        assert_eq!(path_submissions.get(), 0, "unchanged paths are not resaved");

        ui.set_shell_executable("/usr/bin/fish".into());
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "settings-shell-path")?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(path_submissions.get(), 1);
        assert_eq!(&*submitted_path.borrow(), "/usr/bin/fish");

        ui.set_shell_saved_executable("/usr/bin/fish".into());
        ui.set_shell_executable("/unfinished/shell".into());
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "shell-timeout-2")?;
        assert_eq!(timeout_submissions.get(), 1);
        assert_eq!(submitted_timeout.get(), 60);
        assert_eq!(path_submissions.get(), 1);
        assert_eq!(ui.get_shell_executable(), "/unfinished/shell");
        assert_eq!(ui.get_shell_saved_executable(), "/usr/bin/fish");
        Ok(())
    }

    #[test]
    fn totp_edit_form_submits_only_a_real_configuration_change() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (960, 640), 1.0)?;
        ui.set_active_page(1);
        ui.invoke_open_edit_totp_form(
            "github".into(),
            "work@example.com".into(),
            "GitHub".into(),
            0,
            6,
            30,
        );

        let saves = Rc::new(Cell::new(0_u32));
        let copy_after = Rc::new(Cell::new(false));
        let count = Rc::clone(&saves);
        let copied = Rc::clone(&copy_after);
        ui.on_save_totp(move |_, _, _, _, _, _, _, copy| {
            count.set(count.get() + 1);
            copied.set(copy);
        });

        settle_window(ui.window())?;
        assert!(!ui.get_totp_form_dirty());
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(saves.get(), 0);

        ui.set_totp_issuer("GitHub, Inc.".into());
        settle_window(ui.window())?;
        assert!(ui.get_totp_form_dirty());
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(saves.get(), 1);
        assert!(copy_after.get());

        ui.set_totp_form_error("Couldn't update the TOTP account".into());
        assert!(ui.get_show_totp_form());
        assert!(ui.get_totp_form_dirty());
        ui.set_totp_issuer("GitHub".into());
        assert!(!ui.get_totp_form_dirty());
        ui.set_totp_algorithm(1);
        assert!(ui.get_totp_form_dirty());
        ui.set_totp_algorithm(0);
        assert!(!ui.get_totp_form_dirty());
        ui.set_totp_secret("JBSWY3DPEHPK3PXP".into());
        assert!(ui.get_totp_form_dirty());

        ui.set_busy(true);
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(saves.get(), 1);
        ui.set_busy(false);
        ui.invoke_close_totp_form();
        assert!(!ui.get_totp_form_dirty());
        assert!(ui.get_totp_secret().is_empty());
        Ok(())
    }

    #[test]
    fn main_escape_unwinds_local_modes_before_dismissal() -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (760, 520), 1.0)?;
        ui.set_active_page(1);
        ui.set_totp_accounts(model(sample_totp_items()));
        ui.set_totp_arrange_mode(true);

        let dismissals = Rc::new(Cell::new(0_u32));
        let arrangement_changes = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&dismissals);
        ui.on_dismiss(move || callback.set(callback.get() + 1));
        let callback = Rc::clone(&arrangement_changes);
        ui.on_totp_arrange_mode_changed(move |_| callback.set(callback.get() + 1));

        settle_window(ui.window())?;

        runtime.shortcut(ui.window(), &[Key::Control], 'n')?;
        assert!(!ui.get_show_totp_form());

        runtime.press_key(ui.window(), Key::Escape)?;
        assert!(!ui.get_totp_arrange_mode());
        assert_eq!(arrangement_changes.get(), 1);
        assert_eq!(dismissals.get(), 0);

        runtime.shortcut(ui.window(), &[Key::Control], 'n')?;
        assert!(ui.get_show_totp_form());
        runtime.press_key(ui.window(), Key::Escape)?;
        assert!(!ui.get_show_totp_form());
        assert_eq!(dismissals.get(), 0);
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(dismissals.get(), 1);

        ui.set_active_page(2);
        settle_window(ui.window())?;
        click_control(&runtime, ui.window(), "settings-hotkey")?;

        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(
            dismissals.get(),
            1,
            "Escape must cancel shortcut recording first"
        );
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(dismissals.get(), 2);
        Ok(())
    }

    #[test]
    fn main_programmatic_modal_completion_restores_focus_and_clears_sensitive_state()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (760, 520), 1.0)?;

        let dismissals = Rc::new(Cell::new(0_u32));
        let bulk_deletions = Rc::new(Cell::new(0_u32));
        let passkey_closures = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&dismissals);
        ui.on_dismiss(move || callback.set(callback.get() + 1));
        let callback = Rc::clone(&bulk_deletions);
        ui.on_delete_selected_totp(move || callback.set(callback.get() + 1));
        let callback = Rc::clone(&passkey_closures);
        ui.on_close_passkey_manager(move || callback.set(callback.get() + 1));

        ui.set_show_application_details(true);
        ui.set_application_details_error("Couldn't save".into());
        ui.set_busy(true);
        assert!(ui.get_close_blocked());
        ui.set_busy(false);
        settle_window(ui.window())?;
        ui.invoke_close_application_details();
        assert!(!ui.get_show_application_details());
        assert!(ui.get_application_details_error().is_empty());
        assert_next_escape_dismisses_main(&runtime, &ui, &dismissals, 1)?;

        ui.set_totp_edit_id("github".into());
        ui.set_totp_name("work@example.com".into());
        ui.set_totp_issuer("GitHub".into());
        ui.set_totp_secret("JBSWY3DPEHPK3PXP".into());
        ui.set_totp_form_error("Invalid secret".into());
        ui.set_show_totp_form(true);
        settle_window(ui.window())?;
        ui.invoke_close_totp_form();
        assert!(!ui.get_show_totp_form());
        assert!(ui.get_totp_edit_id().is_empty());
        assert!(ui.get_totp_name().is_empty());
        assert!(ui.get_totp_issuer().is_empty());
        assert!(ui.get_totp_secret().is_empty());
        assert!(ui.get_totp_form_error().is_empty());
        assert_next_escape_dismisses_main(&runtime, &ui, &dismissals, 2)?;

        ui.set_totp_backup_password("correct horse battery staple".into());
        ui.set_totp_backup_confirmation("correct horse battery staple".into());
        ui.set_totp_backup_password_visible(true);
        ui.set_totp_backup_preview("GitHub · work@example.com".into());
        ui.set_show_totp_backup(true);
        settle_window(ui.window())?;
        ui.invoke_close_totp_backup();
        assert!(!ui.get_show_totp_backup());
        assert!(ui.get_totp_backup_password().is_empty());
        assert!(ui.get_totp_backup_confirmation().is_empty());
        assert!(!ui.get_totp_backup_password_visible());
        assert!(ui.get_totp_backup_preview().is_empty());
        assert_next_escape_dismisses_main(&runtime, &ui, &dismissals, 3)?;

        ui.set_config_import_error("Import failed".into());
        ui.set_config_import_favorites(7);
        ui.set_config_import_local_paths(3);
        ui.set_show_config_import(true);
        settle_window(ui.window())?;
        ui.invoke_close_config_import();
        assert!(!ui.get_show_config_import());
        assert!(ui.get_config_import_error().is_empty());
        assert_eq!(ui.get_config_import_favorites(), 0);
        assert_eq!(ui.get_config_import_local_paths(), 0);
        assert_next_escape_dismisses_main(&runtime, &ui, &dismissals, 4)?;

        ui.set_passkey_manager_password("vault password".into());
        ui.set_passkey_manager_password_confirmation("vault password".into());
        ui.set_passkey_manager_password_visible(true);
        ui.set_show_passkey_manager(true);
        settle_window(ui.window())?;
        ui.invoke_dismiss_passkey_manager();
        assert!(!ui.get_show_passkey_manager());
        assert!(ui.get_passkey_manager_password().is_empty());
        assert!(ui.get_passkey_manager_password_confirmation().is_empty());
        assert!(!ui.get_passkey_manager_password_visible());
        assert_eq!(passkey_closures.get(), 1);
        assert_next_escape_dismisses_main(&runtime, &ui, &dismissals, 5)?;

        ui.set_active_page(1);
        ui.set_totp_accounts(model(sample_totp_items()));
        ui.set_totp_arrange_mode(true);
        ui.set_totp_selected_count(2);
        ui.set_busy(true);
        ui.set_show_bulk_totp_delete(true);
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(bulk_deletions.get(), 0);

        ui.set_busy(false);
        settle_window(ui.window())?;
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(bulk_deletions.get(), 1);
        ui.set_totp_arrange_mode(false);
        ui.invoke_close_bulk_totp_delete();
        assert!(!ui.get_show_bulk_totp_delete());
        assert_next_escape_dismisses_main(&runtime, &ui, &dismissals, 6)?;
        Ok(())
    }

    #[test]
    fn main_prepare_for_hide_closes_every_transient_surface() -> Result<(), Box<dyn Error>> {
        let _runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        let passkey_closures = Rc::new(Cell::new(0_u32));
        let backup_cancellations = Rc::new(Cell::new(0_u32));
        let config_cancellations = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&passkey_closures);
        ui.on_close_passkey_manager(move || callback.set(callback.get() + 1));
        let callback = Rc::clone(&backup_cancellations);
        ui.on_cancel_totp_backup(move || callback.set(callback.get() + 1));
        let callback = Rc::clone(&config_cancellations);
        ui.on_cancel_configuration_import(move || callback.set(callback.get() + 1));

        ui.set_show_passkey_manager(true);
        ui.set_passkey_manager_password("vault password".into());
        ui.set_show_totp_backup(true);
        ui.set_totp_backup_password("backup password".into());
        ui.set_show_config_import(true);
        ui.set_config_import_favorites(4);
        ui.set_show_totp_form(true);
        ui.set_totp_secret("JBSWY3DPEHPK3PXP".into());
        ui.set_show_delete_confirmation(true);
        ui.set_pending_delete_id("github".into());
        ui.set_show_bulk_totp_delete(true);
        ui.set_bulk_totp_delete_error("Delete failed".into());
        ui.set_show_application_details(true);
        ui.set_application_details_error("Save failed".into());
        ui.set_show_shortcuts(true);
        ui.set_totp_arrange_mode(true);

        ui.invoke_prepare_for_hide();

        assert!(!ui.get_show_passkey_manager());
        assert!(ui.get_passkey_manager_password().is_empty());
        assert!(!ui.get_show_totp_backup());
        assert!(ui.get_totp_backup_password().is_empty());
        assert!(!ui.get_show_config_import());
        assert_eq!(ui.get_config_import_favorites(), 0);
        assert!(!ui.get_show_totp_form());
        assert!(ui.get_totp_secret().is_empty());
        assert!(!ui.get_show_delete_confirmation());
        assert!(ui.get_pending_delete_id().is_empty());
        assert!(!ui.get_show_bulk_totp_delete());
        assert!(ui.get_bulk_totp_delete_error().is_empty());
        assert!(!ui.get_show_application_details());
        assert!(ui.get_application_details_error().is_empty());
        assert!(!ui.get_show_shortcuts());
        assert!(!ui.get_totp_arrange_mode());
        assert_eq!(passkey_closures.get(), 1);
        assert_eq!(backup_cancellations.get(), 1);
        assert_eq!(config_cancellations.get(), 1);
        Ok(())
    }

    #[test]
    fn compact_main_modals_keep_content_and_primary_actions_reachable() -> Result<(), Box<dyn Error>>
    {
        let runtime = crate::preview_runtime()?;
        let ui = MainWindow::new()?;
        ui.global::<OksydTheme>().set_reduce_motion(true);
        runtime.set_size(ui.window(), (760, 520), 1.0)?;

        ui.set_active_page(1);
        ui.set_totp_issuer("GitHub".into());
        ui.set_totp_name("work@example.com".into());
        ui.set_show_totp_form(true);
        settle_window(ui.window())?;

        click_control(&runtime, ui.window(), "totp-cancel")?;
        assert!(!ui.get_show_totp_form());

        ui.set_active_page(0);
        ui.set_selected_application(ApplicationItem {
            id: "firefox.desktop".into(),
            title: "Firefox".into(),
            glyph: "F".into(),
            source: "System".into(),
            source_path: "/usr/share/applications/firefox.desktop".into(),
            icon_status: "Application icon resolved".into(),
            ..Default::default()
        });
        ui.set_application_actions(model(vec![
            ApplicationActionItem {
                id: "new-window".into(),
                label: "Open a new window".into(),
                visible: true,
                preferred: true,
            },
            ApplicationActionItem {
                id: "private-window".into(),
                label: "Open a private window".into(),
                visible: true,
                preferred: false,
            },
            ApplicationActionItem {
                id: "profile-manager".into(),
                label: "Profile manager".into(),
                visible: false,
                preferred: false,
            },
        ]));
        ui.set_show_application_details(true);
        ui.set_application_alias("Browser".into());
        let saves = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&saves);
        ui.on_save_application_preference(move |_, _, _, _| {
            callback.set(callback.get() + 1);
        });
        settle_window(ui.window())?;

        // The action list yields height to a scroll viewport, keeping Save in
        // view even with three desktop actions.
        click_control(&runtime, ui.window(), "application-save")?;
        assert_eq!(saves.get(), 1);

        ui.set_show_application_details(false);
        ui.set_active_page(4);
        ui.set_passkey_vault_created(true);
        ui.set_passkey_manager_unlocked(true);
        ui.set_passkey_manager_mode(1);
        ui.set_passkey_credentials(model(vec![PasskeyItem {
            id: "github-work".into(),
            title: "work@example.com".into(),
            subtitle: "github.com".into(),
            activity: "Used today".into(),
            created: "Created 38 days ago".into(),
        }]));
        ui.set_show_passkey_manager(true);
        settle_window(ui.window())?;

        click_control(&runtime, ui.window(), "vault-lock")?;
        assert!(!ui.get_show_passkey_manager());
        Ok(())
    }

    #[test]
    fn scenario_ids_are_unique_and_lookup_round_trips() {
        let mut ids = HashSet::with_capacity(SCENARIOS.len());
        for scenario in SCENARIOS {
            assert!(
                ids.insert(scenario.id()),
                "duplicate preview scenario ID: {}",
                scenario.id()
            );
            assert_eq!(find_scenario(scenario.id()), Some(scenario));
        }
    }

    #[test]
    fn missing_preview_icon_fixture_is_an_error() {
        assert!(preview_icon("missing-preview-fixture.svg").is_err());
    }

    #[test]
    fn dragging_blocks_tool_switch_and_all_export_shortcuts() -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        ui.set_active_tool(ScreenshotTool::Arrow.code());

        let copies = Rc::new(Cell::new(0_u32));
        let saves = Rc::new(Cell::new(0_u32));
        let callback_copies = Rc::clone(&copies);
        ui.on_copy_selection(move |_, _, _, _| {
            callback_copies.set(callback_copies.get() + 1);
        });
        let callback_saves = Rc::clone(&saves);
        ui.on_save_selection(move |_, _, _, _| {
            callback_saves.set(callback_saves.get() + 1);
        });

        begin_pointer_drag(ui.window(), annotation_drag_start(), annotation_drag_end());
        runtime.press_key(ui.window(), 'r')?;
        runtime.press_key(ui.window(), Key::Return)?;
        runtime.shortcut(ui.window(), &[Key::Control], 'c')?;
        runtime.shortcut(ui.window(), &[Key::Control], 's')?;
        runtime.shortcut(ui.window(), &[Key::Control], '+')?;

        assert_eq!(
            ui.get_active_tool(),
            ScreenshotTool::Arrow.code(),
            "a shortcut must not reinterpret an in-flight arrow gesture"
        );
        assert_eq!(copies.get(), 0, "copy must wait for the gesture to finish");
        assert_eq!(saves.get(), 0, "save must wait for the gesture to finish");
        assert!(
            (ui.get_canvas_zoom() - 1.0).abs() < f32::EPSILON,
            "zoom must remain stable while normalized drag coordinates are active"
        );
        Ok(())
    }

    #[test]
    fn control_shift_z_dispatches_redo_without_undo() -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        ui.set_can_undo(true);
        ui.set_can_redo(true);

        let undos = Rc::new(Cell::new(0_u32));
        let redos = Rc::new(Cell::new(0_u32));
        let callback_undos = Rc::clone(&undos);
        ui.on_undo(move || callback_undos.set(callback_undos.get() + 1));
        let callback_redos = Rc::clone(&redos);
        ui.on_redo(move || callback_redos.set(callback_redos.get() + 1));

        runtime.shortcut(ui.window(), &[Key::Control, Key::Shift], 'z')?;
        assert_eq!(undos.get(), 0);
        assert_eq!(redos.get(), 1);

        runtime.shortcut(ui.window(), &[Key::Control], 'z')?;
        assert_eq!(undos.get(), 1);
        assert_eq!(redos.get(), 1);
        Ok(())
    }

    #[test]
    fn escape_only_cancels_busy_operations_that_preserve_editor_state() -> Result<(), Box<dyn Error>>
    {
        let (runtime, ui) = screenshot_editor()?;
        let operation_cancellations = Rc::new(Cell::new(0_u32));
        let editor_discards = Rc::new(Cell::new(0_u32));
        let callback_cancellations = Rc::clone(&operation_cancellations);
        ui.on_cancel_busy_operation(move || {
            callback_cancellations.set(callback_cancellations.get() + 1);
        });
        let callback_discards = Rc::clone(&editor_discards);
        ui.on_cancel(move || callback_discards.set(callback_discards.get() + 1));

        ui.set_busy(true);
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(operation_cancellations.get(), 0);
        assert_eq!(editor_discards.get(), 0);

        ui.set_busy_cancelable(true);
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(operation_cancellations.get(), 1);
        assert_eq!(editor_discards.get(), 0);

        ui.invoke_finish_busy_cancellation();
        assert!(!ui.get_busy());
        assert!(!ui.get_busy_cancelable());
        assert!(!ui.get_status_visible());
        Ok(())
    }

    #[test]
    fn screenshot_error_feedback_is_dismissible_without_discarding_the_editor()
    -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        let editor_discards = Rc::new(Cell::new(0_u32));
        let callback = Rc::clone(&editor_discards);
        ui.on_cancel(move || callback.set(callback.get() + 1));
        let selection = (
            ui.get_selection_x(),
            ui.get_selection_y(),
            ui.get_selection_width(),
            ui.get_selection_height(),
        );

        ui.invoke_present_status("The screenshot could not be saved".into(), true);
        assert!(ui.get_status_visible());
        runtime.press_key(ui.window(), Key::Escape)?;
        assert!(!ui.get_status_visible());
        assert!(!ui.get_status_error());
        assert!(ui.get_status_text().is_empty());
        assert_eq!(editor_discards.get(), 0);
        assert_eq!(
            selection,
            (
                ui.get_selection_x(),
                ui.get_selection_y(),
                ui.get_selection_width(),
                ui.get_selection_height(),
            ),
            "dismissing feedback must not mutate the crop"
        );

        ui.invoke_present_status("".into(), false);
        assert!(
            !ui.get_status_visible(),
            "an empty message must not create a toast"
        );
        assert!(!ui.get_status_error());

        ui.invoke_present_status("The screenshot could not be saved".into(), true);
        settle_window(ui.window())?;
        dispatch_pointer_click(ui.window(), LogicalPosition::new(426.0, 102.0));
        assert!(!ui.get_status_visible());
        assert_eq!(editor_discards.get(), 0);
        Ok(())
    }

    #[test]
    fn brush_gesture_uses_the_semantic_stroke_callbacks() -> Result<(), Box<dyn Error>> {
        let (_runtime, ui) = screenshot_editor()?;
        ui.set_active_tool(ScreenshotTool::Brush.code());
        ui.set_annotation_color(2);
        ui.set_annotation_weight(1);

        let begins = Rc::new(Cell::new(0_u32));
        let extensions = Rc::new(Cell::new(0_u32));
        let commits = Rc::new(Cell::new(0_u32));
        let callback_begins = Rc::clone(&begins);
        ui.on_begin_brush(move |color, weight, _, _, width, height| {
            assert_eq!(color, 2);
            assert_eq!(weight, 1);
            assert!(width > 100.0);
            assert!(height > 100.0);
            callback_begins.set(callback_begins.get() + 1);
            true
        });
        let callback_extensions = Rc::clone(&extensions);
        ui.on_extend_brush(move |_, _, _, _| {
            callback_extensions.set(callback_extensions.get() + 1);
        });
        let callback_commits = Rc::clone(&commits);
        ui.on_commit_brush(move || callback_commits.set(callback_commits.get() + 1));

        dispatch_pointer_drag(ui.window(), annotation_drag_start(), annotation_drag_end());
        assert_eq!(begins.get(), 1);
        assert!(extensions.get() >= 2);
        assert_eq!(commits.get(), 1);
        Ok(())
    }

    #[test]
    fn rejected_brush_start_never_enters_a_partial_gesture() -> Result<(), Box<dyn Error>> {
        let (_runtime, ui) = screenshot_editor()?;
        ui.set_active_tool(ScreenshotTool::Brush.code());

        let begins = Rc::new(Cell::new(0_u32));
        let extensions = Rc::new(Cell::new(0_u32));
        let commits = Rc::new(Cell::new(0_u32));
        let callback_begins = Rc::clone(&begins);
        ui.on_begin_brush(move |_, _, _, _, _, _| {
            callback_begins.set(callback_begins.get() + 1);
            false
        });
        let callback_extensions = Rc::clone(&extensions);
        ui.on_extend_brush(move |_, _, _, _| {
            callback_extensions.set(callback_extensions.get() + 1);
        });
        let callback_commits = Rc::clone(&commits);
        ui.on_commit_brush(move || callback_commits.set(callback_commits.get() + 1));

        dispatch_pointer_drag(ui.window(), annotation_drag_start(), annotation_drag_end());
        assert_eq!(begins.get(), 1);
        assert_eq!(extensions.get(), 0);
        assert_eq!(commits.get(), 0);
        Ok(())
    }

    #[test]
    fn committed_brush_keeps_the_brush_ready_for_the_next_stroke() -> Result<(), Box<dyn Error>> {
        let (_runtime, ui) = screenshot_editor()?;
        ui.set_active_tool(ScreenshotTool::Brush.code());

        ui.invoke_finish_annotation_commit(oksyd::ui::AnnotationSelection::default(), false);

        assert_eq!(ui.get_active_tool(), ScreenshotTool::Brush.code());
        Ok(())
    }

    #[test]
    fn prepared_annotation_layer_resumes_the_held_drag() -> Result<(), Box<dyn Error>> {
        let (_runtime, ui) = screenshot_editor()?;
        ui.set_active_tool(ScreenshotTool::Select.code());
        ui.set_selected_annotation_index(3);
        ui.set_selected_annotation_x(0.2);
        ui.set_selected_annotation_y(0.2);
        ui.set_selected_annotation_width(0.5);
        ui.set_selected_annotation_height(0.5);
        ui.set_selected_annotation_resizable(false);
        ui.set_selected_annotation_drag_ready(false);

        let preparations = Rc::new(Cell::new(0_u32));
        let callback_preparations = Rc::clone(&preparations);
        ui.on_prepare_annotation_drag(move |index| {
            assert_eq!(index, 3);
            callback_preparations.set(callback_preparations.get() + 1);
        });
        let transforms = Rc::new(Cell::new(0_u32));
        let callback_transforms = Rc::clone(&transforms);
        ui.on_transform_annotation(move |index, _, _, _, _| {
            assert_eq!(index, 3);
            callback_transforms.set(callback_transforms.get() + 1);
        });

        let start = annotation_drag_start();
        let end = annotation_drag_end();
        begin_pointer_drag(ui.window(), start, end);
        assert_eq!(preparations.get(), 1);
        assert_eq!(transforms.get(), 0);

        ui.invoke_apply_annotation_drag_preview(oksyd::ui::AnnotationSelection {
            index: 3,
            drag_ready: true,
            ..Default::default()
        });
        ui.window().dispatch_event(WindowEvent::PointerReleased {
            position: end,
            button: slint::platform::PointerEventButton::Left,
        });
        assert_eq!(transforms.get(), 1);
        Ok(())
    }

    #[test]
    fn escape_unwinds_editor_states_before_cancelling_the_session() -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        let cancellations = Rc::new(Cell::new(0_u32));
        let callback_cancellations = Rc::clone(&cancellations);
        ui.on_cancel(move || callback_cancellations.set(callback_cancellations.get() + 1));

        ui.set_active_tool(ScreenshotTool::Arrow.code());
        begin_pointer_drag(ui.window(), annotation_drag_start(), annotation_drag_end());
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(ui.get_active_tool(), ScreenshotTool::Arrow.code());
        assert_eq!(cancellations.get(), 0);

        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(ui.get_active_tool(), ScreenshotTool::Select.code());
        assert_eq!(cancellations.get(), 0);

        ui.set_selected_annotation_index(3);
        ui.set_selected_annotation_x(0.3);
        ui.set_selected_annotation_y(0.25);
        ui.set_selected_annotation_width(0.2);
        ui.set_selected_annotation_height(0.16);
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(ui.get_selected_annotation_index(), -1);
        assert_eq!(cancellations.get(), 0);

        ui.set_active_tool(ScreenshotTool::Text.code());
        dispatch_pointer_drag(ui.window(), annotation_drag_start(), annotation_drag_end());
        ui.set_annotation_text("Datenschutzbereich".into());
        runtime.press_key(ui.window(), Key::Escape)?;
        assert!(ui.get_annotation_text().is_empty());
        assert_eq!(ui.get_active_tool(), ScreenshotTool::Text.code());
        assert_eq!(cancellations.get(), 0);

        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(ui.get_active_tool(), ScreenshotTool::Select.code());
        assert_eq!(cancellations.get(), 0);

        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(cancellations.get(), 1);
        Ok(())
    }

    #[test]
    fn crop_shortcut_and_escape_restart_area_selection() -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        let commits = Rc::new(Cell::new(0_u32));
        let callback_commits = Rc::clone(&commits);
        ui.on_commit_selection(move |_, _, _, _| {
            callback_commits.set(callback_commits.get() + 1);
        });

        runtime.press_key(ui.window(), 'c')?;
        assert_eq!(ui.get_active_tool(), ScreenshotTool::Crop.code());
        assert_area_selection_is_empty(&ui);

        dispatch_pointer_drag(ui.window(), crop_drag_start(), crop_drag_end());
        assert_eq!(commits.get(), 1);
        assert!(ui.get_selection_width() > 0.1);
        assert!(ui.get_selection_height() > 0.1);

        runtime.press_key(ui.window(), 'c')?;
        assert_area_selection_is_empty(&ui);

        dispatch_pointer_drag(ui.window(), crop_drag_start(), crop_drag_end());
        assert_eq!(commits.get(), 2);
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_area_selection_is_empty(&ui);
        Ok(())
    }

    #[test]
    fn capture_releases_at_the_final_pointer_and_double_click_copies_once()
    -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        ui.set_capture_mode(true);
        ui.invoke_begin_area_selection();
        settle_window(ui.window())?;
        let copies = Rc::new(Cell::new(0_u32));
        let called = copies.clone();
        ui.on_copy_selection(move |_, _, _, _| called.set(called.get() + 1));
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(copies.get(), 0);
        let end = LogicalPosition::new(910., 550.);
        begin_pointer_drag(ui.window(), crop_drag_start(), crop_drag_end());
        ui.window().dispatch_event(WindowEvent::PointerReleased {
            position: end,
            button: slint::platform::PointerEventButton::Left,
        });
        assert!((ui.get_selection_x() - 600. / 1280.).abs() < 0.001);
        assert!((ui.get_selection_width() - 310. / 1280.).abs() < 0.001);
        assert!((ui.get_selection_height() - 220. / 800.).abs() < 0.001);
        settle_window(ui.window())?;
        let point = LogicalPosition::new(750., 420.);
        dispatch_pointer_click(ui.window(), point);
        assert_eq!(copies.get(), 0);
        dispatch_pointer_click(ui.window(), point);
        assert_eq!(copies.get(), 1);
        Ok(())
    }

    #[test]
    fn capture_double_press_then_drag_moves_instead_of_copying() -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        ui.set_capture_mode(true);
        ui.invoke_begin_area_selection();
        let copies = Rc::new(Cell::new(0_u32));
        let called = copies.clone();
        ui.on_copy_selection(move |_, _, _, _| called.set(called.get() + 1));
        settle_window(ui.window())?;
        dispatch_pointer_drag(ui.window(), crop_drag_start(), crop_drag_end());
        let start = LogicalPosition::new(730., 415.);
        dispatch_pointer_click(ui.window(), start);
        dispatch_pointer_drag(ui.window(), start, LogicalPosition::new(770., 460.));
        assert_eq!(copies.get(), 0);
        assert!((ui.get_selection_x() - 640. / 1280.).abs() < 0.001);
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(copies.get(), 1);
        Ok(())
    }

    #[test]
    fn capture_right_click_unwinds_tool_area_and_session_in_order() -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        ui.set_capture_mode(true);
        ui.invoke_begin_area_selection();
        settle_window(ui.window())?;
        let cancellations = Rc::new(Cell::new(0_u32));
        let called = cancellations.clone();
        ui.on_cancel(move || called.set(called.get() + 1));
        let right_click = || {
            let position = LogicalPosition::new(740., 415.);
            let button = slint::platform::PointerEventButton::Right;
            ui.window()
                .dispatch_event(WindowEvent::PointerPressed { position, button });
            ui.window()
                .dispatch_event(WindowEvent::PointerReleased { position, button });
        };
        dispatch_pointer_drag(ui.window(), crop_drag_start(), crop_drag_end());
        runtime.press_key(ui.window(), 'a')?;
        assert_eq!(ui.get_active_tool(), ScreenshotTool::Arrow.code());
        right_click();
        assert_eq!(ui.get_active_tool(), ScreenshotTool::Crop.code());
        assert!(ui.get_selection_width() > 0.);
        right_click();
        assert_area_selection_is_empty(&ui);
        assert_eq!(cancellations.get(), 0);
        right_click();
        assert_eq!(cancellations.get(), 1);
        Ok(())
    }

    #[test]
    fn capture_strip_follows_the_selection_and_does_not_leak_clicks() -> Result<(), Box<dyn Error>>
    {
        let (_runtime, ui) = screenshot_editor()?;
        ui.set_capture_mode(true);
        ui.invoke_begin_area_selection();
        let copies = Rc::new(Cell::new(0_u32));
        let called = copies.clone();
        ui.on_copy_selection(move |_, _, _, _| called.set(called.get() + 1));
        settle_window(ui.window())?;
        dispatch_pointer_drag(ui.window(), crop_drag_start(), crop_drag_end());
        settle_window(ui.window())?;
        let initial = ui.get_selection_width();
        // Right-aligned, 456 px strip, 10 px below the crop. A drag in its
        // leading padding must not start a new selection on the canvas.
        dispatch_pointer_drag(
            ui.window(),
            LogicalPosition::new(396., 530.),
            LogicalPosition::new(418., 558.),
        );
        assert!((initial - ui.get_selection_width()).abs() < f32::EPSILON);
        dispatch_pointer_click(ui.window(), LogicalPosition::new(830., 530.));
        assert_eq!(copies.get(), 1);
        // With no room below, the same affordance must move above the crop.
        ui.invoke_begin_area_selection();
        dispatch_pointer_drag(
            ui.window(),
            LogicalPosition::new(500., 600.),
            LogicalPosition::new(900., 797.),
        );
        settle_window(ui.window())?;
        dispatch_pointer_click(ui.window(), LogicalPosition::new(880., 570.));
        assert_eq!(copies.get(), 2);
        Ok(())
    }

    #[test]
    fn capture_text_click_edits_in_place_and_enter_commits_only_the_label()
    -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        super::apply_capture_preview(&ui, super::CapturePreview::Ready)?;
        let edits = Rc::new(Cell::new(0_u32));
        let calls = Rc::clone(&edits);
        ui.on_copy_selection(|_, _, _, _| panic!("editing must not copy the screenshot"));
        ui.on_apply_tool(move |tool, _, _, text, x, y, right, bottom| {
            assert_eq!(tool, ScreenshotTool::Text.code());
            assert_eq!(text, "Title");
            assert!(x >= 600. / 1280. && y >= 330. / 800.);
            assert!(right <= 850. / 1280. + f32::EPSILON && bottom <= 500. / 800. + f32::EPSILON);
            assert!(right > x && bottom > y);
            calls.set(calls.get() + 1);
        });
        runtime.press_key(ui.window(), 't')?;
        let point = LogicalPosition::new(844., 492.);
        dispatch_pointer_click(ui.window(), point);
        runtime.type_text(ui.window(), "Title")?;
        assert_eq!(ui.get_annotation_text(), "Title");
        runtime.press_key(ui.window(), Key::Return)?;
        assert_eq!(edits.get(), 1);
        assert_eq!(ui.get_active_tool(), ScreenshotTool::Text.code());
        dispatch_pointer_click(ui.window(), point);
        runtime.type_text(ui.window(), "Discard")?;
        runtime.press_key(ui.window(), Key::Escape)?;
        assert_eq!(ui.get_annotation_text(), "");
        assert_eq!(edits.get(), 1);
        Ok(())
    }

    #[test]
    fn capture_grabbing_near_an_edge_preserves_the_offset() -> Result<(), Box<dyn Error>> {
        let (_runtime, ui) = screenshot_editor()?;
        super::apply_capture_preview(&ui, super::CapturePreview::Ready)?;
        let near_left = LogicalPosition::new(606., 416.);
        dispatch_pointer_click(ui.window(), near_left);
        assert!((ui.get_selection_x() - 600. / 1280.).abs() < f32::EPSILON);
        dispatch_pointer_drag(ui.window(), near_left, LogicalPosition::new(616., 416.));
        assert!((ui.get_selection_x() - 610. / 1280.).abs() < f32::EPSILON);
        assert!((ui.get_selection_width() - 240. / 1280.).abs() < f32::EPSILON);
        Ok(())
    }

    #[test]
    fn capture_space_temporarily_exposes_pixels_behind_the_strip() -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        super::apply_capture_preview(&ui, super::CapturePreview::Full)?;
        let copies = Rc::new(Cell::new(0_u32));
        let called = Rc::clone(&copies);
        ui.on_copy_selection(move |_, _, _, _| called.set(called.get() + 1));
        settle_window(ui.window())?;
        let point = LogicalPosition::new(1251., 764.);
        runtime.key_down(ui.window(), ' ')?;
        dispatch_pointer_click(ui.window(), point);
        assert_eq!(copies.get(), 0);
        runtime.key_up(ui.window(), ' ')?;
        dispatch_pointer_click(ui.window(), point);
        assert_eq!(copies.get(), 1);
        Ok(())
    }

    #[test]
    fn capture_tiny_annotation_has_a_movable_center() -> Result<(), Box<dyn Error>> {
        let (_runtime, ui) = screenshot_editor()?;
        super::apply_capture_preview(&ui, super::CapturePreview::Ready)?;
        ui.set_active_tool(ScreenshotTool::Select.code());
        ui.set_selected_annotation_index(1);
        ui.set_selected_annotation_x(680. / 1280.);
        ui.set_selected_annotation_y(390. / 800.);
        ui.set_selected_annotation_width(12. / 1280.);
        ui.set_selected_annotation_height(10. / 800.);
        ui.set_selected_annotation_resizable(true);
        ui.set_selected_annotation_drag_ready(true);
        let transforms = Rc::new(Cell::new(0_u32));
        let calls = Rc::clone(&transforms);
        ui.on_transform_annotation(move |index, x, y, width, height| {
            assert_eq!(index, 1);
            assert!((x - 700. / 1280.).abs() < 0.000_001);
            assert!((y - 410. / 800.).abs() < 0.000_001);
            assert!((width - 12. / 1280.).abs() < 0.000_001);
            assert!((height - 10. / 800.).abs() < 0.000_001);
            calls.set(calls.get() + 1);
        });
        dispatch_pointer_drag(
            ui.window(),
            LogicalPosition::new(686., 395.),
            LogicalPosition::new(706., 415.),
        );
        assert_eq!(transforms.get(), 1);
        Ok(())
    }

    #[track_caller]
    fn assert_same_pixels(expected: &RenderedFrame, actual: &RenderedFrame, context: &str) {
        use slint_snapshot::comparison::{ComparisonPolicy, Difference, compare};

        let comparison = compare(expected.into(), actual.into(), ComparisonPolicy::Exact);
        if let Some(Difference::Pixels(stats)) = comparison.difference() {
            panic!(
                "{context} changed {} pixels in {:?}",
                stats.different_pixels(),
                stats.difference_bounds().unwrap()
            );
        }
        assert!(comparison.is_match(), "{context} {comparison:?}");
    }

    #[test]
    fn capture_keeps_desktop_text_pixel_exact_before_and_after_selection()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::empty_screenshot_editor()?;
        let workspace = super::create_main(&runtime, 0, "", EDITOR_SIZE, 1, false)?;
        // Desktop captures include the compositor background, never transparent
        // window corners. Use an opaque source and compare every RGBA byte.
        workspace.window().set_maximized(true);
        for (size, scale) in [
            (EDITOR_SIZE, 1.0),
            ((1600, 1000), 1.25),
            ((1366, 768), 1.5),
            (EDITOR_SIZE, 2.0),
            ((1920, 1080), 2.0),
        ] {
            runtime.set_size(workspace.window(), size, scale)?;
            let source = runtime.render(workspace.window())?;
            runtime.set_size(ui.window(), size, scale)?;
            super::load_capture_frame(&ui, &source, super::CaptureTarget::Area)?;
            ui.window().dispatch_event(WindowEvent::PointerExited);
            super::apply_capture_preview(&ui, super::CapturePreview::Awaiting)?;
            let frozen = runtime.render(ui.window())?;
            assert_same_pixels(
                &source,
                &frozen,
                &format!("frozen desktop {size:?} × {scale}"),
            );
            drop(frozen);

            // Compare the text inside the clipped selection, clear of the
            // outline, handles and toolbar, in physical pixel coordinates.
            dispatch_pointer_drag(
                ui.window(),
                LogicalPosition::new(205., 154.),
                LogicalPosition::new(1257., 435.),
            );
            let selected = runtime.render(ui.window())?;
            assert!(
                selected.rgba8() != source.rgba8(),
                "selection was not painted"
            );
            let start = LogicalPosition::new(220., 165.).to_physical(scale);
            let end = LogicalPosition::new(1200., 420.).to_physical(scale);
            let region = PixelRect::new(
                start.x.try_into()?,
                start.y.try_into()?,
                (end.x - start.x).try_into()?,
                (end.y - start.y).try_into()?,
            );
            assert_same_pixels(
                &source.crop(region)?,
                &selected.crop(region)?,
                &format!("selection {size:?} × {scale}"),
            );
        }
        Ok(())
    }

    #[test]
    fn capture_small_window_does_not_stretch_its_text_to_fill_the_screen()
    -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        let ui = super::empty_screenshot_editor()?;
        let window = super::create_main(&runtime, 0, "", (760, 520), 1, false)?;
        window.window().set_maximized(true);
        for scale in [1.0, 1.25, 2.0] {
            runtime.set_size(window.window(), (760, 520), scale)?;
            let source = runtime.render(window.window())?;
            runtime.set_size(ui.window(), EDITOR_SIZE, scale)?;
            super::load_capture_frame(&ui, &source, super::CaptureTarget::Window)?;
            let displayed = runtime.render(ui.window())?;
            let region = PixelRect::new(
                (displayed.width() - source.width()) / 2,
                (displayed.height() - source.height()) / 2,
                source.width(),
                source.height(),
            );
            assert_same_pixels(
                &source,
                &displayed.crop(region)?,
                &format!("window at scale {scale}"),
            );
        }
        Ok(())
    }

    #[test]
    fn capture_hidpi_coordinates_and_actions_use_different_units() -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        ui.set_capture_mode(true);
        ui.set_source_width(3840);
        ui.set_source_height(2400);
        ui.invoke_begin_area_selection();
        runtime.set_size(ui.window(), (640, 400), 2.)?;
        let sample = Rc::new(Cell::new((0, 0)));
        let sampled = Rc::clone(&sample);
        ui.on_sample_loupe(move |x, y| {
            sampled.set((x, y));
            slint::Image::from_rgba8(slint::SharedPixelBuffer::new(17, 11))
        });
        settle_window(ui.window())?;
        ui.window().dispatch_event(WindowEvent::PointerMoved {
            position: LogicalPosition::new(320., 200.),
        });
        settle_window(ui.window())?;
        assert_eq!(sample.get(), (1920, 1200));
        let copies = Rc::new(Cell::new(0_u32));
        let calls = Rc::clone(&copies);
        ui.on_copy_selection(move |_, _, _, _| calls.set(calls.get() + 1));
        ui.invoke_reset_selection();
        settle_window(ui.window())?;
        dispatch_pointer_click(ui.window(), LogicalPosition::new(612., 365.));
        assert_eq!(copies.get(), 1);
        Ok(())
    }

    #[test]
    fn capture_mask_dims_each_exterior_pixel_once_and_never_dims_the_selection()
    -> Result<(), Box<dyn Error>> {
        let (runtime, ui) = screenshot_editor()?;
        let mut white = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::new(1280, 800);
        white.make_mut_bytes().fill(255);
        ui.set_screenshot_image(slint::Image::from_rgba8(white));
        ui.set_source_width(1280);
        ui.set_source_height(800);
        super::apply_capture_preview(&ui, super::CapturePreview::Awaiting)?;
        let pixel = |frame: &slint_snapshot::RenderedFrame, x: usize, y: usize| {
            let offset = (y * 1280 + x) * 4;
            frame.rgba8()[offset]
        };
        let unselected = runtime.render(ui.window())?;
        assert_eq!(pixel(&unselected, 470, 270), 255);
        assert_eq!(pixel(&unselected, 720, 415), 255);
        begin_pointer_drag(ui.window(), crop_drag_start(), crop_drag_end());
        let dragging = runtime.render(ui.window())?;
        ui.window().dispatch_event(WindowEvent::PointerReleased {
            position: crop_drag_end(),
            button: slint::platform::PointerEventButton::Left,
        });
        let ready = runtime.render(ui.window())?;
        for frame in [&dragging, &ready] {
            for (x, y) in [(605, 335), (720, 415), (840, 490)] {
                assert_eq!(pixel(frame, x, y), 255);
            }
            for (x, y) in [
                (470, 270),
                (470, 415),
                (720, 270),
                (1010, 415),
                (720, 670),
                (1010, 670),
            ] {
                let brightness = pixel(frame, x, y);
                assert!(
                    (121..=125).contains(&brightness),
                    "unexpected mask at ({x},{y}): {brightness}"
                );
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod renders {
    use super::{
        Locale, SCENARIOS, ScenarioKind, ScreenshotPreviewState, initialize_locale, render_scenario,
    };
    use std::error::Error;

    // One exhaustive match assigns every scenario to exactly one test process.
    macro_rules! render_groups {
        ($($name:ident => $kind:pat),+ $(,)?) => {
            fn group(kind: ScenarioKind) -> &'static str {
                match kind { $($kind => stringify!($name),)+ }
            }

            $(
                #[test]
                fn $name() -> Result<(), Box<dyn Error>> {
                    check_group(stringify!($name))
                }
            )+
        };
    }

    render_groups! {
        brand_and_prompts => ScenarioKind::Brand | ScenarioKind::Passkey { .. },
        clipboard => ScenarioKind::Clipboard(_) | ScenarioKind::Main { active_page: 3, .. },
        launcher => ScenarioKind::Launcher { .. },
        applications => ScenarioKind::Main { active_page: 0, .. },
        totp => ScenarioKind::Main { active_page: 1, .. },
        settings => ScenarioKind::Main { active_page: 2, .. },
        vault => ScenarioKind::Main { .. },
        capture => ScenarioKind::Screenshot { state: ScreenshotPreviewState::Capture(_), .. },
        editor => ScenarioKind::Screenshot { .. },
    }

    fn check_group(name: &str) -> Result<(), Box<dyn Error>> {
        let runtime = crate::preview_runtime()?;
        initialize_locale(Locale::English)?;
        let mut count = 0;
        for scenario in SCENARIOS.iter().filter(|s| group(s.kind) == name) {
            let frame = render_scenario(&runtime, scenario, false, None)
                .map_err(|error| format!("{}: {error}", scenario.id()))?;
            // Transparent corners alone must not make a solid window pass.
            let (pixels, _) = frame.rgba8().as_chunks::<4>();
            let mut opaque = pixels.iter().filter(|pixel| pixel[3] == 255);
            assert!(
                opaque
                    .next()
                    .is_some_and(|first| opaque.any(|pixel| pixel != first)),
                "{} rendered a blank frame",
                scenario.id()
            );
            count += 1;
        }
        assert!(count > 0, "empty preview group: {name}");
        Ok(())
    }
}
