use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Mutex, OnceLock},
};

use directories::BaseDirs;

use super::{Application, ApplicationAction, LaunchTarget};

const MAX_ICON_FILE_SIZE: u64 = 16 * 1024 * 1024;
const EXECUTABLE_ICON_EXTENSIONS: [&str; 5] = ["svg", "png", "ico", "jpg", "jpeg"];

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn parse_desktop_file(path: &std::path::Path) -> Option<Application> {
    let source = std::fs::read_to_string(path).ok()?;
    parse_desktop_source(path, &source)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn parse_desktop_source(path: &std::path::Path, source: &str) -> Option<Application> {
    let sections = parse_sections(source);
    let fields = sections.get("Desktop Entry")?;
    if !desktop_entry_allowed(fields) {
        return None;
    }
    build_application(path, fields, &sections)
}

fn parse_sections(source: &str) -> HashMap<String, HashMap<String, String>> {
    let mut sections = HashMap::<String, HashMap<String, String>>::new();
    let mut section = String::new();
    for raw_line in source.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            line[1..line.len() - 1].clone_into(&mut section);
            continue;
        }
        if section.is_empty() || line.is_empty() || line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            sections
                .entry(section.clone())
                .or_default()
                .insert(key.trim().to_owned(), unescape_desktop_value(value.trim()));
        }
    }
    sections
}

fn desktop_entry_allowed(fields: &HashMap<String, String>) -> bool {
    !(fields
        .get("Type")
        .is_some_and(|value| value != "Application")
        || parse_desktop_bool(fields.get("Hidden"))
        || parse_desktop_bool(fields.get("NoDisplay"))
        || !desktop_environment_allows(
            fields,
            std::env::var("XDG_CURRENT_DESKTOP").ok().as_deref(),
        )
        || fields
            .get("TryExec")
            .is_some_and(|executable| !try_exec_is_available(executable)))
}

fn build_application(
    path: &Path,
    fields: &HashMap<String, String>,
    sections: &HashMap<String, HashMap<String, String>>,
) -> Option<Application> {
    let locale = ["LC_MESSAGES", "LC_ALL", "LANG"]
        .into_iter()
        .find_map(|name| std::env::var(name).ok())
        .unwrap_or_default();
    let name = localized_desktop_value(fields, "Name", &locale)?
        .trim()
        .to_owned();
    if name.is_empty() {
        return None;
    }

    let exec = fields.get("Exec")?;
    let parsed_exec = parse_exec(exec);
    if parsed_exec.is_empty() {
        return None;
    }
    let icon_path = declared_icon_path(fields);
    let icon_fallback_path = executable_icon_path(&parsed_exec);
    // `gio launch` honors Terminal=true. A direct fallback cannot reproduce
    // the user's terminal preference safely, so it is deliberately disabled
    // for those entries.
    let runs_in_terminal = parse_desktop_bool(fields.get("Terminal"));
    let fallback_exec = if runs_in_terminal {
        Vec::new()
    } else {
        parsed_exec
    };

    let id = path
        .file_name()
        .and_then(|name| name.to_str())
        .map_or_else(|| path.display().to_string(), ToOwned::to_owned);
    let description = localized_desktop_value(fields, "Comment", &locale)
        .or_else(|| localized_desktop_value(fields, "GenericName", &locale))
        .cloned()
        .unwrap_or_default();
    let keywords: Vec<String> = localized_desktop_value(fields, "Keywords", &locale)
        .map_or_default(|value| {
            value
                .split(';')
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(ToOwned::to_owned)
                .collect()
        });

    let icon_name = fields
        .get("Icon")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
        .map(ToOwned::to_owned);
    let actions = if runs_in_terminal {
        Vec::new()
    } else {
        parse_desktop_actions(fields, sections, &locale)
    };

    Some(Application {
        id: format!("desktop:{id}"),
        search_key: Application::build_search_key(&name, &description, &keywords, None, &[]),
        name,
        description,
        keywords,
        icon_path,
        icon_name,
        icon_fallback_path,
        actions,
        alias: None,
        custom_keywords: Vec::new(),
        hidden: false,
        launch_target: LaunchTarget::DesktopFile {
            path: path.to_path_buf(),
            fallback_exec,
        },
    })
}

fn declared_icon_path(fields: &HashMap<String, String>) -> Option<PathBuf> {
    ["Icon", "X-Icon-Path"]
        .into_iter()
        .filter_map(|field| fields.get(field))
        .map(String::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .find(|path| path.is_absolute() && is_usable_icon_file(path))
}

fn executable_icon_path(parsed_exec: &[String]) -> Option<PathBuf> {
    let executable = Path::new(parsed_exec.first()?);
    if !executable.is_absolute() {
        return None;
    }
    let parent = executable.parent()?;
    let stem = executable.file_stem()?.to_str()?;
    EXECUTABLE_ICON_EXTENSIONS
        .into_iter()
        .map(|extension| parent.join(format!("{stem}.{extension}")))
        .find(|path| is_usable_icon_file(path))
}

fn parse_desktop_actions(
    fields: &HashMap<String, String>,
    sections: &HashMap<String, HashMap<String, String>>,
    locale: &str,
) -> Vec<ApplicationAction> {
    fields
        .get("Actions")
        .into_iter()
        .flat_map(|actions| actions.split(';'))
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .filter_map(|id| {
            let fields = sections.get(&format!("Desktop Action {id}"))?;
            let name = localized_desktop_value(fields, "Name", locale)?
                .trim()
                .to_owned();
            let command = fields.get("Exec").map(|exec| parse_exec(exec))?;
            (!name.is_empty() && !command.is_empty()).then(|| ApplicationAction {
                id: id.to_owned(),
                name,
                command,
                visible: true,
                preferred: false,
            })
        })
        .take(6)
        .collect()
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn resolve_icon_paths(apps: &mut [Application]) {
    use walkdir::WalkDir;

    static ICON_CACHE: OnceLock<Mutex<HashMap<String, PathBuf>>> = OnceLock::new();
    let cache = ICON_CACHE.get_or_init(Mutex::default);
    {
        let mut cache = cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.retain(|_, path| is_usable_icon_file(path));
        for app in apps.iter_mut().filter(|app| app.icon_path.is_none()) {
            app.icon_path = app
                .icon_name
                .as_deref()
                .map(icon_stem)
                .and_then(|name| cache.get(&name).cloned());
        }
    }

    let requested = apps
        .iter()
        .filter(|app| app.icon_path.is_none())
        .filter_map(|app| app.icon_name.as_deref())
        .map(icon_stem)
        .collect::<HashSet<_>>();
    if requested.is_empty() {
        apply_icon_fallbacks(apps);
        return;
    }

    let mut matches = HashMap::<String, (i32, PathBuf)>::new();
    for (root_index, root) in icon_search_roots().into_iter().enumerate() {
        if !root.is_dir() {
            continue;
        }
        for entry in WalkDir::new(root)
            .max_depth(8)
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| is_regular_file_or_symlink(entry.path(), entry.file_type()))
        {
            let path = entry.path();
            if !is_usable_icon_file(path) {
                continue;
            }
            let Some(stem) = path.file_stem().and_then(|value| value.to_str()) else {
                continue;
            };
            if !requested.contains(stem) {
                continue;
            }

            let score = icon_candidate_score(path, root_index);
            let candidate = matches
                .entry(stem.to_owned())
                .or_insert_with(|| (score, path.to_path_buf()));
            if score > candidate.0 {
                *candidate = (score, path.to_path_buf());
            }
        }
    }

    for app in &mut *apps {
        if app.icon_path.is_some() {
            continue;
        }
        app.icon_path = app
            .icon_name
            .as_deref()
            .map(icon_stem)
            .and_then(|name| matches.get(&name))
            .map(|(_, path)| path.clone());
    }

    apply_icon_fallbacks(apps);

    let mut cache = cache
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for (name, (_, path)) in matches {
        cache.insert(name, path);
    }
}

fn apply_icon_fallbacks(apps: &mut [Application]) {
    for app in apps.iter_mut().filter(|app| app.icon_path.is_none()) {
        app.icon_path.clone_from(&app.icon_fallback_path);
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
fn icon_search_roots() -> Vec<PathBuf> {
    let mut roots = Vec::new();
    let mut seen_roots = HashSet::new();
    let mut push_root = |root: PathBuf| {
        if seen_roots.insert(root.clone()) {
            roots.push(root);
        }
    };
    if let Ok(data_home) = std::env::var("XDG_DATA_HOME") {
        push_root(PathBuf::from(data_home).join("icons"));
    } else if let Some(base_dirs) = BaseDirs::new() {
        push_root(base_dirs.home_dir().join(".local/share/icons"));
    }
    if let Some(base_dirs) = BaseDirs::new() {
        push_root(
            base_dirs
                .home_dir()
                .join(".local/share/flatpak/exports/share/icons"),
        );
        push_root(base_dirs.home_dir().join(".icons"));
    }
    let data_dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for data_dir in std::env::split_paths(&data_dirs) {
        push_root(data_dir.join("icons"));
    }
    push_root(PathBuf::from("/var/lib/flatpak/exports/share/icons"));
    push_root(PathBuf::from("/usr/share/pixmaps"));
    push_root(PathBuf::from("/var/lib/snapd/desktop/icons"));
    roots
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn is_regular_file_or_symlink(path: &Path, file_type: std::fs::FileType) -> bool {
    file_type.is_file() || (file_type.is_symlink() && path.is_file())
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn icon_stem(icon: &str) -> String {
    let path = Path::new(icon);
    let file_name = path
        .file_name()
        .and_then(|value| value.to_str())
        .unwrap_or(icon);
    if has_supported_icon_extension(path) {
        path.file_stem()
            .and_then(|value| value.to_str())
            .unwrap_or(file_name)
            .to_owned()
    } else {
        file_name.to_owned()
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn has_supported_icon_extension(path: &Path) -> bool {
    path.extension()
        .and_then(|value| value.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("png")
                || extension.eq_ignore_ascii_case("svg")
                || extension.eq_ignore_ascii_case("ico")
                || extension.eq_ignore_ascii_case("jpg")
                || extension.eq_ignore_ascii_case("jpeg")
        })
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn is_usable_icon_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    metadata.is_file()
        && (1..=MAX_ICON_FILE_SIZE).contains(&metadata.len())
        && has_supported_icon_extension(path)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn icon_candidate_score(path: &Path, root_index: usize) -> i32 {
    let path_text = path.to_string_lossy();
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or_default();
    let mut score = if extension.eq_ignore_ascii_case("svg") {
        2_000
    } else {
        path.ancestors()
            .filter_map(Path::file_name)
            .filter_map(|value| value.to_str())
            .find_map(|segment| {
                let (width, _) = segment.split_once('x')?;
                width.parse::<i32>().ok().filter(|size| *size > 0)
            })
            .map_or(1_000, |size| 1_000 + size.min(256))
    };
    if path_text.contains("/symbolic/") || path_text.contains("-symbolic.") {
        score -= 1_000;
    }
    score - i32::try_from(root_index).unwrap_or(i32::MAX).min(100)
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn localized_desktop_value<'a>(
    fields: &'a std::collections::HashMap<String, String>,
    key: &str,
    locale: &str,
) -> Option<&'a String> {
    let locale = locale.split('.').next().unwrap_or_default();
    let base = locale.split('@').next().unwrap_or(locale);
    let language = base.split(['_', '-']).next().unwrap_or(base);
    [locale, base, language]
        .into_iter()
        .filter(|candidate| !candidate.is_empty())
        .find_map(|candidate| fields.get(&format!("{key}[{candidate}]")))
        .or_else(|| fields.get(key))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn parse_desktop_bool(value: Option<&String>) -> bool {
    value.is_some_and(|value| value.eq_ignore_ascii_case("true") || value == "1")
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn desktop_environment_allows(
    fields: &HashMap<String, String>,
    current_desktop: Option<&str>,
) -> bool {
    let current = current_desktop
        .into_iter()
        .flat_map(|value| value.split([':', ';']))
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .collect::<HashSet<_>>();
    let list = |key: &str| {
        fields
            .get(key)
            .into_iter()
            .flat_map(|value| value.split(';'))
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .collect::<Vec<_>>()
    };
    let only = list("OnlyShowIn");
    if !only.is_empty() && !only.iter().any(|desktop| current.contains(desktop)) {
        return false;
    }
    !list("NotShowIn")
        .iter()
        .any(|desktop| current.contains(desktop))
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn try_exec_is_available(value: &str) -> bool {
    let executable = value.trim();
    if executable.is_empty() {
        return false;
    }
    let path = Path::new(executable);
    if path.is_absolute() {
        return is_executable_file(path);
    }
    if executable.contains('/') {
        return false;
    }
    std::env::var_os("PATH")
        .into_iter()
        .flat_map(|paths| std::env::split_paths(&paths).collect::<Vec<_>>())
        .map(|directory| directory.join(executable))
        .any(|candidate| is_executable_file(&candidate))
}

#[cfg(all(unix, not(target_os = "macos")))]
fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    std::fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn unescape_desktop_value(value: &str) -> String {
    value
        .replace("\\s", " ")
        .replace("\\n", "\n")
        .replace("\\t", "\t")
        .replace("\\\\", "\\")
}

#[cfg(all(unix, not(target_os = "macos")))]
pub(super) fn parse_exec(exec: &str) -> Vec<String> {
    shell_words::split(exec)
        .unwrap_or_default()
        .into_iter()
        .filter_map(|token| strip_desktop_field_codes(&token))
        .collect()
}

#[cfg(all(unix, not(target_os = "macos")))]
fn strip_desktop_field_codes(token: &str) -> Option<String> {
    let mut output = String::with_capacity(token.len());
    let mut chars = token.chars();
    while let Some(character) = chars.next() {
        if character != '%' {
            output.push(character);
            continue;
        }
        match chars.next() {
            Some('%') | None => output.push('%'),
            Some('f' | 'F' | 'u' | 'U' | 'd' | 'D' | 'n' | 'N' | 'i' | 'c' | 'k' | 'v' | 'm') => {}
            Some(other) => {
                output.push('%');
                output.push(other);
            }
        }
    }
    (!output.is_empty()).then_some(output)
}
