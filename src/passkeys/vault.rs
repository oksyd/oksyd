use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use coset::CborSerializable;
use data_encoding::BASE64URL_NOPAD;
use directories::ProjectDirs;
use passkey_authenticator::{CredentialStore, DiscoverabilitySupport, StoreInfo};
use passkey_types::{
    CredentialExtensions, Passkey, StoredHmacSecret,
    ctap2::{
        Ctap2Error, StatusCode,
        make_credential::{Options, PublicKeyCredentialRpEntity, PublicKeyCredentialUserEntity},
    },
    webauthn::PublicKeyCredentialDescriptor,
};
use serde::{Deserialize, Serialize};
use zeroize::{Zeroize, Zeroizing};

mod file;

use crate::persistence::{
    encrypted::{MAX_BYTES, Purpose, SealingKey},
    read_bounded,
};
pub(crate) use file::VaultChanged;
use file::VaultFile;

const MAX_CREDENTIALS: usize = 10_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialSummary {
    pub credential_id: Vec<u8>,
    pub rp_id: String,
    pub username: String,
    pub display_name: String,
    pub created_at: u64,
    pub last_used_at: Option<u64>,
}

impl CredentialSummary {
    #[must_use]
    pub fn label(&self) -> Option<&str> {
        if !self.display_name.trim().is_empty() {
            Some(&self.display_name)
        } else if !self.username.trim().is_empty() {
            Some(&self.username)
        } else {
            None
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VaultBackupPreview {
    pub credential_count: usize,
    pub site_count: usize,
    pub account_labels: Vec<String>,
}

pub struct VaultSession {
    file: VaultFile,
    key: SealingKey,
    pub(super) store: VaultStore,
}

/// A one-shot replacement. No password or path lookup is needed on confirmation.
pub(crate) struct VaultImport {
    bytes: Vec<u8>,
    key: SealingKey,
    store: VaultStore,
}

impl VaultSession {
    /// Creates an empty, create-only vault session.
    ///
    /// # Errors
    ///
    /// Returns an error for a weak password or if key derivation fails.
    pub fn create(path: PathBuf, password: &str) -> Result<Self> {
        Ok(Self {
            file: VaultFile::new(path),
            key: SealingKey::generate(Purpose::Passkeys, password)?,
            store: VaultStore::default(),
        })
    }

    /// Opens and decrypts an existing vault.
    ///
    /// # Errors
    ///
    /// Returns an error for an unreadable vault, invalid data or a wrong password.
    pub fn open(path: PathBuf, password: &str) -> Result<Self> {
        let (file, bytes) = VaultFile::read(path)?;
        let (key, store) = Self::decrypt(&bytes, password)?;
        Ok(Self { file, key, store })
    }

    fn decrypt(bytes: &[u8], password: &str) -> Result<(SealingKey, VaultStore)> {
        let (key, plaintext) = SealingKey::open(Purpose::Passkeys, password, bytes)?;
        let payload: SerializableVault = serde_json::from_slice(&plaintext)
            .context("failed to decode the passkey vault contents")?;
        Ok((key, VaultStore::try_from(payload)?))
    }

    /// Backs up the exact encrypted revision that was unlocked.
    ///
    /// # Errors
    ///
    /// Returns an error for a stale session or an unwritable destination.
    pub fn export_encrypted(&self, destination: &Path) -> Result<usize> {
        self.file.export(destination)?;
        Ok(self.store.records.len())
    }

    pub(crate) fn prepare_import(
        &self,
        path: &Path,
        password: &str,
    ) -> Result<(VaultBackupPreview, VaultImport)> {
        self.file.check_backup_path(path)?;
        let bytes = read_bounded(path, MAX_BYTES)?;
        let (key, store) = Self::decrypt(&bytes, password)?;
        let preview = Self::backup_preview(&store.summaries());
        Ok((preview, VaultImport { bytes, key, store }))
    }

    pub(crate) fn apply_import(&mut self, import: VaultImport) -> Result<usize> {
        self.file.commit(&import.bytes)?;
        self.key = import.key;
        self.store = import.store;
        Ok(self.store.records.len())
    }

    pub(crate) fn delete(&self) -> Result<()> {
        self.file.delete()
    }

    fn backup_preview(summaries: &[CredentialSummary]) -> VaultBackupPreview {
        let mut sites = summaries
            .iter()
            .map(|summary| summary.rp_id.as_str())
            .collect::<Vec<_>>();
        sites.sort_unstable();
        sites.dedup();
        let account_labels = summaries
            .iter()
            .take(12)
            .map(|summary| {
                let label = summary
                    .label()
                    .filter(|label| !label.trim().is_empty())
                    .unwrap_or("Unnamed account");
                format!("{label} · {}", summary.rp_id)
            })
            .collect();
        VaultBackupPreview {
            credential_count: summaries.len(),
            site_count: sites.len(),
            account_labels,
        }
    }

    #[must_use]
    pub fn summaries_for(
        &self,
        rp_id: &str,
        allow_credential_ids: Option<&[Vec<u8>]>,
    ) -> Vec<CredentialSummary> {
        self.store
            .records
            .iter()
            .filter(|record| record.passkey.rp_id == rp_id)
            .filter(|record| {
                allow_credential_ids
                    .filter(|ids| !ids.is_empty())
                    .is_none_or(|ids| {
                        ids.iter()
                            .any(|id| id.as_slice() == record.passkey.credential_id.as_slice())
                    })
            })
            .map(CredentialRecord::summary)
            .collect()
    }

    #[must_use]
    pub fn summaries(&self) -> Vec<CredentialSummary> {
        self.store.summaries()
    }

    pub fn select_credential(&mut self, credential_id: Option<Vec<u8>>) {
        self.store.selected_credential_id = credential_id;
    }

    /// Removes one credential and atomically commits the updated vault.
    ///
    /// # Errors
    ///
    /// Returns an error when the updated vault cannot be persisted. In that
    /// case, the removed credential is restored in memory.
    pub fn delete_credential(&mut self, credential_id: &[u8]) -> Result<bool> {
        let Some(index) = self
            .store
            .records
            .iter()
            .position(|record| record.passkey.credential_id.as_slice() == credential_id)
        else {
            return Ok(false);
        };
        let record = self.store.records.remove(index);
        self.store.selected_credential_id = None;
        if let Err(error) = self.persist() {
            self.store.records.insert(index, record);
            return Err(error);
        }
        Ok(true)
    }

    /// Re-encrypts the vault with a new user-supplied password and salt.
    ///
    /// # Errors
    ///
    /// Returns an error when key derivation or persistence fails. The in-memory
    /// session is restored to its previous key if the new vault cannot be committed.
    pub fn change_password(&mut self, password: &str) -> Result<()> {
        let key = SealingKey::generate(Purpose::Passkeys, password)?;
        self.file.commit(&self.encrypted_bytes(&key)?)?;
        self.key = key;
        Ok(())
    }

    /// Encrypts and persists only if the on-disk revision is still current.
    ///
    /// # Errors
    ///
    /// Returns an error for a conflict, encryption failure or filesystem error.
    pub fn persist(&mut self) -> Result<()> {
        self.file.commit(&self.encrypted_bytes(&self.key)?)
    }

    fn encrypted_bytes(&self, key: &SealingKey) -> Result<Vec<u8>> {
        if self.store.records.len() > MAX_CREDENTIALS {
            bail!("the passkey vault contains too many credentials");
        }
        let payload = SerializableVault::try_from(&self.store)?;
        let plaintext = Zeroizing::new(
            serde_json::to_vec(&payload).context("failed to encode the passkey vault")?,
        );
        key.seal(&plaintext)
    }
}

#[derive(Default)]
pub struct VaultStore {
    records: Vec<CredentialRecord>,
    selected_credential_id: Option<Vec<u8>>,
}

impl VaultStore {
    fn summaries(&self) -> Vec<CredentialSummary> {
        let mut summaries = self
            .records
            .iter()
            .map(CredentialRecord::summary)
            .collect::<Vec<_>>();
        summaries.sort_by_key(|summary| {
            std::cmp::Reverse(summary.last_used_at.unwrap_or(summary.created_at))
        });
        summaries
    }

    fn matching_records(
        &self,
        ids: Option<&[PublicKeyCredentialDescriptor]>,
        rp_id: &str,
        user_handle: Option<&[u8]>,
    ) -> Vec<&CredentialRecord> {
        let mut records = self
            .records
            .iter()
            .filter(|record| record.passkey.rp_id == rp_id)
            .filter(|record| {
                user_handle.is_none_or(|expected| {
                    record.passkey.user_handle.as_deref().map(Vec::as_slice) == Some(expected)
                })
            })
            .filter(|record| {
                ids.filter(|ids| !ids.is_empty()).is_none_or(|descriptors| {
                    descriptors.iter().any(|descriptor| {
                        descriptor.id.as_slice() == record.passkey.credential_id.as_slice()
                    })
                })
            })
            .filter(|record| {
                self.selected_credential_id.as_ref().is_none_or(|selected| {
                    selected.as_slice() == record.passkey.credential_id.as_slice()
                })
            })
            .collect::<Vec<_>>();
        records.sort_by_key(|record| std::cmp::Reverse(record.created_at));
        records
    }
}

#[async_trait]
impl CredentialStore for VaultStore {
    type PasskeyItem = Passkey;

    async fn find_credentials(
        &self,
        ids: Option<&[PublicKeyCredentialDescriptor]>,
        rp_id: &str,
        user_handle: Option<&[u8]>,
    ) -> Result<Vec<Self::PasskeyItem>, StatusCode> {
        let records = self.matching_records(ids, rp_id, user_handle);
        if records.is_empty() {
            return Err(Ctap2Error::NoCredentials.into());
        }
        Ok(records
            .into_iter()
            .map(|record| record.passkey.clone())
            .collect())
    }

    async fn save_credential(
        &mut self,
        credential: Passkey,
        _user: PublicKeyCredentialUserEntity,
        _rp: PublicKeyCredentialRpEntity,
        _options: Options,
    ) -> Result<(), StatusCode> {
        if let Some(existing) = self.records.iter_mut().find(|record| {
            record.passkey.rp_id == credential.rp_id
                && record.passkey.user_handle == credential.user_handle
        }) {
            existing.passkey = credential;
            existing.created_at = unix_timestamp();
            existing.last_used_at = None;
        } else {
            self.records.push(CredentialRecord {
                passkey: credential,
                created_at: unix_timestamp(),
                last_used_at: None,
            });
        }
        Ok(())
    }

    async fn update_credential(
        &mut self,
        credential: &Self::PasskeyItem,
    ) -> Result<(), StatusCode> {
        let Some(existing) = self
            .records
            .iter_mut()
            .find(|record| record.passkey.credential_id == credential.credential_id)
        else {
            return Err(Ctap2Error::NoCredentials.into());
        };
        existing.passkey = credential.clone();
        existing.last_used_at = Some(unix_timestamp());
        Ok(())
    }

    async fn get_info(&self) -> StoreInfo {
        StoreInfo {
            discoverability: DiscoverabilitySupport::ForcedDiscoverable,
        }
    }
}

struct CredentialRecord {
    passkey: Passkey,
    created_at: u64,
    last_used_at: Option<u64>,
}

impl CredentialRecord {
    fn summary(&self) -> CredentialSummary {
        CredentialSummary {
            credential_id: self.passkey.credential_id.to_vec(),
            rp_id: self.passkey.rp_id.clone(),
            username: self.passkey.username.clone().unwrap_or_default(),
            display_name: self.passkey.user_display_name.clone().unwrap_or_default(),
            created_at: self.created_at,
            last_used_at: self.last_used_at,
        }
    }
}

#[derive(Deserialize, Serialize, Zeroize)]
#[zeroize(drop)]
struct SerializableVault {
    credentials: Vec<SerializableCredential>,
}

#[derive(Deserialize, Serialize, Zeroize)]
#[zeroize(drop)]
struct SerializableCredential {
    key: String,
    credential_id: String,
    rp_id: String,
    user_handle: Option<String>,
    username: Option<String>,
    user_display_name: Option<String>,
    counter: Option<u32>,
    hmac_secret_with_uv: Option<String>,
    hmac_secret_without_uv: Option<String>,
    created_at: u64,
    #[serde(default)]
    last_used_at: Option<u64>,
}

impl TryFrom<&VaultStore> for SerializableVault {
    type Error = anyhow::Error;

    fn try_from(store: &VaultStore) -> Result<Self> {
        let credentials = store
            .records
            .iter()
            .map(|record| {
                let key =
                    Zeroizing::new(record.passkey.key.clone().to_vec().map_err(|error| {
                        anyhow!("failed to encode a passkey private key: {error}")
                    })?);
                let hmac = record.passkey.extensions.hmac_secret.as_ref();
                Ok(SerializableCredential {
                    key: encode(&key),
                    credential_id: encode(&record.passkey.credential_id),
                    rp_id: record.passkey.rp_id.clone(),
                    user_handle: record
                        .passkey
                        .user_handle
                        .as_deref()
                        .map(|value| encode(value)),
                    username: record.passkey.username.clone(),
                    user_display_name: record.passkey.user_display_name.clone(),
                    counter: record.passkey.counter,
                    hmac_secret_with_uv: hmac.map(|secret| encode(&secret.cred_with_uv)),
                    hmac_secret_without_uv: hmac
                        .and_then(|secret| secret.cred_without_uv.as_deref())
                        .map(encode),
                    created_at: record.created_at,
                    last_used_at: record.last_used_at,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self { credentials })
    }
}

impl TryFrom<SerializableVault> for VaultStore {
    type Error = anyhow::Error;

    fn try_from(vault: SerializableVault) -> Result<Self> {
        if vault.credentials.len() > MAX_CREDENTIALS {
            bail!("the passkey vault contains too many credentials");
        }
        let records = vault
            .credentials
            .iter()
            .map(|credential| {
                let key_bytes = Zeroizing::new(decode(&credential.key, "private key")?);
                let key = coset::CoseKey::from_slice(&key_bytes)
                    .map_err(|error| anyhow!("invalid passkey private key: {error}"))?;
                let hmac_secret = match credential.hmac_secret_with_uv.as_deref() {
                    Some(with_uv) => Some(StoredHmacSecret {
                        cred_with_uv: decode(with_uv, "hmac-secret")?,
                        cred_without_uv: credential
                            .hmac_secret_without_uv
                            .as_deref()
                            .map(|value| decode(value, "hmac-secret"))
                            .transpose()?,
                    }),
                    None => None,
                };
                Ok(CredentialRecord {
                    passkey: Passkey {
                        key,
                        credential_id: decode(&credential.credential_id, "credential ID")?.into(),
                        rp_id: credential.rp_id.clone(),
                        user_handle: credential
                            .user_handle
                            .as_deref()
                            .map(|value| decode(value, "user handle").map(Into::into))
                            .transpose()?,
                        username: credential.username.clone(),
                        user_display_name: credential.user_display_name.clone(),
                        counter: credential.counter,
                        extensions: CredentialExtensions { hmac_secret },
                    },
                    created_at: credential.created_at,
                    last_used_at: credential.last_used_at,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            records,
            selected_credential_id: None,
        })
    }
}

/// Returns the production passkey vault location.
///
/// # Errors
///
/// Returns an error if the platform cannot provide a user data directory.
pub fn default_vault_path() -> Result<PathBuf> {
    let dirs = ProjectDirs::from("io", "oksyd", "oksyd")
        .ok_or_else(|| anyhow!("failed to determine the user data directory"))?;
    Ok(dirs.data_local_dir().join("passkeys.vault"))
}

#[must_use]
pub fn exists(path: &Path) -> bool {
    path.is_file()
}

fn encode(bytes: &[u8]) -> String {
    BASE64URL_NOPAD.encode(bytes)
}

fn decode(value: &str, field: &str) -> Result<Vec<u8>> {
    BASE64URL_NOPAD
        .decode(value.as_bytes())
        .with_context(|| format!("the passkey vault {field} is not valid Base64URL"))
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |duration| duration.as_secs())
}

#[cfg(test)]
mod tests {

    use passkey_authenticator::CredentialStore;
    use passkey_types::{
        CredentialExtensions, Passkey,
        ctap2::make_credential::{
            Options, PublicKeyCredentialRpEntity, PublicKeyCredentialUserEntity,
        },
    };

    use super::{VaultSession, VaultStore};

    #[test]
    fn encrypted_vault_round_trip_and_rejects_wrong_password() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("passkeys.vault");
        assert!(VaultSession::create(path.clone(), "too short").is_err());
        let mut session =
            VaultSession::create(path.clone(), "correct horse battery staple").unwrap();
        let passkey = sample_passkey();
        pollster::block_on(session.store.save_credential(
            passkey.clone(),
            PublicKeyCredentialUserEntity {
                id: vec![7].into(),
                display_name: Some("Ada".into()),
                name: Some("ada@example.com".into()),
                icon_url: None,
            },
            PublicKeyCredentialRpEntity {
                id: "example.com".into(),
                name: Some("Example".into()),
            },
            Options {
                rk: true,
                up: true,
                uv: true,
            },
        ))
        .unwrap();
        session.persist().unwrap();

        assert!(VaultSession::open(path.clone(), "wrong password").is_err());
        let opened = VaultSession::open(path.clone(), "correct horse battery staple").unwrap();
        assert_eq!(
            opened
                .summaries_for("example.com", None)
                .first()
                .and_then(super::CredentialSummary::label),
            Some("Ada")
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn store_never_returns_a_credential_for_another_rp() {
        let mut store = VaultStore::default();
        pollster::block_on(store.save_credential(
            sample_passkey(),
            PublicKeyCredentialUserEntity {
                id: vec![7].into(),
                display_name: None,
                name: None,
                icon_url: None,
            },
            PublicKeyCredentialRpEntity {
                id: "example.com".into(),
                name: None,
            },
            Options {
                rk: true,
                up: true,
                uv: true,
            },
        ))
        .unwrap();

        assert!(
            pollster::block_on(store.find_credentials(None, "attacker.example", None)).is_err()
        );
    }

    #[test]
    fn credential_lifecycle_and_password_change_are_persisted() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("passkeys.vault");
        let mut session =
            VaultSession::create(path.clone(), "correct horse battery staple").unwrap();
        let passkey = sample_passkey();
        let credential_id = passkey.credential_id.to_vec();
        pollster::block_on(session.store.save_credential(
            passkey,
            PublicKeyCredentialUserEntity {
                id: vec![7].into(),
                display_name: Some("Ada".into()),
                name: Some("ada@example.com".into()),
                icon_url: None,
            },
            PublicKeyCredentialRpEntity {
                id: "example.com".into(),
                name: Some("Example".into()),
            },
            Options {
                rk: true,
                up: true,
                uv: true,
            },
        ))
        .unwrap();
        session.persist().unwrap();
        assert_eq!(session.summaries().len(), 1);

        session
            .change_password("a different horse battery staple")
            .unwrap();
        assert!(VaultSession::open(path.clone(), "correct horse battery staple").is_err());
        let mut reopened =
            VaultSession::open(path.clone(), "a different horse battery staple").unwrap();
        assert!(reopened.delete_credential(&credential_id).unwrap());
        assert_eq!(
            VaultSession::open(path.clone(), "a different horse battery staple")
                .unwrap()
                .summaries()
                .len(),
            0
        );

        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn encrypted_backup_is_previewed_and_imported_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.vault");
        let backup = dir.path().join("backup");
        let destination = dir.path().join("active.vault");
        let password = "correct horse battery staple";
        let mut source_session = VaultSession::create(source.clone(), password).unwrap();
        pollster::block_on(source_session.store.save_credential(
            sample_passkey(),
            PublicKeyCredentialUserEntity {
                id: vec![7].into(),
                display_name: Some("Ada".into()),
                name: Some("ada@example.com".into()),
                icon_url: None,
            },
            PublicKeyCredentialRpEntity {
                id: "example.com".into(),
                name: Some("Example".into()),
            },
            Options {
                rk: true,
                up: true,
                uv: true,
            },
        ))
        .unwrap();
        source_session.persist().unwrap();

        assert_eq!(source_session.export_encrypted(&backup).unwrap(), 1);
        let mut imported = VaultSession::create(destination.clone(), "another password").unwrap();
        imported.persist().unwrap();
        assert!(imported.prepare_import(&backup, "wrong password").is_err());
        let (preview, prepared) = imported.prepare_import(&backup, password).unwrap();
        assert_eq!(preview.credential_count, 1);
        assert_eq!(preview.site_count, 1);
        assert_eq!(preview.account_labels, ["Ada · example.com"]);

        std::fs::write(&backup, b"replaced after inspection").unwrap();
        imported.apply_import(prepared).unwrap();
        assert_eq!(imported.summaries().len(), 1);
        assert!(VaultSession::open(destination.clone(), password).is_ok());

        for path in [source, backup, destination] {
            std::fs::remove_file(path).unwrap();
        }
    }

    #[test]
    fn stale_sessions_cannot_create_overwrite_export_or_delete() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("active.vault");
        let password = "correct horse battery staple";
        let mut first = VaultSession::create(path.clone(), password).unwrap();
        let mut rival = VaultSession::create(path.clone(), password).unwrap();
        first.persist().unwrap();
        assert!(rival.persist().unwrap_err().is::<super::VaultChanged>());
        let mut stale = VaultSession::open(path.clone(), password).unwrap();
        first.change_password("a different password").unwrap();
        let current = std::fs::read(&path).unwrap();
        let destination = dir.path().join("backup");
        assert!(
            stale
                .export_encrypted(&destination)
                .unwrap_err()
                .is::<super::VaultChanged>()
        );
        assert!(!destination.exists());
        assert!(stale.delete().unwrap_err().is::<super::VaultChanged>());
        assert!(stale.persist().unwrap_err().is::<super::VaultChanged>());
        assert_eq!(std::fs::read(&path).unwrap(), current);
        first.delete().unwrap();
        assert!(stale.persist().unwrap_err().is::<super::VaultChanged>());
        assert!(!path.exists());
    }

    fn sample_passkey() -> Passkey {
        Passkey {
            key: coset::CoseKeyBuilder::new_symmetric_key(vec![3_u8; 32]).build(),
            credential_id: vec![1, 2, 3, 4].into(),
            rp_id: "example.com".into(),
            user_handle: Some(vec![7].into()),
            username: Some("ada@example.com".into()),
            user_display_name: Some("Ada".into()),
            counter: None,
            extensions: CredentialExtensions::default(),
        }
    }
}
