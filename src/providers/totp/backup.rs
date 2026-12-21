//! Portable encrypted backups. Review binds the exact validated entries and
//! the current account revision to a one-shot import, not a path or password.

use std::{collections::HashSet, fs, path::Path, sync::Arc};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::{Zeroize, Zeroizing};

use super::{
    Algorithm, TotpAccount, TotpRepository, normalize_secret, transaction::Change,
    validate_parameters, validate_secret,
};
use crate::persistence::{
    encrypted::{MAX_BYTES, Purpose, SealingKey},
    read_bounded, write_private_atomically,
};

const MAX_BACKUP_ACCOUNTS: usize = 1_000;
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct BackupImportReport {
    pub imported: usize,
    pub skipped_duplicates: usize,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct BackupPreview {
    pub total: usize,
    pub duplicates: usize,
    pub account_labels: Vec<String>,
}

#[derive(Deserialize, Serialize, Zeroize)]
#[zeroize(drop)]
struct BackupPayload {
    accounts: Vec<BackupAccount>,
}

#[derive(Deserialize, Serialize, Zeroize)]
#[zeroize(drop)]
struct BackupAccount {
    issuer: String,
    name: String,
    secret: String,
    #[zeroize(skip)]
    algorithm: Algorithm,
    #[zeroize(skip)]
    digits: u32,
    #[zeroize(skip)]
    period: u64,
}

pub(crate) struct PreparedImport {
    base: Arc<[TotpAccount]>,
    additions: Vec<(TotpAccount, Zeroizing<String>)>,
    duplicates: usize,
}

impl TotpRepository {
    /// Writes a portable encrypted copy of a consistent account snapshot.
    ///
    /// # Errors
    ///
    /// Fails for invalid passwords, missing credentials or filesystem errors.
    pub fn export_encrypted(&self, path: &Path, password: &str) -> Result<usize> {
        ensure!(
            self.path != path
                && !(self.path.try_exists()?
                    && path.try_exists()?
                    && self.path.canonicalize()? == path.canonicalize()?),
            "cannot overwrite active TOTP metadata"
        );
        let key = SealingKey::generate(Purpose::TotpBackup, password)?;
        let payload = {
            let transaction = self.transaction();
            ensure!(
                transaction.base.len() <= MAX_BACKUP_ACCOUNTS,
                "too many accounts for a TOTP backup"
            );
            let accounts = transaction
                .base
                .iter()
                .map(|account| {
                    let mut secret = self
                        .secrets
                        .get(&account.id)?
                        .context("a TOTP secret is missing from the credential store")?;
                    validate_secret(&secret)?;
                    Ok(BackupAccount {
                        issuer: account.issuer.clone(),
                        name: account.name.clone(),
                        secret: std::mem::take(&mut *secret),
                        algorithm: account.algorithm,
                        digits: account.digits,
                        period: account.period,
                    })
                })
                .collect::<Result<_>>()?;
            BackupPayload { accounts }
        };
        let count = payload.accounts.len();
        let plaintext = Zeroizing::new(
            serde_json::to_vec(&payload).context("failed to encode the TOTP backup")?,
        );
        let bytes = key.seal(&plaintext)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        write_private_atomically(path, &bytes)?;
        Ok(count)
    }

    /// Imports the backup in one transaction without interactive confirmation.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid data, concurrent edits, or storage failures.
    pub fn import_encrypted(&self, path: &Path, password: &str) -> Result<BackupImportReport> {
        let (_, prepared) = self.prepare_import(path, password)?;
        self.apply_import(prepared)
    }

    /// Returns labels and duplicate counts without retaining any secrets.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid data or credential store failures.
    pub fn preview_encrypted(&self, path: &Path, password: &str) -> Result<BackupPreview> {
        self.prepare_import(path, password)
            .map(|(preview, _)| preview)
    }

    pub(crate) fn prepare_import(
        &self,
        path: &Path,
        password: &str,
    ) -> Result<(BackupPreview, PreparedImport)> {
        let bytes = read_bounded(path, MAX_BYTES)?;
        let (_, plaintext) = SealingKey::open(Purpose::TotpBackup, password, &bytes)?;
        let payload: BackupPayload =
            serde_json::from_slice(&plaintext).context("invalid TOTP backup payload")?;
        self.plan_import(&payload)
    }

    fn plan_import(&self, payload: &BackupPayload) -> Result<(BackupPreview, PreparedImport)> {
        let total = payload.accounts.len();
        ensure!(
            total <= MAX_BACKUP_ACCOUNTS,
            "too many TOTP accounts in the backup"
        );
        for entry in &payload.accounts {
            ensure!(
                !entry.name.trim().is_empty(),
                "TOTP account name must not be empty"
            );
            validate_parameters(entry.algorithm, entry.digits, entry.period)?;
            validate_secret(&entry.secret)?;
        }
        let mut labels = HashSet::new();
        let mut fingerprints = HashSet::new();
        let transaction = self.transaction();
        for account in transaction.base.iter() {
            labels.insert(label_key(&account.issuer, &account.name));
            if let Some(secret) = self.secrets.get(&account.id)? {
                fingerprints.insert(fingerprint(&secret));
            }
        }
        let mut additions = Vec::new();
        let mut account_labels = Vec::new();
        for entry in &payload.accounts {
            let account = TotpAccount {
                id: crate::persistence::random_uuid()?.to_string(),
                issuer: entry.issuer.trim().to_owned(),
                name: entry.name.trim().to_owned(),
                algorithm: entry.algorithm,
                digits: entry.digits,
                period: entry.period,
            };
            if account_labels.len() < 8 {
                account_labels.push(account.title());
            }
            let label = label_key(&account.issuer, &account.name);
            let digest = fingerprint(&entry.secret);
            if labels.contains(&label) || fingerprints.contains(&digest) {
                continue;
            }
            labels.insert(label);
            fingerprints.insert(digest);
            additions.push((account, Zeroizing::new(normalize_secret(&entry.secret))));
        }
        let duplicates = total - additions.len();
        Ok((
            BackupPreview {
                total,
                duplicates,
                account_labels,
            },
            PreparedImport {
                base: transaction.base,
                additions,
                duplicates,
            },
        ))
    }

    pub(crate) fn apply_import(&self, prepared: PreparedImport) -> Result<BackupImportReport> {
        let transaction = self.transaction();
        ensure!(
            Arc::ptr_eq(&transaction.base, &prepared.base),
            "TOTP accounts changed since the backup was reviewed"
        );
        let imported = prepared.additions.len();
        if imported > 0 {
            let mut next = transaction.base.to_vec();
            let mut changes = Vec::with_capacity(imported);
            for (account, secret) in prepared.additions {
                changes.push(Change::insert(&account.id, secret));
                next.push(account);
            }
            transaction.commit(next, &changes)?;
        }
        Ok(BackupImportReport {
            imported,
            skipped_duplicates: prepared.duplicates,
        })
    }
}

fn label_key(issuer: &str, name: &str) -> (String, String) {
    (
        issuer.trim().to_ascii_lowercase(),
        name.trim().to_ascii_lowercase(),
    )
}

fn fingerprint(secret: &str) -> [u8; 32] {
    let normalized = Zeroizing::new(normalize_secret(secret));
    Sha256::digest(normalized.as_bytes()).into()
}
