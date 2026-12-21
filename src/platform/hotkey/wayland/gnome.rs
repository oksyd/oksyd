use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};

use super::{Actions, CLIPBOARD, LAUNCHER, SCREENSHOT, configuration_failed};
use crate::ui::MainWindow;

pub(super) fn is_gnome(desktop: &str) -> bool {
    desktop
        .split(':')
        .any(|name| name.eq_ignore_ascii_case("gnome"))
}

pub(super) fn open_settings(main: slint::Weak<MainWindow>) {
    // GNOME 50 implements BindShortcuts but not ConfigureShortcuts, even
    // when xdg-desktop-portal advertises v2. Settings handles the rebind.
    crate::worker::run(
        "oksyd-gnome-settings",
        || {
            let status = Command::new("gnome-control-center")
                .args(["applications", &format!("{}.desktop", crate::APP_ID)])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .context("failed to open GNOME Settings")?;
            ensure!(status.success(), "GNOME Settings exited with {status}");
            Ok(())
        },
        move |result| {
            if let Err(error) = result {
                configuration_failed(&main, &error);
            }
        },
    );
}

// GNOME 50 lists only the current session. Binding a subset of previously
// registered actions replaces the whole saved list, so fail closed on errors.
pub(super) fn saved_shortcuts() -> Result<Actions> {
    let schema = format!(
        "org.gnome.settings-daemon.global-shortcuts.application:/org/gnome/settings-daemon/global-shortcuts/{}/",
        crate::APP_ID
    );
    let output = Command::new("gsettings")
        .args(["get", &schema, "shortcuts"])
        .output()
        .context("failed to read GNOME shortcut settings")?;
    ensure!(
        output.status.success(),
        "gsettings exited with {}",
        output.status
    );
    let value = std::str::from_utf8(&output.stdout)?;
    parse_actions(value).context("unexpected GNOME shortcut settings")
}

// Consume the entire a(sa{sv}) value. Only tuple IDs identify actions;
// descriptions can contain quotes, delimiters and even other action IDs.
fn parse_actions(value: &str) -> Option<Actions> {
    let value = value.trim();
    let value = value
        .strip_prefix("@a(sa{sv})")
        .unwrap_or(value)
        .trim_start();
    let mut entries = value.strip_prefix('[')?.strip_suffix(']')?.trim();
    let mut actions = Actions::default();
    if entries.is_empty() {
        return Some(actions);
    }
    loop {
        let (id, tail) = quoted(entries.strip_prefix('(')?.trim_start())?;
        match id {
            LAUNCHER if !actions.launcher => actions.launcher = true,
            CLIPBOARD if !actions.clipboard => actions.clipboard = true,
            SCREENSHOT if !actions.screenshot => actions.screenshot = true,
            _ => return None,
        }
        let tail = skip_properties(tail.strip_prefix(',')?.trim_start())?;
        let tail = tail.trim_start().strip_prefix(')')?.trim_start();
        if tail.is_empty() {
            return Some(actions);
        }
        entries = tail.strip_prefix(',')?.trim_start();
    }
}

// GNOME stores strings and arrays of strings inside the variant dictionary.
fn skip_properties(input: &str) -> Option<&str> {
    let input = input.strip_prefix("@a{sv}").unwrap_or(input).trim_start();
    let mut rest = input.strip_prefix('{')?.trim_start();
    if let Some(tail) = rest.strip_prefix('}') {
        return Some(tail);
    }
    loop {
        let (_, tail) = quoted(rest)?;
        let variant = tail.strip_prefix(':')?.trim_start();
        let value = variant.strip_prefix('<')?.trim_start();
        rest = if let Some(tail) = value.strip_prefix("@as []") {
            tail.trim_start()
        } else if let Some(array) = value.strip_prefix('[') {
            let mut items = array.trim_start();
            if !items.starts_with(']') {
                items = quoted(items)?.1;
                while let Some(next) = items.strip_prefix(',') {
                    items = quoted(next.trim_start())?.1;
                }
            }
            items.strip_prefix(']')?.trim_start()
        } else {
            quoted(value)?.1
        };
        rest = rest.strip_prefix('>')?.trim_start();
        if let Some(tail) = rest.strip_prefix('}') {
            return Some(tail);
        }
        rest = rest.strip_prefix(',')?.trim_start();
    }
}

fn quoted(input: &str) -> Option<(&str, &str)> {
    let quote = input.chars().next()?;
    if !matches!(quote, '\'' | '"') {
        return None;
    }
    let content = input.strip_prefix(quote)?;
    let mut chars = content.char_indices();
    while let Some((index, ch)) = chars.next() {
        if ch == quote {
            return Some((&content[..index], chars.as_str().trim_start()));
        }
        if ch == '\\' {
            chars.next()?;
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{Actions, is_gnome, parse_actions};

    #[test]
    fn gnome_uses_the_desktop_editor_even_with_a_v2_frontend() {
        assert!(is_gnome("ubuntu:GNOME"));
        assert!(is_gnome("gnome"));
        assert!(!is_gnome("KDE"));
        assert!(!is_gnome(""));
    }

    #[test]
    fn reads_saved_ids_without_interpreting_shortcut_values() {
        for empty in ["[]", "@a(sa{sv}) []\n"] {
            assert_eq!(parse_actions(empty), Some(Actions::default()));
        }
        let launcher = r#"[('toggle', {'description': <"It's ('clipboard', {})">})]"#;
        let clipboard = r"[('clipboard', {'shortcuts': <@as []>, 'description': <'It\'s open'>})]";
        let both = "[('clipboard', {'shortcuts': <['<Super>v', '<Alt>v']>}), ('toggle', {})]";
        let cleared = "[('screenshot', {'shortcuts': <@as []>})]";
        let all = "[('clipboard', {}), ('screenshot', {'shortcuts': <['<Shift><Super>s']>}), ('toggle', {})]";
        for (value, launcher, clipboard, screenshot) in [
            (launcher, true, false, false),
            (clipboard, false, true, false),
            (both, true, true, false),
            (cleared, false, false, true),
            (all, true, true, true),
        ] {
            let expected = Actions {
                launcher,
                clipboard,
                screenshot,
            };
            assert_eq!(parse_actions(value), Some(expected));
        }
    }

    #[test]
    fn rejects_unrecognized_or_incomplete_settings_instead_of_binding_a_subset() {
        for invalid in [
            "",
            "@as []",
            "[('toggle', {}), ('new-action', {})]",
            "[('toggle', {}), ('toggle', {})]",
            "[('screenshot', {}), ('screenshot', {})]",
            "[('toggle', {}),]",
            "[('toggle', {}), ('clipboard', {'shortcuts': <['v']>})",
            "[('clipboard', {'description': <'unterminated>})]",
            "[('clipboard', {garbage})]",
            "[('toggle', {})] trailing",
        ] {
            assert_eq!(parse_actions(invalid), None, "{invalid}");
        }
    }
}
