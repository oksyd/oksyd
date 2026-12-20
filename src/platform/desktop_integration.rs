//! Per-user desktop metadata used by host desktop portals.
//!
//! A Wayland application ID identifies a window, but it does not register a
//! host application. xdg-desktop-portal resolves host app IDs through the
//! desktop application database, so development builds need the same metadata
//! that a production package installs.

use std::{
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, bail};
use atomic_write_file::AtomicWriteFile;
use directories::BaseDirs;

const DESKTOP_FILE: &str = "io.oksyd.Oksyd.desktop";
const DESKTOP_TEMPLATE: &str = include_str!("../../resources/assets/io.oksyd.Oksyd.desktop");
const ICON_ASSETS: &[(&str, &[u8])] = &[
    (
        "scalable/apps/io.oksyd.Oksyd.svg",
        include_bytes!("../../resources/assets/io.oksyd.Oksyd.svg"),
    ),
    (
        "symbolic/apps/io.oksyd.Oksyd-symbolic.svg",
        include_bytes!("../../resources/assets/io.oksyd.Oksyd-symbolic.svg"),
    ),
    (
        "16x16/apps/io.oksyd.Oksyd.png",
        include_bytes!("../../resources/assets/hicolor/16x16/apps/io.oksyd.Oksyd.png"),
    ),
    (
        "24x24/apps/io.oksyd.Oksyd.png",
        include_bytes!("../../resources/assets/hicolor/24x24/apps/io.oksyd.Oksyd.png"),
    ),
    (
        "32x32/apps/io.oksyd.Oksyd.png",
        include_bytes!("../../resources/assets/hicolor/32x32/apps/io.oksyd.Oksyd.png"),
    ),
    (
        "48x48/apps/io.oksyd.Oksyd.png",
        include_bytes!("../../resources/assets/hicolor/48x48/apps/io.oksyd.Oksyd.png"),
    ),
    (
        "64x64/apps/io.oksyd.Oksyd.png",
        include_bytes!("../../resources/assets/hicolor/64x64/apps/io.oksyd.Oksyd.png"),
    ),
    (
        "128x128/apps/io.oksyd.Oksyd.png",
        include_bytes!("../../resources/assets/hicolor/128x128/apps/io.oksyd.Oksyd.png"),
    ),
    (
        "256x256/apps/io.oksyd.Oksyd.png",
        include_bytes!("../../resources/assets/hicolor/256x256/apps/io.oksyd.Oksyd.png"),
    ),
];

#[derive(Debug)]
pub struct Status {
    pub desktop_entry_path: PathBuf,
    pub icon_path: PathBuf,
    pub desktop_entry_current: bool,
    pub icon_current: bool,
}

impl Status {
    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.desktop_entry_current && self.icon_current
    }
}

/// Installs desktop metadata for the executable that is running this command.
///
/// Production packages should install the equivalent files as part of their
/// package transaction. This helper gives unpackaged development builds a
/// stable application identity without requiring root access.
///
/// # Errors
///
/// Returns an error when the executable or user data directory cannot be
/// resolved, or when either metadata file cannot be committed atomically.
pub fn install_for_current_build() -> Result<Status> {
    let executable = std::env::current_exe()
        .context("failed to determine the oksyd executable path")?
        .canonicalize()
        .context("failed to resolve the oksyd executable path")?;
    let paths = integration_paths()?;
    install(&paths, &executable)?;
    status_for(&paths, &desktop_entry(&executable)?)
}

/// Reports whether desktop metadata matches the executable running this
/// command.
///
/// # Errors
///
/// Returns an error when the executable or user data directory cannot be
/// resolved.
pub fn status() -> Result<Status> {
    let executable = std::env::current_exe()
        .context("failed to determine the oksyd executable path")?
        .canonicalize()
        .context("failed to resolve the oksyd executable path")?;
    installed_status(&executable, &integration_paths()?, Path::new("/usr/share"))
}

fn installed_status(executable: &Path, user: &IntegrationPaths, system: &Path) -> Result<Status> {
    // A per-user desktop entry shadows the Debian package, even if stale.
    if executable == Path::new("/usr/bin/oksyd") && !user.desktop_entry.try_exists()? {
        return status_for(&paths_under(system), DESKTOP_TEMPLATE);
    }
    status_for(user, &desktop_entry(executable)?)
}

struct IntegrationPaths {
    desktop_entry: PathBuf,
    icons: Vec<(PathBuf, &'static [u8])>,
}

fn integration_paths() -> Result<IntegrationPaths> {
    let base_dirs = BaseDirs::new().context("failed to determine the user data directory")?;
    Ok(paths_under(base_dirs.data_local_dir()))
}

fn paths_under(data_home: &Path) -> IntegrationPaths {
    let icon_root = data_home.join("icons").join("hicolor");
    IntegrationPaths {
        desktop_entry: data_home.join("applications").join(DESKTOP_FILE),
        icons: ICON_ASSETS
            .iter()
            .map(|(relative_path, contents)| (icon_root.join(relative_path), *contents))
            .collect(),
    }
}

fn install(paths: &IntegrationPaths, executable: &Path) -> Result<()> {
    write_atomic(&paths.desktop_entry, desktop_entry(executable)?.as_bytes())?;
    for (path, contents) in &paths.icons {
        write_atomic(path, contents)?;
    }
    Ok(())
}

fn status_for(paths: &IntegrationPaths, expected_desktop_entry: &str) -> Result<Status> {
    let icon_path = paths
        .icons
        .first()
        .map(|(path, _)| path.clone())
        .context("the oksyd icon suite is empty")?;
    Ok(Status {
        desktop_entry_path: paths.desktop_entry.clone(),
        icon_path,
        desktop_entry_current: fs::read_to_string(&paths.desktop_entry)
            .is_ok_and(|source| source == expected_desktop_entry),
        icon_current: paths
            .icons
            .iter()
            .all(|(path, expected)| fs::read(path).is_ok_and(|source| source == *expected)),
    })
}

fn desktop_entry(executable: &Path) -> Result<String> {
    let executable = quote_desktop_exec(executable)?;
    let mut output = String::with_capacity(DESKTOP_TEMPLATE.len() + executable.len() * 2);
    for line in DESKTOP_TEMPLATE.lines() {
        match line {
            "Exec=oksyd" => {
                output.push_str("Exec=");
                output.push_str(&executable);
            }
            "Exec=oksyd --launcher" => {
                output.push_str("Exec=");
                output.push_str(&executable);
                output.push_str(" --launcher");
            }
            _ => output.push_str(line),
        }
        output.push('\n');
    }
    Ok(output)
}

fn write_atomic(path: &Path, contents: &[u8]) -> Result<()> {
    let parent = path
        .parent()
        .context("the desktop integration path has no parent directory")?;
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "failed to create desktop metadata directory {}",
            parent.display()
        )
    })?;
    let mut file = AtomicWriteFile::options()
        .open(path)
        .with_context(|| format!("failed to open desktop metadata {}", path.display()))?;
    file.write_all(contents)
        .with_context(|| format!("failed to write desktop metadata {}", path.display()))?;
    file.commit()
        .with_context(|| format!("failed to commit desktop metadata {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o644))
        .with_context(|| format!("failed to set permissions on {}", path.display()))
}

pub(crate) fn quote_desktop_exec(path: &Path) -> Result<String> {
    let path = path
        .to_str()
        .context("the oksyd executable path is not valid UTF-8")?;
    if path.contains(['\n', '\r', '\0']) {
        bail!("the oksyd executable path contains invalid characters");
    }
    let mut quoted = String::with_capacity(path.len() + 2);
    quoted.push('"');
    for character in path.chars() {
        if matches!(character, '"' | '`' | '$' | '\\') {
            quoted.push('\\');
        }
        quoted.push(character);
    }
    quoted.push('"');
    Ok(quoted)
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{ICON_ASSETS, desktop_entry, quote_desktop_exec};

    #[test]
    fn packaged_entry_is_visible_unless_shadowed_by_a_user_install() {
        let dir = tempfile::tempdir().unwrap();
        let user = super::paths_under(&dir.path().join("user"));
        let system = dir.path().join("system");
        let package = super::paths_under(&system);
        let binary = Path::new("/usr/bin/oksyd");
        super::install(&package, binary).unwrap();
        std::fs::write(&package.desktop_entry, super::DESKTOP_TEMPLATE).unwrap();
        let status = super::installed_status(binary, &user, &system).unwrap();
        assert!(status.is_ready());
        assert_eq!(status.desktop_entry_path, package.desktop_entry);
        super::install(&user, Path::new("/opt/dev/oksyd")).unwrap();
        let shadowed = super::installed_status(binary, &user, &system).unwrap();
        assert!(!shadowed.is_ready());
        assert_eq!(shadowed.desktop_entry_path, user.desktop_entry);
    }

    #[test]
    fn icon_suite_covers_scalable_symbolic_and_common_raster_sizes() {
        let paths = ICON_ASSETS
            .iter()
            .map(|(path, _)| *path)
            .collect::<Vec<_>>();
        assert!(paths.contains(&"scalable/apps/io.oksyd.Oksyd.svg"));
        assert!(paths.contains(&"symbolic/apps/io.oksyd.Oksyd-symbolic.svg"));
        for size in [16, 24, 32, 48, 64, 128, 256] {
            let expected = format!("{size}x{size}/apps/io.oksyd.Oksyd.png");
            assert!(paths.contains(&expected.as_str()));
        }
    }

    #[test]
    fn desktop_entry_uses_the_current_executable_for_every_action() {
        let source = desktop_entry(Path::new("/opt/oksyd dev/oksyd")).unwrap();
        assert!(source.contains("Exec=\"/opt/oksyd dev/oksyd\"\n"));
        assert!(source.contains("Exec=\"/opt/oksyd dev/oksyd\" --launcher\n"));
        assert!(source.contains("Icon=io.oksyd.Oksyd\n"));
        assert!(source.contains("[Desktop Action Launcher]\n"));
        assert!(source.contains("Icon=system-search-symbolic\n"));
        assert!(source.contains("Name[de]=oksyd Produktivitätszentrale\n"));
        assert!(source.contains("Name[de]=Schnellstarter öffnen\n"));
        assert!(!source.contains("Exec=oksyd"));
    }

    #[test]
    fn quotes_desktop_exec_special_characters() {
        assert_eq!(
            quote_desktop_exec(Path::new(r#"/tmp/oksyd "$test"`"#)).unwrap(),
            r#""/tmp/oksyd \"\$test\"\`""#
        );
    }

    #[test]
    fn rejects_desktop_exec_newline() {
        assert!(quote_desktop_exec(Path::new("/tmp/oksyd\nbad")).is_err());
    }
}
