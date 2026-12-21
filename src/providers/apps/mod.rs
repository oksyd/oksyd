#[cfg(all(unix, not(target_os = "macos")))]
mod desktop_entry;
#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
mod launch;

#[cfg(any(windows, all(unix, not(target_os = "macos"))))]
use std::collections::HashSet;
use std::path::PathBuf;
#[cfg(windows)]
use std::process::Command;

use crate::matching::SearchText;
use anyhow::Result;
#[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
use anyhow::bail;
#[cfg(windows)]
use anyhow::{Context, bail};
#[cfg(all(unix, not(target_os = "macos")))]
use directories::BaseDirs;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Application {
    pub id: String,
    pub name: String,
    pub description: String,
    pub keywords: Vec<String>,
    pub icon_path: Option<PathBuf>,
    icon_name: Option<String>,
    icon_fallback_path: Option<PathBuf>,
    actions: Vec<ApplicationAction>,
    alias: Option<String>,
    custom_keywords: Vec<String>,
    hidden: bool,
    launch_target: LaunchTarget,
    search_key: SearchText,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApplicationAction {
    pub id: String,
    pub name: String,
    command: Vec<String>,
    visible: bool,
    preferred: bool,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApplicationSource {
    User,
    System,
    Flatpak,
    Snap,
    Other,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LaunchTarget {
    #[cfg(all(unix, not(target_os = "macos")))]
    DesktopFile {
        path: std::path::PathBuf,
        fallback_exec: Vec<String>,
    },
    #[cfg(windows)]
    WindowsApp { app_id: String },
}

impl Application {
    #[must_use]
    pub fn display_name(&self) -> &str {
        self.alias.as_deref().unwrap_or(&self.name)
    }

    fn build_search_key(
        name: &str,
        description: &str,
        keywords: &[String],
        alias: Option<&str>,
        custom: &[String],
    ) -> SearchText {
        let terms = alias
            .into_iter()
            .chain([name, description])
            .chain(keywords.iter().chain(custom).map(String::as_str))
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>();
        SearchText::new(&terms.join(" "))
    }

    pub(crate) fn search_key(&self) -> &SearchText {
        &self.search_key
    }

    #[must_use]
    pub fn alias(&self) -> Option<&str> {
        self.alias.as_deref()
    }

    #[must_use]
    pub fn custom_keywords(&self) -> &[String] {
        &self.custom_keywords
    }

    #[must_use]
    pub const fn is_hidden(&self) -> bool {
        self.hidden
    }

    pub fn apply_customization(
        &mut self,
        alias: Option<String>,
        keywords: Vec<String>,
        hidden: bool,
        hidden_actions: &[String],
        preferred_action: Option<&str>,
    ) {
        if self.alias != alias || self.custom_keywords != keywords {
            self.search_key = Self::build_search_key(
                &self.name,
                &self.description,
                &self.keywords,
                alias.as_deref(),
                &keywords,
            );
            self.alias = alias;
            self.custom_keywords = keywords;
        }
        self.hidden = hidden;
        for action in &mut self.actions {
            action.visible = !hidden_actions.iter().any(|hidden| hidden == &action.id);
            action.preferred = preferred_action == Some(action.id.as_str()) && action.visible;
        }
    }

    #[must_use]
    pub fn actions(&self) -> &[ApplicationAction] {
        &self.actions
    }

    pub fn available_actions(&self) -> impl Iterator<Item = &ApplicationAction> {
        self.actions
            .iter()
            .filter(|action| action.visible && action.preferred)
            .chain(
                self.actions
                    .iter()
                    .filter(|action| action.visible && !action.preferred),
            )
    }

    #[must_use]
    pub const fn action_visible(action: &ApplicationAction) -> bool {
        action.visible
    }

    #[must_use]
    pub const fn action_preferred(action: &ApplicationAction) -> bool {
        action.preferred
    }

    #[must_use]
    pub fn icon_name(&self) -> Option<&str> {
        self.icon_name.as_deref()
    }

    #[must_use]
    pub fn source(&self) -> ApplicationSource {
        let Some(path) = self.source_path() else {
            return ApplicationSource::Other;
        };
        let text = path.to_string_lossy();
        if text.contains("/flatpak/") {
            ApplicationSource::Flatpak
        } else if text.contains("/snapd/") {
            ApplicationSource::Snap
        } else if text.contains("/.local/") {
            ApplicationSource::User
        } else if text.starts_with("/usr/") || text.starts_with("/var/") {
            ApplicationSource::System
        } else {
            ApplicationSource::Other
        }
    }

    /// Returns the desktop metadata backing this application when the current
    /// platform exposes a file-based application entry.
    #[must_use]
    pub fn source_path(&self) -> Option<&std::path::Path> {
        match &self.launch_target {
            #[cfg(all(unix, not(target_os = "macos")))]
            LaunchTarget::DesktopFile { path, .. } => Some(path),
            #[cfg(windows)]
            LaunchTarget::WindowsApp { .. } => None,
        }
    }

    /// Starts the application without passing the launcher query through a shell.
    ///
    /// # Errors
    ///
    /// Returns an error when the operating system rejects the launch request or
    /// the application entry no longer points to an executable target.
    pub fn launch(&self) -> Result<()> {
        match &self.launch_target {
            #[cfg(all(unix, not(target_os = "macos")))]
            LaunchTarget::DesktopFile {
                path,
                fallback_exec,
            } => launch::launch_desktop_file(path, fallback_exec),
            #[cfg(windows)]
            LaunchTarget::WindowsApp { app_id } => launch::launch_windows_app(app_id),
        }
    }

    /// Starts an action explicitly declared by the application's desktop
    /// metadata without passing it through a shell.
    ///
    /// # Errors
    ///
    /// Returns an error when the action disappeared or its executable cannot
    /// be started.
    pub fn launch_action(&self, action_id: &str) -> Result<()> {
        let action = self
            .available_actions()
            .find(|action| action.id == action_id)
            .ok_or_else(|| anyhow::anyhow!("the application action no longer exists"))?;
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            launch::launch_arguments(&action.command)
        }
        #[cfg(not(all(unix, not(target_os = "macos"))))]
        {
            let _ = action;
            anyhow::bail!("application actions are not supported on this platform")
        }
    }
}

/// Discovers launchable applications exposed by the current desktop.
///
/// # Errors
///
/// Returns an error when the platform application catalog cannot be enumerated
/// or decoded.
pub fn discover() -> Result<Vec<Application>> {
    discover_platform_apps()
}

#[cfg(all(unix, not(target_os = "macos")))]
#[must_use]
pub fn application_directories() -> Vec<PathBuf> {
    let mut directories = Vec::new();
    let mut seen = HashSet::new();
    let mut push = |path: PathBuf| {
        if seen.insert(path.clone()) {
            directories.push(path);
        }
    };

    if let Ok(data_home) = std::env::var("XDG_DATA_HOME") {
        push(PathBuf::from(data_home).join("applications"));
    } else if let Some(base_dirs) = BaseDirs::new() {
        push(base_dirs.home_dir().join(".local/share/applications"));
    }
    if let Some(base_dirs) = BaseDirs::new() {
        push(
            base_dirs
                .home_dir()
                .join(".local/share/flatpak/exports/share/applications"),
        );
    }

    let data_dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    for data_dir in std::env::split_paths(&data_dirs) {
        push(data_dir.join("applications"));
    }
    push(PathBuf::from("/var/lib/flatpak/exports/share/applications"));
    push(PathBuf::from("/var/lib/snapd/desktop/applications"));
    directories
}

#[cfg(all(unix, not(target_os = "macos")))]
#[allow(clippy::unnecessary_wraps)]
fn discover_platform_apps() -> Result<Vec<Application>> {
    use walkdir::WalkDir;

    let mut apps = Vec::new();
    let mut seen_ids = HashSet::new();
    for directory in application_directories() {
        if !directory.is_dir() {
            continue;
        }
        for entry in WalkDir::new(directory)
            .follow_links(false)
            .into_iter()
            .filter_map(Result::ok)
            .filter(|entry| {
                desktop_entry::is_regular_file_or_symlink(entry.path(), entry.file_type())
                    && entry.path().extension().is_some_and(|ext| ext == "desktop")
            })
        {
            let Some(app) = desktop_entry::parse_desktop_file(entry.path()) else {
                continue;
            };
            if seen_ids.insert(app.id.clone()) {
                apps.push(app);
            }
        }
    }

    desktop_entry::resolve_icon_paths(&mut apps);
    apps.sort_by_cached_key(|app| app.name.to_lowercase());
    Ok(apps)
}

#[cfg(windows)]
fn discover_platform_apps() -> Result<Vec<Application>> {
    use std::os::windows::process::CommandExt;

    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let output = Command::new("powershell.exe")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "Get-StartApps | Select-Object Name,AppID | ConvertTo-Json -Compress",
        ])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .context("failed to enumerate Windows Start menu applications")?;
    if !output.status.success() {
        bail!(
            "Windows application enumeration failed: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }

    let value: serde_json::Value = serde_json::from_slice(&output.stdout)
        .context("the Windows application list is not valid JSON")?;
    let values = match value {
        serde_json::Value::Array(items) => items,
        serde_json::Value::Object(_) => vec![value],
        _ => Vec::new(),
    };

    let mut seen = HashSet::new();
    let mut apps = values
        .into_iter()
        .filter_map(|value| {
            let name = value.get("Name")?.as_str()?.trim().to_owned();
            let app_id = value.get("AppID")?.as_str()?.trim().to_owned();
            if name.is_empty() || app_id.is_empty() || !seen.insert(app_id.clone()) {
                return None;
            }
            Some(Application {
                id: format!("win:{app_id}"),
                search_key: Application::build_search_key(&name, "Windows", &[], None, &[]),
                name,
                description: "Windows".into(),
                keywords: Vec::new(),
                icon_path: None,
                icon_name: None,
                icon_fallback_path: None,
                actions: Vec::new(),
                alias: None,
                custom_keywords: Vec::new(),
                hidden: false,
                launch_target: LaunchTarget::WindowsApp { app_id },
            })
        })
        .collect::<Vec<_>>();
    apps.sort_by_cached_key(|app| app.name.to_lowercase());
    Ok(apps)
}

#[cfg(not(any(windows, all(unix, not(target_os = "macos")))))]
fn discover_platform_apps() -> Result<Vec<Application>> {
    bail!("application discovery is not supported on this operating system")
}

#[cfg(test)]
mod tests {
    #[cfg(all(unix, not(target_os = "macos")))]
    use super::{
        LaunchTarget,
        desktop_entry::{
            desktop_environment_allows, has_supported_icon_extension, icon_candidate_score,
            icon_stem, is_regular_file_or_symlink, is_usable_icon_file, localized_desktop_value,
            parse_desktop_source, parse_exec, try_exec_is_available,
        },
        launch::configure_desktop_command,
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn search_key_tracks_alias_and_keyword_replacements() {
        let mut app = parse_desktop_source(
            std::path::Path::new("sample.desktop"),
            "[Desktop Entry]\nType=Application\nName=Editor\nExec=sample\nKeywords=workspace;",
        )
        .unwrap();
        let matches = |app: &super::Application, query: &str| {
            crate::matching::SearchText::new(query)
                .score(app.search_key())
                .is_some()
        };
        assert!(matches(&app, "workspace"));
        assert!(!matches(&app, "pencil"));
        app.apply_customization(
            Some("Pencil".into()),
            vec!["drafts".into()],
            false,
            &[],
            None,
        );
        assert!(matches(&app, "pencil"));
        assert!(matches(&app, "drafts"));
        assert!(matches(&app, "editor"));
        app.apply_customization(None, Vec::new(), false, &[], None);
        assert!(!matches(&app, "pencil"));
        assert!(!matches(&app, "drafts"));
        assert!(matches(&app, "workspace"));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn parses_visible_desktop_entry_and_removes_field_codes() {
        let source = r"
[Desktop Entry]
Type=Application
Name=Code
Comment=Editor
Keywords=editor;rust;
Icon=com.visualstudio.code
Exec=/usr/bin/code --new-window %F
Actions=NewWindow;

[Desktop Action NewWindow]
Name=New Window
Exec=/usr/bin/code --new-window
";
        let app = parse_desktop_source(std::path::Path::new("code.desktop"), source).unwrap();
        assert_eq!(app.name, "Code");
        assert_eq!(app.keywords, ["editor", "rust"]);
        assert_eq!(app.icon_name.as_deref(), Some("com.visualstudio.code"));
        assert_eq!(app.actions.len(), 1);
        assert_eq!(app.actions[0].name, "New Window");
        assert_eq!(app.actions[0].command, ["/usr/bin/code", "--new-window"]);
        match app.launch_target {
            LaunchTarget::DesktopFile { fallback_exec, .. } => {
                assert_eq!(fallback_exec, ["/usr/bin/code", "--new-window"]);
            }
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn resolves_localized_desktop_fields_with_fallbacks() {
        let fields = std::collections::HashMap::from([
            ("Name".to_owned(), "Files".to_owned()),
            ("Name[zh]".to_owned(), "文件".to_owned()),
            ("Name[zh_CN]".to_owned(), "文件管理器".to_owned()),
        ]);
        assert_eq!(
            localized_desktop_value(&fields, "Name", "zh_CN.UTF-8").map(String::as_str),
            Some("文件管理器")
        );
        assert_eq!(
            localized_desktop_value(&fields, "Name", "zh_HK.UTF-8").map(String::as_str),
            Some("文件")
        );
        assert_eq!(
            localized_desktop_value(&fields, "Name", "de_DE.UTF-8").map(String::as_str),
            Some("Files")
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn ignores_hidden_desktop_entry() {
        let source = "[Desktop Entry]\nType=Application\nName=Hidden\nHidden=true\nExec=hidden";
        assert!(parse_desktop_source(std::path::Path::new("hidden.desktop"), source).is_none());
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn respects_desktop_visibility_lists() {
        let only_gnome =
            std::collections::HashMap::from([("OnlyShowIn".to_owned(), "GNOME;Unity;".to_owned())]);
        assert!(desktop_environment_allows(
            &only_gnome,
            Some("ubuntu:GNOME")
        ));
        assert!(!desktop_environment_allows(&only_gnome, Some("KDE")));
        assert!(!desktop_environment_allows(&only_gnome, None));

        let not_gnome =
            std::collections::HashMap::from([("NotShowIn".to_owned(), "GNOME;".to_owned())]);
        assert!(!desktop_environment_allows(&not_gnome, Some("GNOME")));
        assert!(desktop_environment_allows(&not_gnome, Some("KDE")));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn rejects_unavailable_try_exec_and_unsafe_terminal_fallback() {
        assert!(try_exec_is_available("/bin/sh"));
        assert!(!try_exec_is_available("/definitely/missing/oksyd"));

        let source =
            "[Desktop Entry]\nType=Application\nName=Terminal task\nTerminal=true\nExec=/bin/sh";
        let app = parse_desktop_source(std::path::Path::new("terminal.desktop"), source).unwrap();
        match app.launch_target {
            LaunchTarget::DesktopFile { fallback_exec, .. } => {
                assert_eq!(fallback_exec.len(), 0);
            }
        }
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn preserves_literal_percent() {
        assert_eq!(parse_exec("demo --value=100%%"), ["demo", "--value=100%"]);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn prefers_scalable_or_large_colored_icons() {
        let scalable = icon_candidate_score(
            std::path::Path::new("/usr/share/icons/hicolor/scalable/apps/demo.svg"),
            0,
        );
        let large = icon_candidate_score(
            std::path::Path::new("/usr/share/icons/hicolor/256x256/apps/demo.png"),
            0,
        );
        let symbolic = icon_candidate_score(
            std::path::Path::new("/usr/share/icons/hicolor/scalable/apps/demo-symbolic.svg"),
            0,
        );
        assert!(scalable > large);
        assert!(large > symbolic);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn malformed_icon_sizes_cannot_overflow_the_symbolic_score() {
        use std::path::Path;

        let malformed = Path::new("hicolor/-2147483648x16/apps/demo-symbolic.png");
        let unknown = Path::new("hicolor/unknown/apps/demo-symbolic.png");
        assert_eq!(
            icon_candidate_score(malformed, 1),
            icon_candidate_score(unknown, 1)
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn recognizes_runtime_icon_formats() {
        assert!(has_supported_icon_extension(std::path::Path::new(
            "demo.svg"
        )));
        assert!(has_supported_icon_extension(std::path::Path::new(
            "demo.PNG"
        )));
        assert!(has_supported_icon_extension(std::path::Path::new(
            "demo.ico"
        )));
        assert!(!has_supported_icon_extension(std::path::Path::new(
            "demo.xpm"
        )));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn rejects_empty_icon_candidates() {
        let directory = tempfile::tempdir().unwrap();
        let empty = directory.path().join("empty.svg");
        let populated = directory.path().join("populated.svg");
        std::fs::write(&empty, []).unwrap();
        std::fs::write(&populated, r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#).unwrap();

        assert!(!is_usable_icon_file(&empty));
        assert!(is_usable_icon_file(&populated));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn falls_back_to_an_icon_next_to_an_absolute_executable() {
        let directory = tempfile::tempdir().unwrap();
        let executable = directory.path().join("bin/datagrip");
        let bundled_icon = directory.path().join("bin/datagrip.svg");
        let empty_cached_icon = directory.path().join("icons/cached.svg");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        std::fs::create_dir_all(empty_cached_icon.parent().unwrap()).unwrap();
        std::fs::write(
            &bundled_icon,
            r#"<svg xmlns="http://www.w3.org/2000/svg"/>"#,
        )
        .unwrap();
        std::fs::write(&empty_cached_icon, []).unwrap();
        let source = format!(
            "[Desktop Entry]\nType=Application\nName=DataGrip\nExec=\"{}\" %u\nIcon=cached\nX-Icon-Path={}\n",
            executable.display(),
            empty_cached_icon.display(),
        );

        let mut apps = vec![
            parse_desktop_source(&directory.path().join("datagrip.desktop"), &source).unwrap(),
        ];
        super::desktop_entry::resolve_icon_paths(&mut apps);
        let app = &apps[0];

        assert_eq!(app.icon_path.as_deref(), Some(bundled_icon.as_path()));
        assert_eq!(app.icon_name.as_deref(), Some("cached"));
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn preserves_dotted_freedesktop_icon_names() {
        assert_eq!(icon_stem("com.zedock.zedock"), "com.zedock.zedock");
        assert_eq!(icon_stem("com.zedock.zedock.svg"), "com.zedock.zedock");
        assert_eq!(
            icon_stem("/usr/share/pixmaps/com.zedock.zedock.PNG"),
            "com.zedock.zedock"
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn accepts_file_symlinks_without_following_directory_symlinks() {
        use std::os::unix::fs::symlink;

        let root = std::env::temp_dir().join(format!("oksyd-icon-link-{}", uuid::Uuid::new_v4()));
        let target = root.join("org.fcitx.Fcitx5.svg");
        let file_link = root.join("fcitx.svg");
        let directory = root.join("theme");
        let directory_link = root.join("theme-link");
        std::fs::create_dir_all(&directory).unwrap();
        std::fs::write(&target, "<svg xmlns=\"http://www.w3.org/2000/svg\"/>").unwrap();
        symlink(&target, &file_link).unwrap();
        symlink(&directory, &directory_link).unwrap();

        let file_type = std::fs::symlink_metadata(&file_link).unwrap().file_type();
        assert!(is_regular_file_or_symlink(&file_link, file_type));
        let directory_type = std::fs::symlink_metadata(&directory_link)
            .unwrap()
            .file_type();
        assert!(!is_regular_file_or_symlink(&directory_link, directory_type));

        std::fs::remove_dir_all(root).unwrap();
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[test]
    fn desktop_commands_do_not_inherit_standard_streams() {
        let _process_boundary = crate::process_boundary_test_guard();
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "printf stdout-noise; printf stderr-noise >&2"]);
        configure_desktop_command(&mut command);

        let output = command.output().unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout.as_slice(), b"");
        assert_eq!(output.stderr.as_slice(), b"");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn desktop_commands_run_in_an_independent_process_group() {
        let _process_boundary = crate::process_boundary_test_guard();
        let mut command = std::process::Command::new("sh");
        command.args(["-c", "test \"$(ps -o pgid= -p $$ | tr -d ' ')\" = \"$$\""]);
        configure_desktop_command(&mut command);

        assert!(command.status().unwrap().success());
    }
}
