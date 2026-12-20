use std::{
    env, fs,
    io::Write,
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, anyhow, bail};
use atomic_write_file::AtomicWriteFile;
use directories::BaseDirs;
use serde::Serialize;

use super::{FIREFOX_EXTENSION_ID, NATIVE_HOST_NAME};

#[derive(Debug)]
pub struct IntegrationStatus {
    pub manifest_path: PathBuf,
    pub manifest_installed: bool,
    pub native_host_path: PathBuf,
    pub native_host_available: bool,
}

/// Installs the per-user Firefox Native Messaging manifest.
///
/// The Firefox add-on itself is signed and distributed separately; this
/// function only grants that fixed add-on ID access to the native host.
///
/// # Errors
///
/// Returns an error if the companion binary cannot be found or the manifest
/// cannot be atomically installed.
pub fn install_for_current_build() -> Result<IntegrationStatus> {
    let native_host_path = sibling_native_host()?;
    if !is_executable(&native_host_path) {
        bail!(
            "could not find an executable oksyd-native; run `cargo build --bins` first: {}",
            native_host_path.display()
        );
    }
    install(&native_host_path)?;
    status_for(&native_host_path)
}

/// Returns integration status for the current build layout.
///
/// # Errors
///
/// Returns an error if executable or home-directory discovery fails.
pub fn status() -> Result<IntegrationStatus> {
    status_for(&sibling_native_host()?)
}

fn status_for(native_host_path: &Path) -> Result<IntegrationStatus> {
    let manifest_path = manifest_path()?;
    let resolved_host_path = native_host_path
        .canonicalize()
        .unwrap_or_else(|_| native_host_path.to_path_buf());
    Ok(IntegrationStatus {
        manifest_installed: manifest_points_to(&manifest_path, &resolved_host_path),
        native_host_available: is_executable(&resolved_host_path),
        manifest_path,
        native_host_path: resolved_host_path,
    })
}

fn install(native_host_path: &Path) -> Result<()> {
    let native_host_path = native_host_path.canonicalize().with_context(|| {
        format!(
            "failed to resolve Native Messaging host {}",
            native_host_path.display()
        )
    })?;
    let manifest_path = manifest_path()?;
    let parent = manifest_path
        .parent()
        .ok_or_else(|| anyhow!("the Native Messaging manifest path has no parent directory"))?;
    fs::create_dir_all(parent).with_context(|| {
        format!(
            "failed to create Firefox Native Messaging directory {}",
            parent.display()
        )
    })?;

    let manifest = NativeManifest {
        name: NATIVE_HOST_NAME,
        description: "oksyd Passkey provider for Firefox",
        path: &native_host_path,
        kind: "stdio",
        allowed_extensions: [FIREFOX_EXTENSION_ID],
    };
    let bytes = serde_json::to_vec_pretty(&manifest)
        .context("failed to encode the Firefox Native Messaging manifest")?;
    let mut file = AtomicWriteFile::options()
        .open(&manifest_path)
        .with_context(|| {
            format!(
                "failed to open Firefox Native Messaging manifest {}",
                manifest_path.display()
            )
        })?;
    file.write_all(&bytes)
        .context("failed to write the Firefox Native Messaging manifest")?;
    file.commit()
        .context("failed to commit the Firefox Native Messaging manifest")
}

fn sibling_native_host() -> Result<PathBuf> {
    let executable = env::current_exe().context("failed to determine the oksyd executable path")?;
    let parent = executable
        .parent()
        .ok_or_else(|| anyhow!("the oksyd executable path has no parent directory"))?;
    Ok(parent.join(format!("oksyd-native{}", env::consts::EXE_SUFFIX)))
}

fn manifest_path() -> Result<PathBuf> {
    let base =
        BaseDirs::new().ok_or_else(|| anyhow!("failed to determine the user home directory"))?;
    Ok(base
        .home_dir()
        .join(".mozilla/native-messaging-hosts")
        .join(format!("{NATIVE_HOST_NAME}.json")))
}

fn manifest_points_to(manifest_path: &Path, native_host_path: &Path) -> bool {
    let Ok(bytes) = fs::read(manifest_path) else {
        return false;
    };
    let Ok(manifest) = serde_json::from_slice::<InstalledManifest>(&bytes) else {
        return false;
    };
    manifest.name == NATIVE_HOST_NAME
        && manifest.allowed_extensions == [FIREFOX_EXTENSION_ID]
        && Path::new(&manifest.path) == native_host_path
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;

    fs::metadata(path)
        .is_ok_and(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

#[derive(Serialize)]
struct NativeManifest<'a> {
    name: &'a str,
    description: &'a str,
    path: &'a Path,
    #[serde(rename = "type")]
    kind: &'a str,
    allowed_extensions: [&'a str; 1],
}

#[derive(serde::Deserialize)]
struct InstalledManifest {
    name: String,
    path: String,
    allowed_extensions: Vec<String>,
}

#[cfg(test)]
mod tests {
    use super::{FIREFOX_EXTENSION_ID, NATIVE_HOST_NAME, NativeManifest};

    #[test]
    fn native_manifest_uses_fixed_extension_identity() {
        let manifest = NativeManifest {
            name: NATIVE_HOST_NAME,
            description: "test",
            path: std::path::Path::new("/usr/lib/oksyd/oksyd-native"),
            kind: "stdio",
            allowed_extensions: [FIREFOX_EXTENSION_ID],
        };
        let value = serde_json::to_value(manifest).unwrap();
        assert_eq!(value["name"], "io.oksyd.passkeys");
        assert_eq!(value["type"], "stdio");
        assert_eq!(value["allowed_extensions"][0], "passkeys@oksyd.io");
    }
}
