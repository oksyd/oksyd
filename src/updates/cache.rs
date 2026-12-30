//! A single, replaceable installer. Only the release metadata is authoritative;
//! a cache hit always requires a fresh hash of the file.

use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
};

use anyhow::{Context, Result, ensure};
use atomic_write_file::AtomicWriteFile;
use directories::ProjectDirs;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};

use super::{CancellationToken, DownloadProgress, Failure, Package};

pub(super) fn path() -> Result<PathBuf> {
    let dirs = ProjectDirs::from("io", "oksyd", "oksyd").context("no cache directory")?;
    path_in(dirs.cache_dir())
}

fn path_in(root: &Path) -> Result<PathBuf> {
    let updates = root.join("updates");
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    for directory in [root, &updates] {
        builder.create(directory)?;
        #[cfg(not(target_os = "linux"))]
        ensure!(
            directory.symlink_metadata()?.is_dir(),
            "invalid update cache directory"
        );
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
            let handle = fs::File::options()
                .read(true)
                .custom_flags((OFlags::DIRECTORY | OFlags::NOFOLLOW).bits().cast_signed())
                .open(directory)?;
            let metadata = handle.metadata()?;
            ensure!(
                metadata.uid() == rustix::process::geteuid().as_raw(),
                "unsafe update cache directory permissions"
            );
            if metadata.mode() & 0o077 != 0 {
                // Older versions created both app-owned directories with the
                // user's umask. Only tighten permissions on the opened handle.
                handle.set_permissions(fs::Permissions::from_mode(0o700))?;
            }
        }
    }
    Ok(updates.join("oksyd_amd64.deb"))
}

impl Package {
    pub(super) fn cached(&self, path: &Path, cancellation: &CancellationToken) -> Result<bool> {
        self.verify_into(path, cancellation, std::io::sink())
    }

    /// Hand the system installer a private snapshot of exactly the bytes
    /// verified here. Replacing or evicting the cache cannot affect its input.
    pub(super) fn stage(&self, path: &Path) -> Result<tempfile::TempPath> {
        let directory = path.parent().context("missing update cache directory")?;
        let mut copy = tempfile::Builder::new()
            .prefix("oksyd-")
            .suffix(".deb")
            .tempfile_in(directory)?;
        ensure!(
            self.verify_into(path, &CancellationToken::new(), copy.as_file_mut())?,
            "the downloaded installer is missing or no longer valid"
        );
        let mut permissions = copy.as_file().metadata()?.permissions();
        permissions.set_readonly(true);
        copy.as_file().set_permissions(permissions)?;
        Ok(copy.into_temp_path())
    }

    fn verify_into(
        &self,
        path: &Path,
        cancellation: &CancellationToken,
        mut destination: impl Write,
    ) -> Result<bool> {
        ensure!(!cancellation.is_cancelled(), "download cancelled");
        let mut options = fs::File::options();
        options.read(true);
        #[cfg(target_os = "linux")]
        {
            use rustix::fs::OFlags;
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags((OFlags::NOFOLLOW | OFlags::NONBLOCK).bits().cast_signed());
        }
        let mut input = match options.open(path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error).context("failed to open the cached installer"),
        };
        let metadata = input.metadata()?;
        ensure!(metadata.is_file(), "expected a regular installer file");
        #[cfg(target_os = "linux")]
        {
            use std::os::unix::fs::MetadataExt;
            ensure!(
                metadata.uid() == rustix::process::geteuid().as_raw() && metadata.nlink() == 1,
                "invalid installer owner or link count"
            );
            if metadata.mode() & 0o077 != 0 {
                return Ok(false);
            }
        }
        if metadata.len() != self.size {
            return Ok(false);
        }
        let mut hash = Sha256::new();
        let mut total = 0;
        let mut buffer = [0; 16 * 1024];
        loop {
            ensure!(!cancellation.is_cancelled(), "download cancelled");
            let n = input.read(&mut buffer)?;
            if n == 0 {
                break;
            }
            total += n as u64;
            if total > self.size {
                return Ok(false);
            }
            hash.update(&buffer[..n]);
            destination.write_all(&buffer[..n])?;
        }
        Ok(total == self.size && <[u8; 32]>::from(hash.finalize()) == self.sha256)
    }

    pub(super) async fn store(
        &self,
        mut reader: impl AsyncRead + Unpin,
        path: &Path,
        cancellation: &CancellationToken,
        mut progress: impl FnMut(DownloadProgress) -> Result<()>,
    ) -> Result<()> {
        let mut options = AtomicWriteFile::options();
        #[cfg(unix)]
        {
            use atomic_write_file::unix::OpenOptionsExt as AtomicOpenOptionsExt;
            use std::os::unix::fs::OpenOptionsExt;
            options
                .preserve_mode(false)
                .preserve_owner(false)
                .mode(0o600);
        }
        let mut output = options.open(path).context(Failure::Cache("open"))?;
        let mut hash = Sha256::new();
        let mut total = 0;
        let mut percent = None;
        progress(DownloadProgress::Received(0))?;
        let mut buffer = vec![0; 16 * 1024];
        loop {
            ensure!(!cancellation.is_cancelled(), "download cancelled");
            let n = reader
                .read(&mut buffer)
                .await
                .map_err(|error| Failure::Interrupted {
                    received: total,
                    kind: error.kind(),
                })?;
            if n == 0 {
                break;
            }
            total += n as u64;
            ensure!(
                total <= self.size,
                Failure::Size {
                    received: total,
                    expected: self.size
                }
            );
            hash.update(&buffer[..n]);
            output
                .write_all(&buffer[..n])
                .context(Failure::Cache("write"))?;
            let next = total * 100 / self.size;
            if Some(next) != percent {
                percent = Some(next);
                progress(DownloadProgress::Received(total))?;
            }
        }
        ensure!(
            total == self.size,
            Failure::Size {
                received: total,
                expected: self.size
            }
        );
        progress(DownloadProgress::Verifying)?;
        ensure!(
            <[u8; 32]>::from(hash.finalize()) == self.sha256,
            Failure::Checksum
        );
        ensure!(!cancellation.is_cancelled(), "download cancelled");
        output.commit().context(Failure::Cache("commit"))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::updates::run;

    fn package() -> Package {
        Package {
            name: "payload.deb".into(),
            size: 4,
            sha256: Sha256::digest(b"good").into(),
        }
    }

    #[test]
    fn download_reports_partial_byte_counts_before_verification() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = path_in(dir.path())?;
        let payload = vec![0x21; 64 * 1024];
        let package = Package {
            name: "payload.deb".into(),
            size: payload.len() as u64,
            sha256: Sha256::digest(&payload).into(),
        };
        let mut events = Vec::new();
        run(
            package.store(&payload[..], &file, &CancellationToken::new(), |event| {
                events.push(event);
                Ok(())
            }),
        )?;
        assert_eq!(events.pop(), Some(DownloadProgress::Verifying));
        assert_eq!(events.first(), Some(&DownloadProgress::Received(0)));
        assert_eq!(
            events.last(),
            Some(&DownloadProgress::Received(package.size))
        );
        assert!(events.len() > 2);
        assert!(events.windows(2).all(|pair| matches!(pair,
            [DownloadProgress::Received(a), DownloadProgress::Received(b)] if a < b
        )));
        Ok(())
    }

    #[test]
    fn only_an_intact_completed_download_replaces_the_cache() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = path_in(dir.path())?;
        let package = package();
        let token = CancellationToken::new();
        assert!(!package.cached(&file, &token)?);
        fs::write(&file, b"old")?;
        for input in ["bad!", "go", "good!"] {
            assert!(run(package.store(input.as_bytes(), &file, &token, |_| Ok(()))).is_err());
            assert_eq!(fs::read(&file)?, b"old");
        }
        let cancel = CancellationToken::new();
        assert!(
            run(package.store(&b"good"[..], &file, &cancel, |_| {
                cancel.cancel();
                Ok(())
            }))
            .is_err()
        );
        assert!(
            run(package.store(&b"good"[..], &file, &token, |_| anyhow::bail!("cancelled")))
                .is_err()
        );
        assert_eq!(fs::read(&file)?, b"old");
        let mut progress = Vec::new();
        run(package.store(&b"good"[..], &file, &token, |event| {
            progress.push(event);
            Ok(())
        }))?;
        assert_eq!(
            progress,
            [
                DownloadProgress::Received(0),
                DownloadProgress::Received(4),
                DownloadProgress::Verifying,
            ]
        );
        assert_eq!(fs::read(&file)?, b"good");
        assert!(package.cached(&file, &token)?);
        assert!(package.cached(&file, &cancel).is_err());
        for content in ["evil", "goo", "good!"] {
            fs::write(&file, content)?;
            assert!(!package.cached(&file, &token)?);
        }
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn installer_gets_an_independent_read_only_verified_snapshot() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = path_in(dir.path())?;
        let package = package();
        let token = CancellationToken::new();
        run(package.store(&b"good"[..], &path, &token, |_| Ok(())))?;
        let staged = package.stage(&path)?;
        let snapshot = staged.to_path_buf();
        assert!(snapshot.metadata()?.permissions().readonly());
        assert!(snapshot.extension().is_some_and(|ext| ext == "deb"));
        fs::write(&path, b"evil")?;
        assert_eq!(fs::read(&snapshot)?, b"good");
        assert!(package.stage(&path).is_err());
        drop(staged);
        assert!(!snapshot.exists());
        assert_eq!(fs::read_dir(dir.path().join("updates"))?.count(), 1);
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn cache_rejects_redirected_or_shared_entries() -> Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir()?;
        let other = tempfile::tempdir()?;
        fs::set_permissions(other.path(), fs::Permissions::from_mode(0o775))?;
        symlink(other.path(), dir.path().join("updates"))?;
        assert!(path_in(dir.path()).is_err());
        let file = path_in(other.path())?;
        assert_eq!(other.path().metadata()?.permissions().mode() & 0o777, 0o700);
        let package = package();
        let token = CancellationToken::new();
        run(package.store(&b"good"[..], &file, &token, |_| Ok(())))?;
        assert_eq!(file.metadata()?.permissions().mode() & 0o777, 0o600);
        let link = dir.path().join("link");
        symlink(&file, &link)?;
        assert!(package.cached(&link, &token).is_err());
        fs::hard_link(&file, dir.path().join("other"))?;
        assert!(package.cached(&file, &token).is_err());
        Ok(())
    }
}
