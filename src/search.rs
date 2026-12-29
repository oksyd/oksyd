use std::{collections::BTreeSet, time::Duration};

use crate::matching::SearchText;
use crate::providers::{
    apps::Application,
    calculator,
    clipboard::{ClipboardHistory, ClipboardItemSummary, ClipboardKind},
    files::{FileIndex, FileIndexHealth, FileSnapshot},
    totp::TotpAccount,
};
use crate::screenshots::CaptureTarget;
use crate::usage::UsageSnapshot;

#[derive(Clone, Debug)]
pub enum Action {
    Launch {
        id: String,
        action_id: Option<String>,
    },
    OpenPath(std::path::PathBuf),
    RevealPath(std::path::PathBuf),
    CopyText(String),
    SetClipboardPrivacy(bool),
    CopyClipboard(u64),
    ToggleClipboardPin(u64),
    RemoveClipboard(u64),
    EditClipboardImage(u64),
    EditCurrentClipboardImage,
    OpenImageFile,
    CopyTotp(String),
    AddTotp,
    OpenWorkspace(WorkspacePage),
    Reindex,
    RunShell(String),
    CaptureScreenshot(CaptureTarget, Duration),
    Quit,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WorkspacePage {
    Totp,
    Settings,
}

#[derive(Clone, Debug)]
pub struct SecondaryAction {
    pub label: String,
    pub glyph: String,
    pub action: Action,
}

#[derive(Clone, Debug)]
pub struct LauncherResult {
    pub id: String,
    pub title: String,
    pub subtitle: String,
    pub badge: String,
    pub glyph: String,
    pub icon_path: Option<std::path::PathBuf>,
    pub action: Action,
    pub secondary_actions: Vec<SecondaryAction>,
    pub pinnable: bool,
    pub pinned: bool,
    score: i64,
}

pub struct ClipboardAgeLabels {
    pub just_now: String,
    pub minutes: String,
    pub hours: String,
    pub days: String,
}

impl ClipboardAgeLabels {
    #[must_use]
    pub fn format(&self, now: u64, captured_at: u64) -> String {
        let age = now.saturating_sub(captured_at);
        let (template, count) = match age {
            0..60 => return self.just_now.clone(),
            60..3_600 => (&self.minutes, age / 60),
            3_600..86_400 => (&self.hours, age / 3_600),
            _ => (&self.days, age / 86_400),
        };
        template.replace("{}", &count.to_string())
    }
}

/// Localized presentation strings supplied by the UI boundary.
///
/// Search remains independent from Slint while avoiding hard-coded UI text.
pub struct SearchLabels {
    pub shell_command: String,
    pub shell_description: String,
    pub calculator_badge: String,
    pub calculator_description: String,
    pub clipboard_privacy: String,
    pub clipboard_privacy_active: bool,
    pub clipboard_privacy_description: String,
    pub clipboard_badge: String,
    pub clipboard_text: String,
    pub clipboard_image: String,
    pub clipboard_pin: String,
    pub clipboard_unpin: String,
    pub clipboard_edit: String,
    pub clipboard_remove: String,
    pub clipboard_age: ClipboardAgeLabels,
    pub file: String,
    pub folder: String,
    pub modified_today: String,
    pub modified_yesterday: String,
    pub modified_older: String,
    pub show_file_location: String,
    pub copy_file_path: String,
    pub configure_file_search: String,
    pub file_search_limited: String,
    pub application_badge: String,
    pub show_application_location: String,
    pub copy_totp: String,
    pub add_totp: String,
    pub add_totp_description: String,
    pub manage_totp: String,
    pub manage_totp_description: String,
    pub open_settings: String,
    pub open_settings_description: String,
    pub rebuild_index: String,
    pub rebuild_index_description: String,
    pub system_badge: String,
    pub capture_area: String,
    pub capture_area_description: String,
    pub capture_screen: String,
    pub capture_screen_description: String,
    pub capture_window: String,
    pub capture_window_description: String,
    pub capture_delayed: String,
    pub edit_clipboard_image: String,
    pub edit_clipboard_image_description: String,
    pub open_image_editor: String,
    pub open_image_editor_description: String,
    pub quit: String,
    pub quit_description: String,
}

#[derive(Clone, Copy)]
pub struct SearchSources<'a> {
    pub applications: &'a [Application],
    pub accounts: &'a [TotpAccount],
    pub usage: Option<&'a UsageSnapshot>,
    pub favorites: &'a BTreeSet<String>,
    pub clipboard: &'a ClipboardHistory,
    pub files: &'a FileIndex,
}

/// An explicit prefix is exclusive. In particular, clipboard and file
/// contents are never considered in an ordinary or an empty search.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Query<'a> {
    General(&'a str),
    Files(&'a str),
    Clipboard(&'a str),
    Shell(&'a str),
    Calculator(&'a str),
}

impl<'a> Query<'a> {
    pub(crate) fn parse(input: &'a str) -> Self {
        let input = input.trim();
        match input.as_bytes().first() {
            Some(b'/') => Self::Files(&input[1..]),
            Some(b';') => Self::Clipboard(&input[1..]),
            Some(b'>') => Self::Shell(&input[1..]),
            Some(b'=') => Self::Calculator(input),
            _ => Self::General(input),
        }
    }
}

#[must_use]
pub fn query(
    input: &str,
    labels: &SearchLabels,
    sources: SearchSources<'_>,
) -> Vec<LauncherResult> {
    let trimmed = match Query::parse(input) {
        Query::Files(input) => {
            return file_results(input, &sources.files.read(), labels, sources.favorites);
        }
        Query::Clipboard(input) => {
            return clipboard_results(sources.clipboard.search(input), labels);
        }
        Query::Shell(input) => return shell_results(input, labels),
        Query::Calculator(input) => return calculator_results(input, labels),
        Query::General(input) => input,
    };

    let needle = SearchText::new(trimmed);
    let mut results = Vec::new();
    append_applications(&mut results, &needle, &sources, labels);
    append_totp_accounts(
        &mut results,
        &needle,
        sources.accounts,
        labels,
        sources.usage,
    );
    append_system_actions(&mut results, &needle, labels);
    decorate_favorites(&mut results, &needle, sources.favorites);
    if let Some((id, score)) = sources.usage.and_then(|usage| usage.query_choice(trimmed))
        && let Some(result) = results.iter_mut().find(|row| row.id == id)
    {
        result.score += score;
    }
    if trimmed.is_empty() {
        results.retain(|result| {
            result.pinned
                || sources
                    .usage
                    .is_some_and(|usage| usage.score_boost(&result.id) > 0)
                || matches!(
                    result.id.as_str(),
                    "builtin:capture-area" | "builtin:add-totp" | "builtin:settings"
                )
        });
    }

    results.sort_by_cached_key(|result| {
        (
            std::cmp::Reverse(result.score),
            result.title.to_lowercase(),
            result.id.clone(),
        )
    });
    results.truncate(if trimmed.is_empty() { 12 } else { 50 });
    results
}

fn shell_results(input: &str, labels: &SearchLabels) -> Vec<LauncherResult> {
    let command = input.trim();
    vec![LauncherResult {
        id: "shell:execute".into(),
        title: if command.is_empty() {
            labels.shell_command.clone()
        } else {
            command.into()
        },
        subtitle: labels.shell_description.clone(),
        badge: "SHELL".into(),
        glyph: ">_".into(),
        icon_path: None,
        action: Action::RunShell(command.into()),
        secondary_actions: Vec::new(),
        pinnable: false,
        pinned: false,
        score: i64::MAX,
    }]
}

pub(crate) fn calculator_results(input: &str, labels: &SearchLabels) -> Vec<LauncherResult> {
    let Some(result) = calculator::evaluate(input) else {
        return Vec::new();
    };
    vec![LauncherResult {
        id: format!("calculator:{result}"),
        title: result.clone(),
        subtitle: labels.calculator_description.clone(),
        badge: labels.calculator_badge.clone(),
        glyph: "=".into(),
        icon_path: None,
        action: Action::CopyText(result),
        secondary_actions: Vec::new(),
        pinnable: false,
        pinned: false,
        score: i64::MAX,
    }]
}

fn append_applications(
    results: &mut Vec<LauncherResult>,
    needle: &SearchText,
    sources: &SearchSources<'_>,
    labels: &SearchLabels,
) {
    for app in sources.applications {
        if app.is_hidden() {
            continue;
        }
        let Some(mut score) = needle.score(app.search_key()) else {
            continue;
        };
        let boost = sources.usage.map_or(0, |usage| usage.score_boost(&app.id));
        if needle.is_empty() {
            if boost == 0 && !sources.favorites.contains(&app.id) {
                continue;
            }
            score = 100;
        }
        score += boost;
        results.push(LauncherResult {
            id: app.id.clone(),
            title: app.display_name().to_owned(),
            subtitle: app.description.clone(),
            badge: labels.application_badge.clone(),
            glyph: app.display_name().chars().next().unwrap_or('A').to_string(),
            icon_path: app.icon_path.clone(),
            action: Action::Launch {
                id: app.id.clone(),
                action_id: None,
            },
            secondary_actions: app
                .available_actions()
                .map(|action| SecondaryAction {
                    label: action.name.clone(),
                    glyph: "↗".into(),
                    action: Action::Launch {
                        id: app.id.clone(),
                        action_id: Some(action.id.clone()),
                    },
                })
                .chain(app.source_path().map(|path| SecondaryAction {
                    label: labels.show_application_location.clone(),
                    glyph: "↗".into(),
                    action: Action::RevealPath(path.to_path_buf()),
                }))
                .collect(),
            pinnable: true,
            pinned: false,
            score,
        });
    }
}

fn append_totp_accounts(
    results: &mut Vec<LauncherResult>,
    needle: &SearchText,
    accounts: &[TotpAccount],
    labels: &SearchLabels,
    usage: Option<&UsageSnapshot>,
) {
    for account in accounts {
        let score = if needle.is_empty() {
            Some(90)
        } else {
            needle.score(&SearchText::new(&account.searchable_text()))
        };
        if let Some(mut score) = score {
            let id = format!("totp:{}", account.id);
            score += usage.map_or(0, |usage| usage.score_boost(&id));
            results.push(LauncherResult {
                id,
                title: account.title(),
                subtitle: labels.copy_totp.clone(),
                badge: "TOTP".into(),
                glyph: "6×".into(),
                icon_path: None,
                action: Action::CopyTotp(account.id.clone()),
                secondary_actions: vec![SecondaryAction {
                    label: labels.manage_totp.clone(),
                    glyph: "⚙".into(),
                    action: Action::OpenWorkspace(WorkspacePage::Totp),
                }],
                pinnable: true,
                pinned: false,
                score,
            });
        }
    }
}

fn append_system_actions(
    results: &mut Vec<LauncherResult>,
    needle: &SearchText,
    labels: &SearchLabels,
) {
    append_screenshot_actions(results, needle, labels);
    append_builtin(
        results,
        needle,
        "builtin:clipboard-privacy",
        &labels.clipboard_privacy,
        &labels.clipboard_privacy_description,
        "clipboard privacy hide pause recording privatmodus zwischenablage 剪贴板 隐私模式 剪切板 暂停记录",
        &labels.system_badge,
        "◈",
        Action::SetClipboardPrivacy(!labels.clipboard_privacy_active),
    );
    append_builtin(
        results,
        needle,
        "builtin:edit-clipboard-image",
        &labels.edit_clipboard_image,
        &labels.edit_clipboard_image_description,
        "edit annotate clipboard image picture bearbeiten zwischenablage bild 编辑 标注 剪贴板 图片",
        &labels.system_badge,
        "▧",
        Action::EditCurrentClipboardImage,
    );
    append_builtin(
        results,
        needle,
        "builtin:open-image-editor",
        &labels.open_image_editor,
        &labels.open_image_editor_description,
        "open image editor edit annotate local image picture datei bild öffnen 编辑 标注 打开 本地 图片",
        &labels.system_badge,
        "↗",
        Action::OpenImageFile,
    );
    append_builtin(
        results,
        needle,
        "builtin:add-totp",
        &labels.add_totp,
        &labels.add_totp_description,
        "add totp verification code token account 添加 验证码 令牌 账户",
        &labels.system_badge,
        "+",
        Action::AddTotp,
    );
    append_builtin(
        results,
        needle,
        "builtin:manage-totp",
        &labels.manage_totp,
        &labels.manage_totp_description,
        "manage totp token accounts codes verwalten konten tokens 管理 验证码 令牌 账户",
        &labels.system_badge,
        "6×",
        Action::OpenWorkspace(WorkspacePage::Totp),
    );
    append_builtin(
        results,
        needle,
        "builtin:settings",
        &labels.open_settings,
        &labels.open_settings_description,
        "settings preferences options configuration einstellungen optionen 设置 偏好 配置",
        &labels.system_badge,
        "⚙",
        Action::OpenWorkspace(WorkspacePage::Settings),
    );
    append_builtin(
        results,
        needle,
        "builtin:reindex",
        &labels.rebuild_index,
        &labels.rebuild_index_description,
        "rebuild refresh application app index 重建 刷新 应用 索引",
        &labels.system_badge,
        "↻",
        Action::Reindex,
    );
    append_builtin(
        results,
        needle,
        "builtin:quit",
        &labels.quit,
        &labels.quit_description,
        "quit exit close stop beenden schließen 退出 关闭",
        &labels.system_badge,
        "×",
        Action::Quit,
    );
}

fn append_screenshot_actions(
    results: &mut Vec<LauncherResult>,
    needle: &SearchText,
    labels: &SearchLabels,
) {
    let actions = [
        (
            "builtin:capture-area",
            labels.capture_area.as_str(),
            labels.capture_area_description.as_str(),
            "capture screenshot area region crop screen snip bildschirmfoto bereich 截图 区域 截屏",
            "⌗",
            CaptureTarget::Area,
        ),
        (
            "builtin:capture-screen",
            labels.capture_screen.as_str(),
            labels.capture_screen_description.as_str(),
            "capture screenshot full screen fullscreen whole display bildschirmfoto vollbild 截图 全屏 屏幕",
            "▣",
            CaptureTarget::Screen,
        ),
        (
            "builtin:capture-window",
            labels.capture_window.as_str(),
            labels.capture_window_description.as_str(),
            "capture screenshot application active window bildschirmfoto fenster 截图 窗口 应用",
            "▤",
            CaptureTarget::Window,
        ),
    ];
    for (id, title, subtitle, searchable, glyph, target) in actions {
        append_builtin(
            results,
            needle,
            id,
            title,
            subtitle,
            searchable,
            &labels.system_badge,
            glyph,
            Action::CaptureScreenshot(target, Duration::ZERO),
        );
        if let Some(result) = results.last_mut().filter(|result| result.id == id) {
            // A generic screenshot request should open the region picker.
            // Never let title collation determine how much screen is captured.
            let preferred = match needle.normalized() {
                "capture" | "screenshot" | "snip" | "bildschirmfoto" | "截图" | "截屏" => {
                    Some(CaptureTarget::Area)
                }
                "screen" | "full screen" | "fullscreen" | "vollbild" | "全屏" | "屏幕" => {
                    Some(CaptureTarget::Screen)
                }
                "window" | "fenster" | "窗口" => Some(CaptureTarget::Window),
                _ => None,
            };
            if preferred == Some(target) {
                result.score = 10_000;
            }
            result.secondary_actions.push(SecondaryAction {
                label: labels.capture_delayed.clone(),
                glyph: "3".into(),
                action: Action::CaptureScreenshot(target, Duration::from_secs(3)),
            });
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn append_builtin(
    results: &mut Vec<LauncherResult>,
    needle: &SearchText,
    id: &str,
    title: &str,
    subtitle: &str,
    searchable: &str,
    badge: &str,
    glyph: &str,
    action: Action,
) {
    let score = if needle.is_empty() {
        Some(80)
    } else {
        needle.score(&SearchText::new(searchable))
    };
    if let Some(score) = score {
        results.push(LauncherResult {
            id: id.into(),
            title: title.into(),
            subtitle: subtitle.into(),
            badge: badge.into(),
            glyph: glyph.into(),
            icon_path: None,
            action,
            secondary_actions: Vec::new(),
            pinnable: true,
            pinned: false,
            score,
        });
    }
}

fn clipboard_results(
    mut items: Vec<ClipboardItemSummary>,
    labels: &SearchLabels,
) -> Vec<LauncherResult> {
    let now = unix_timestamp();
    items.sort_by_key(|item| !item.pinned);
    items
        .into_iter()
        .enumerate()
        .take(50)
        .map(|(position, item)| {
            let mut secondary_actions = Vec::new();
            if item.kind == ClipboardKind::Image {
                secondary_actions.push(SecondaryAction {
                    label: labels.clipboard_edit.clone(),
                    glyph: "✎".into(),
                    action: Action::EditClipboardImage(item.id),
                });
            }
            secondary_actions.push(SecondaryAction {
                label: if item.pinned {
                    labels.clipboard_unpin.clone()
                } else {
                    labels.clipboard_pin.clone()
                },
                glyph: if item.pinned { "★" } else { "☆" }.into(),
                action: Action::ToggleClipboardPin(item.id),
            });
            if !item.pinned {
                secondary_actions.push(SecondaryAction {
                    label: labels.clipboard_remove.clone(),
                    glyph: "×".into(),
                    action: Action::RemoveClipboard(item.id),
                });
            }
            let (title, subtitle) = if item.label.is_empty() {
                let kind = match item.kind {
                    ClipboardKind::Text => &labels.clipboard_text,
                    ClipboardKind::Image => &labels.clipboard_image,
                };
                let age = labels.clipboard_age.format(now, item.captured_at);
                if item.subtitle.is_empty() {
                    (item.title, format!("{kind} · {age}"))
                } else {
                    (item.subtitle, format!("{kind} · {age} · {}", item.title))
                }
            } else {
                let snippet = if item.subtitle.is_empty() {
                    item.title
                } else {
                    item.subtitle
                };
                (item.label, snippet)
            };
            LauncherResult {
                id: format!("clipboard:{}", item.id),
                title,
                subtitle,
                badge: labels.clipboard_badge.clone(),
                glyph: match item.kind {
                    ClipboardKind::Text => "¶",
                    ClipboardKind::Image => "▧",
                }
                .into(),
                icon_path: None,
                action: Action::CopyClipboard(item.id),
                secondary_actions,
                pinnable: false,
                pinned: item.pinned,
                score: 10_000 - i64::try_from(position).unwrap_or(i64::MAX)
                    + if item.pinned { 20_000 } else { 0 },
            }
        })
        .collect()
}

pub(crate) fn file_results(
    query: &str,
    files: &FileSnapshot,
    labels: &SearchLabels,
    favorites: &BTreeSet<String>,
) -> Vec<LauncherResult> {
    use std::{cmp::Reverse, collections::BinaryHeap};
    const LIMIT: usize = 50;
    let (query, kind_filter) = parse_file_filter(query);
    let needle = SearchText::new(query.trim());
    let empty = needle.is_empty();
    let can_stop_early = empty && !favorites.iter().any(|id| id.starts_with("file:"));
    // The index is already ordered by folded title, then path. Keep the worst
    // retained match on top and materialize actions only for the final rows.
    let mut top = BinaryHeap::with_capacity(LIMIT + 1);
    for (index, entry) in files.candidates(&needle) {
        if kind_filter.is_some_and(|directories| entry.is_directory != directories) {
            continue;
        }
        let score = if empty {
            100
        } else if let Some(score) = needle.score(&entry.search) {
            score
        } else {
            continue;
        };
        let pinned = favorites.contains(&entry.id);
        let rank = Reverse((
            score + if pinned { 20_000 } else { 0 },
            Reverse(index),
            pinned,
        ));
        if top.len() == LIMIT {
            if top.peek().is_some_and(|worst| rank >= *worst) {
                continue;
            }
            top.pop();
        }
        top.push(rank);
        if top.len() == LIMIT && can_stop_early {
            break;
        }
    }
    let now = unix_timestamp();
    let mut results = top
        .into_sorted_vec()
        .into_iter()
        .map(|Reverse((score, Reverse(index), pinned))| {
            let entry = &files.entries[index];
            let subtitle = file_subtitle(entry, now, labels);
            LauncherResult {
                id: entry.id.clone(),
                title: entry.name.clone(),
                subtitle,
                badge: if entry.is_directory {
                    labels.folder.clone()
                } else {
                    labels.file.clone()
                },
                glyph: if entry.is_directory { "▰" } else { "▤" }.into(),
                icon_path: None,
                action: Action::OpenPath(entry.path.clone()),
                secondary_actions: vec![
                    SecondaryAction {
                        label: labels.show_file_location.clone(),
                        glyph: "↗".into(),
                        action: Action::RevealPath(entry.path.clone()),
                    },
                    SecondaryAction {
                        label: labels.copy_file_path.clone(),
                        glyph: "⧉".into(),
                        action: Action::CopyText(entry.path.to_string_lossy().into_owned()),
                    },
                ],
                pinnable: true,
                pinned,
                score,
            }
        })
        .collect::<Vec<_>>();

    append_file_index_status(&mut results, query, files.status, labels);
    results
}

fn parse_file_filter(query: &str) -> (&str, Option<bool>) {
    let query = query.trim_start();
    let normalized = query.to_ascii_lowercase();
    for (prefix, directories, boundary_required) in [
        ("folder:", true, false),
        ("type:folder", true, true),
        ("file:", false, false),
        ("type:file", false, true),
    ] {
        if let Some(remainder) = normalized.strip_prefix(prefix)
            && (!boundary_required
                || remainder.is_empty()
                || remainder.starts_with(char::is_whitespace))
        {
            return (query[prefix.len()..].trim_start(), Some(directories));
        }
    }
    (query, None)
}

fn append_file_index_status(
    results: &mut Vec<LauncherResult>,
    query: &str,
    status: crate::providers::files::FileIndexStatus,
    labels: &SearchLabels,
) {
    let message = if status.requested_root_count == 0 {
        Some(labels.configure_file_search.clone())
    } else if status.truncated || !matches!(status.health, FileIndexHealth::Ready) {
        Some(labels.file_search_limited.clone())
    } else {
        None
    };
    if let Some(message) = message.filter(|_| query.is_empty() || results.is_empty()) {
        results.push(LauncherResult {
            id: "file:index-status".into(),
            title: message,
            subtitle: labels.open_settings_description.clone(),
            badge: labels.system_badge.clone(),
            glyph: "⚙".into(),
            icon_path: None,
            action: Action::OpenWorkspace(WorkspacePage::Settings),
            secondary_actions: Vec::new(),
            pinnable: false,
            pinned: false,
            score: i64::MIN,
        });
    }
}

fn file_subtitle(
    entry: &crate::providers::files::FileEntry,
    now: u64,
    labels: &SearchLabels,
) -> String {
    let mut details = Vec::with_capacity(3);
    if let Some(parent) = entry.path.parent() {
        details.push(parent.to_string_lossy().into_owned());
    }
    if let Some(size) = entry.size {
        details.push(format_file_size(size));
    }
    if let Some(modified_at) = entry.modified_at {
        let age = now.saturating_sub(modified_at);
        details.push(
            if age < 86_400 {
                &labels.modified_today
            } else if age < 172_800 {
                &labels.modified_yesterday
            } else {
                &labels.modified_older
            }
            .clone(),
        );
    }
    details.join(" · ")
}

fn format_file_size(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = KIB * 1024;
    const GIB: u64 = MIB * 1024;
    if bytes >= GIB {
        format_decimal_size(bytes, GIB, "GB")
    } else if bytes >= MIB {
        format_decimal_size(bytes, MIB, "MB")
    } else if bytes >= KIB {
        format_decimal_size(bytes, KIB, "KB")
    } else {
        format!("{bytes} B")
    }
}

fn format_decimal_size(bytes: u64, unit: u64, suffix: &str) -> String {
    let whole = bytes / unit;
    let tenth = bytes % unit * 10 / unit;
    format!("{whole}.{tenth} {suffix}")
}

fn unix_timestamp() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

fn decorate_favorites(
    results: &mut [LauncherResult],
    needle: &SearchText,
    favorites: &BTreeSet<String>,
) {
    for result in results {
        result.pinned = favorites.contains(&result.id);
        if result.pinned {
            result.score += if needle.is_empty() { 20_000 } else { 450 };
        }
    }
}

#[cfg(test)]
fn match_score(needle: &str, haystack: &str) -> Option<i64> {
    SearchText::new(needle.trim()).score(&SearchText::new(haystack))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use crate::providers::{clipboard::ClipboardHistory, files::FileIndex};

    use super::{
        Action, LauncherResult, SearchLabels, SearchSources, WorkspacePage, match_score,
        parse_file_filter, query,
    };

    #[test]
    fn clipboard_age_uses_elapsed_units_and_localized_templates() {
        let mut age = test_labels().clipboard_age;
        age.days = "vor {} Tagen".into();
        for (seconds, expected) in [
            (0, "Just now"),
            (59, "Just now"),
            (60, "1 min ago"),
            (3_599, "59 min ago"),
            (3_600, "1 h ago"),
            (86_399, "23 h ago"),
            (172_800, "vor 2 Tagen"),
        ] {
            assert_eq!(age.format(seconds, 0), expected);
        }
        assert_eq!(age.format(100, 101), "Just now");
    }

    #[test]
    fn named_items_are_found_only_with_the_clipboard_prefix_and_copy_by_id() {
        let clipboard = ClipboardHistory::default();
        clipboard.set_enabled(true);
        let text = format!("Header\n{}\nDeep detail", "🐈".repeat(800));
        crate::providers::clipboard::capture_text(&clipboard, &text);
        let id = clipboard.summaries()[0].id;
        clipboard.rename(id, 0, "Project Atlas").unwrap();
        let labels = test_labels();
        let run = |input: &str| query_with_clipboard(input, &labels, &clipboard);
        assert!(
            run("Atlas")
                .iter()
                .all(|item| !matches!(item.action, Action::CopyClipboard(_)))
        );
        let named = run(";atlas");
        assert_eq!(named.len(), 1);
        assert_eq!(named[0].title, "Project Atlas");
        assert!(named[0].subtitle.starts_with("Header"));
        let deep = run(";detail project");
        assert_eq!(deep.len(), 1);
        assert_eq!(deep[0].title, "Project Atlas");
        assert!(deep[0].subtitle.contains("Deep detail"));
        assert!(matches!(deep[0].action, Action::CopyClipboard(row) if row == id));
        assert_eq!(clipboard.text(id).as_deref(), Some(text.as_str()));
        assert!(run(";detail unknown").is_empty());
    }

    #[test]
    fn named_image_keeps_its_size_as_the_launcher_subtitle() {
        let items = vec![super::ClipboardItemSummary {
            id: 1,
            kind: super::ClipboardKind::Image,
            label: "Reference".into(),
            title: "1920 × 1080".into(),
            subtitle: String::new(),
            pinned: false,
            can_save: false,
            captured_at: 0,
        }];
        let results = super::clipboard_results(items, &test_labels());
        assert_eq!(results[0].title, "Reference");
        assert_eq!(results[0].subtitle, "1920 × 1080");
    }

    #[test]
    fn pins_precede_the_result_limit_and_cannot_be_removed_directly() {
        let items = (0..52)
            .map(|id| super::ClipboardItemSummary {
                id,
                kind: super::ClipboardKind::Text,
                label: String::new(),
                title: format!("item {id}"),
                subtitle: String::new(),
                pinned: id >= 50,
                can_save: false,
                captured_at: 100 - id,
            })
            .collect();
        let results = super::clipboard_results(items, &test_labels());
        assert_eq!(results.len(), 50);
        assert_eq!(results[0].title, "item 50");
        assert_eq!(results[1].title, "item 51");
        assert_eq!(results[2].title, "item 0");
        assert_eq!(results[0].secondary_actions.len(), 1);
        assert!(matches!(
            results[0].secondary_actions[0].action,
            Action::ToggleClipboardPin(50)
        ));
        assert!(
            results[2]
                .secondary_actions
                .iter()
                .any(|action| matches!(action.action, Action::RemoveClipboard(0)))
        );
    }

    #[test]
    fn ranks_exact_prefix_contains_and_subsequence() {
        let exact = match_score("code", "code").unwrap();
        let prefix = match_score("code", "code editor").unwrap();
        let contains = match_score("code", "visual code").unwrap();
        let fuzzy = match_score("vsc", "visual studio code").unwrap();
        assert!(exact > prefix);
        assert!(prefix > contains);
        assert!(contains > fuzzy);
    }

    #[test]
    fn rejects_unmatched_query() {
        assert_eq!(match_score("xyz", "visual studio code"), None);
    }

    #[test]
    fn matches_pinyin_and_diacritic_free_queries() {
        assert!(match_score("zhongwen", "中文编辑器").is_some());
        assert!(match_score("uber", "Über").is_some());
    }

    #[test]
    fn builtin_actions_are_searchable_in_supported_languages() {
        let labels = test_labels();
        let settings = query_without_sources("einstellungen", &labels);
        assert!(settings.iter().any(|result| {
            matches!(
                result.action,
                Action::OpenWorkspace(WorkspacePage::Settings)
            )
        }));

        let tokens = query_without_sources("管理令牌", &labels);
        assert!(
            tokens.iter().any(|result| {
                matches!(result.action, Action::OpenWorkspace(WorkspacePage::Totp))
            })
        );

        for query in ["privacy", "privatmodus", "隐私模式", "剪切板"] {
            assert!(
                query_without_sources(query, &labels)
                    .iter()
                    .any(|result| matches!(result.action, Action::SetClipboardPrivacy(true))),
                "{query}"
            );
        }
        let quit = query_without_sources("beenden", &labels);
        assert!(
            quit.iter()
                .any(|result| matches!(result.action, Action::Quit))
        );
    }

    #[test]
    fn generic_capture_prefers_a_region_independent_of_title_order() {
        let mut labels = test_labels();
        labels.capture_area = "Z region".into();
        labels.capture_window = "A window".into();
        for (input, expected) in [
            ("screenshot", "builtin:capture-area"),
            ("Bildschirmfoto", "builtin:capture-area"),
            ("截图", "builtin:capture-area"),
            ("screen", "builtin:capture-screen"),
            ("full screen", "builtin:capture-screen"),
            ("window", "builtin:capture-window"),
        ] {
            assert_eq!(
                query_without_sources(input, &labels)[0].id,
                expected,
                "{input}"
            );
        }
    }

    #[test]
    fn unknown_text_never_falls_back_to_shell() {
        let labels = test_labels();
        assert!(query_without_sources("definitely-no-such-action", &labels).is_empty());
        let shell = query_without_sources("> printf ok", &labels);
        assert!(matches!(
            shell.as_slice(),
            [result] if matches!(&result.action, Action::RunShell(command) if command == "printf ok")
        ));
    }

    #[test]
    fn bounded_file_ranking_matches_full_sort_on_a_large_index() {
        use crate::matching::SearchText;
        use crate::providers::files::{FileEntry, FileIndexStatus, FileSnapshot};
        let entries = (0..30_000)
            .map(|n| {
                let name = format!("{n:05}-report.txt");
                let path = format!("/tmp/project/{name}");
                FileEntry {
                    id: format!("file:{path}"),
                    search: SearchText::new(&format!("{name} {path}")),
                    path: path.into(),
                    name,
                    is_directory: false,
                    size: None,
                    modified_at: None,
                }
            })
            .collect::<Vec<_>>();
        let favorites = BTreeSet::from([entries[29_999].id.clone(), entries[12_345].id.clone()]);
        let files = FileSnapshot::new(
            entries,
            FileIndexStatus {
                requested_root_count: 1,
                ..Default::default()
            },
        );
        let labels = test_labels();
        for query in ["", "report", "1rpt", "txt", "never-matches"] {
            let start = std::time::Instant::now();
            let rows = super::file_results(query, &files, &labels, &favorites);
            eprintln!("30k file query {query:?}: {:?}", start.elapsed());
            let needle = SearchText::new(query);
            let mut full = files
                .entries
                .iter()
                .filter_map(|entry| {
                    let score = if query.is_empty() {
                        100
                    } else {
                        needle.score(&entry.search)?
                    };
                    let bonus = if favorites.contains(&entry.id) {
                        20_000
                    } else {
                        0
                    };
                    Some((std::cmp::Reverse(score + bonus), &entry.id))
                })
                .collect::<Vec<_>>();
            full.sort_unstable();
            assert!(
                rows.iter()
                    .map(|row| &row.id)
                    .eq(full.iter().take(50).map(|(_, id)| *id))
            );
        }
    }

    #[test]
    fn file_provider_exposes_filters_and_configuration_status() {
        assert_eq!(
            parse_file_filter("folder: projects"),
            ("projects", Some(true))
        );
        assert_eq!(
            parse_file_filter("TYPE:FILE report"),
            ("report", Some(false))
        );
        assert_eq!(parse_file_filter("type:folders"), ("type:folders", None));

        let labels = test_labels();
        let results = query_without_sources("/", &labels);
        assert!(matches!(
            results.as_slice(),
            [result]
                if result.title == labels.configure_file_search
                    && matches!(result.action, Action::OpenWorkspace(WorkspacePage::Settings))
        ));
    }

    #[test]
    fn image_editor_actions_are_searchable_but_not_idle_clutter() {
        let labels = test_labels();
        assert!(
            query_without_sources("image editor", &labels)
                .iter()
                .any(|result| matches!(result.action, Action::OpenImageFile))
        );
        assert!(
            !query_without_sources("", &labels)
                .iter()
                .any(|result| matches!(result.action, Action::OpenImageFile))
        );
    }

    fn query_without_sources(input: &str, labels: &SearchLabels) -> Vec<LauncherResult> {
        query_with_clipboard(input, labels, &ClipboardHistory::default())
    }

    fn query_with_clipboard(
        input: &str,
        labels: &SearchLabels,
        clipboard: &ClipboardHistory,
    ) -> Vec<LauncherResult> {
        let favorites = BTreeSet::new();
        let files = FileIndex::default();
        query(
            input,
            labels,
            SearchSources {
                applications: &[],
                accounts: &[],
                usage: None,
                favorites: &favorites,
                clipboard,
                files: &files,
            },
        )
    }

    fn test_labels() -> SearchLabels {
        SearchLabels {
            shell_command: "Shell command".into(),
            shell_description: "Run command".into(),
            calculator_badge: "CALC".into(),
            calculator_description: "Copy result".into(),
            clipboard_privacy: "Clipboard privacy mode".into(),
            clipboard_privacy_active: false,
            clipboard_privacy_description: String::new(),
            clipboard_badge: "CLIP".into(),
            clipboard_text: "Text".into(),
            clipboard_image: "Image".into(),
            clipboard_pin: "Pin".into(),
            clipboard_unpin: "Unpin".into(),
            clipboard_edit: "Edit image".into(),
            clipboard_remove: "Remove".into(),
            clipboard_age: super::ClipboardAgeLabels {
                just_now: "Just now".into(),
                minutes: "{} min ago".into(),
                hours: "{} h ago".into(),
                days: "{} d ago".into(),
            },
            file: "FILE".into(),
            folder: "FOLDER".into(),
            modified_today: "Modified today".into(),
            modified_yesterday: "Modified yesterday".into(),
            modified_older: "Modified earlier".into(),
            show_file_location: "Show location".into(),
            copy_file_path: "Copy path".into(),
            configure_file_search: "Configure file search".into(),
            file_search_limited: "File index needs attention".into(),
            application_badge: "APP".into(),
            show_application_location: "Show location".into(),
            copy_totp: "Copy TOTP".into(),
            add_totp: "Add TOTP".into(),
            add_totp_description: "Add account".into(),
            manage_totp: "Manage TOTP".into(),
            manage_totp_description: "Open tokens".into(),
            open_settings: "Open settings".into(),
            open_settings_description: "Configure oksyd".into(),
            rebuild_index: "Rebuild index".into(),
            rebuild_index_description: "Refresh applications".into(),
            system_badge: "SYSTEM".into(),
            capture_area: "Capture area".into(),
            capture_area_description: "Capture region".into(),
            capture_screen: "Capture screen".into(),
            capture_screen_description: "Capture display".into(),
            capture_window: "Capture window".into(),
            capture_window_description: "Capture application".into(),
            capture_delayed: "Capture in 3 seconds".into(),
            edit_clipboard_image: "Edit clipboard image".into(),
            edit_clipboard_image_description: String::new(),
            open_image_editor: "Open image editor".into(),
            open_image_editor_description: String::new(),
            quit: "Quit oksyd".into(),
            quit_description: "Stop the app".into(),
        }
    }
}
