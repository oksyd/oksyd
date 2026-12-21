use crate::i18n::HotkeyPreference;

// Portal descriptions are display text. Only consume a complete, single
// accelerator, optionally wrapped in a known GNOME prompt.
pub(super) fn parse(label: &str) -> Option<HotkeyPreference> {
    let label = label.trim().to_ascii_lowercase();
    let trigger = ["press ", "按 ", "drücken sie "]
        .into_iter()
        .find_map(|prefix| label.strip_prefix(prefix))
        .or_else(|| label.strip_suffix(" drücken"))
        .unwrap_or(&label)
        .trim();

    let gtk = trigger.starts_with('<');
    let separator = if gtk { '>' } else { '+' };
    let (modifiers, key) = trigger.rsplit_once(separator)?;
    let mut flags = [false; 4];
    for part in modifiers.split(separator) {
        let mut name = part.trim();
        if gtk {
            name = name.strip_prefix('<')?.trim();
        }
        let flag = match name {
            "ctrl" | "control" => &mut flags[0],
            "alt" => &mut flags[1],
            "shift" => &mut flags[2],
            "super" | "logo" | "win" => &mut flags[3],
            _ => return None,
        };
        if *flag {
            return None;
        }
        *flag = true;
    }
    HotkeyPreference::from_ui_event(key.trim(), flags)
}

#[cfg(test)]
mod tests {
    use super::parse;

    #[test]
    fn normalizes_single_accelerators_in_supported_portal_formats() {
        for (label, expected) in [
            ("按 <Shift><Super>v", "Super + Shift + V"),
            ("Press <Super>v", "Super + V"),
            ("<Alt>space drücken", "Alt + Space"),
            ("Drücken Sie <Control>1", "Ctrl + 1"),
            (" <sUpEr> <shift> V ", "Super + Shift + V"),
            ("Ctrl+Alt+V", "Ctrl + Alt + V"),
            ("Alt + CTRL + v", "Ctrl + Alt + V"),
            ("Super + V", "Super + V"),
            ("LOGO+v", "Super + V"),
        ] {
            assert_eq!(parse(label).unwrap().display_name(), expected, "{label}");
        }
    }

    #[test]
    fn leaves_unrecognized_or_ambiguous_descriptions_intact() {
        for label in [
            "Press <Super>v or <Alt>v",
            "按 <Super>v 或 <Super>m",
            "Ctrl+V, Alt+V",
            "Use <Super>v",
            "Super+Win+V",
            "<Ctrl><Control>v",
            "<Hyper>v",
            "<Super>F12",
            "<Shift>v",
            "<Super>+v",
            "Ctrl++V",
            "Alt+",
            "V",
            "",
        ] {
            assert_eq!(parse(label), None, "{label}");
        }
    }
}
