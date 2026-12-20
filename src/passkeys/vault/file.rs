//! Independent native hosts and the desktop manager can unlock the same vault.
//! Serialize only the compare-and-commit step, never a prompt or Argon2 work.

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    fmt,
    fs::{self, File},
    path::{Path, PathBuf},
};

use crate::persistence::{
    encrypted::MAX_BYTES, read_bounded, read_optional, write_private_atomically,
};

#[derive(Debug)]
pub(crate) struct VaultChanged;

impl fmt::Display for VaultChanged {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("the passkey vault has changed; unlock it again")
    }
}

impl std::error::Error for VaultChanged {}

pub(super) struct VaultFile {
    path: PathBuf,
    // None is create-only, not permission to overwrite an existing vault.
    revision: Option<[u8; 32]>,
}

impl VaultFile {
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            revision: None,
        }
    }

    pub(super) fn read(path: PathBuf) -> Result<(Self, Vec<u8>)> {
        let bytes = read_bounded(&path, MAX_BYTES)?;
        let revision = Some(Sha256::digest(&bytes).into());
        Ok((Self { path, revision }, bytes))
    }

    pub(super) fn check_backup_path(&self, path: &Path) -> Result<()> {
        for reserved in [&self.path, &self.lock_path()] {
            ensure!(
                reserved != path
                    && !(reserved.try_exists()?
                        && path.try_exists()?
                        && reserved.canonicalize()? == path.canonicalize()?),
                "the backup path is reserved by the active vault"
            );
        }
        Ok(())
    }

    pub(super) fn commit(&mut self, bytes: &[u8]) -> Result<()> {
        let _lock = self.lock_current()?;
        write_private_atomically(&self.path, bytes)?;
        self.revision = Some(Sha256::digest(bytes).into());
        Ok(())
    }

    pub(super) fn export(&self, destination: &Path) -> Result<()> {
        self.check_backup_path(destination)?;
        let bytes = {
            let _lock = self.lock()?;
            self.current_bytes()?.ok_or(VaultChanged)?
        };
        write_private_atomically(destination, &bytes)
    }

    pub(super) fn delete(&self) -> Result<()> {
        let _lock = self.lock_current()?;
        ensure!(self.revision.is_some(), VaultChanged);
        fs::remove_file(&self.path).context("failed to remove the active vault")
    }

    fn current_bytes(&self) -> Result<Option<Vec<u8>>> {
        let bytes = read_optional(&self.path, MAX_BYTES)?;
        let actual = bytes.as_ref().map(|data| Sha256::digest(data).into());
        ensure!(actual == self.revision, VaultChanged);
        Ok(bytes)
    }

    fn lock_current(&self) -> Result<File> {
        let lock = self.lock()?;
        self.current_bytes()?;
        Ok(lock)
    }

    fn lock_path(&self) -> PathBuf {
        // Atomic replacement changes the data inode. This sibling must remain
        // stable across writes and deletion so all waiters lock the same file.
        let mut name = self.path.as_os_str().to_os_string();
        name.push(".lock");
        name.into()
    }

    fn lock(&self) -> Result<File> {
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut options = File::options();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let guard = options
            .open(self.lock_path())
            .context("failed to open vault lock")?;
        guard.lock().context("failed to lock the passkey vault")?;
        Ok(guard)
    }
}

#[cfg(test)]
mod tests {
    use super::{VaultChanged, VaultFile};
    use std::{sync::Barrier, thread};

    #[test]
    fn competing_writers_cannot_both_replace_the_same_revision() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("passkeys.vault");
        VaultFile::new(path.clone()).commit(b"initial").unwrap();
        let barrier = Barrier::new(2);
        let write = |content: &'static [u8]| {
            let (mut file, _) = VaultFile::read(path.clone()).unwrap();
            barrier.wait();
            file.commit(content).map(|()| content)
        };
        let results = thread::scope(|scope| {
            let a = scope.spawn(|| write(b"desktop"));
            let b = write(b"browser");
            [a.join().unwrap(), b]
        });
        let mut written = None;
        for result in results {
            match result {
                Ok(value) => assert!(written.replace(value).is_none()),
                Err(error) => assert!(error.is::<VaultChanged>()),
            }
        }
        assert_eq!(std::fs::read(path).unwrap(), written.unwrap());
    }
}
