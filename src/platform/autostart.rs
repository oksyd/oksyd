use std::{fs, io::Write, os::unix::fs::PermissionsExt, path::PathBuf};

use anyhow::{Context, Result};
use atomic_write_file::AtomicWriteFile;
use directories::BaseDirs;

use super::desktop_integration::quote_desktop_exec;

const AUTOSTART_FILE: &str = "io.oksyd.Oksyd.desktop";

/// Returns whether the per-user Ubuntu autostart entry exists.
///
/// # Errors
///
/// Returns an error when the user's configuration directory cannot be resolved.
pub fn is_enabled() -> Result<bool> {
    Ok(autostart_path()?.is_file())
}

/// Enables or disables background startup for the current executable.
///
/// # Errors
///
/// Returns an error when the autostart directory or desktop entry cannot be
/// created, updated, or removed.
pub fn set_enabled(enabled: bool) -> Result<()> {
    let path = autostart_path()?;
    if !enabled {
        match fs::remove_file(&path) {
            Ok(()) => return Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(error) => {
                return Err(error).with_context(|| format!("failed to remove {}", path.display()));
            }
        }
    }

    let executable =
        std::env::current_exe().context("failed to determine the oksyd executable path")?;
    let source = autostart_entry(&executable)?;

    let parent = path
        .parent()
        .context("the autostart entry path has no parent directory")?;
    fs::create_dir_all(parent)
        .with_context(|| format!("failed to create autostart directory {}", parent.display()))?;
    let mut file = AtomicWriteFile::options()
        .open(&path)
        .with_context(|| format!("failed to open autostart entry {}", path.display()))?;
    file.write_all(source.as_bytes())
        .with_context(|| format!("failed to write autostart entry {}", path.display()))?;
    file.commit()
        .with_context(|| format!("failed to commit autostart entry {}", path.display()))?;
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644))
        .with_context(|| format!("failed to set permissions on {}", path.display()))
}

fn autostart_entry(executable: &std::path::Path) -> Result<String> {
    let exec = quote_desktop_exec(executable)?;
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Version=1.0\n\
         Name=oksyd\n\
         Name[zh_CN]=oksyd 效率工作台\n\
         Name[de]=oksyd Produktivitätszentrale\n\
         Comment=Start oksyd in the background\n\
         Comment[zh_CN]=在后台启动 oksyd\n\
         Comment[de]=oksyd im Hintergrund starten\n\
         Exec={exec} --background\n\
         Icon=io.oksyd.Oksyd\n\
         Terminal=false\n\
         NoDisplay=true\n\
         X-GNOME-Autostart-enabled=true\n"
    ))
}

fn autostart_path() -> Result<PathBuf> {
    let base_dirs =
        BaseDirs::new().context("failed to determine the user configuration directory")?;
    Ok(base_dirs
        .config_dir()
        .join("autostart")
        .join(AUTOSTART_FILE))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::{autostart_entry, quote_desktop_exec};

    #[test]
    fn autostart_entry_contains_german_desktop_metadata() {
        let source = autostart_entry(Path::new("/opt/oksyd")).unwrap();
        assert!(source.contains("Name[de]=oksyd Produktivitätszentrale\n"));
        assert!(source.contains("Comment[de]=oksyd im Hintergrund starten\n"));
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
