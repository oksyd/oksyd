use std::{
    collections::HashSet,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    time::{SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use data_encoding::BASE32_NOPAD;
use directories::ProjectDirs;
use hmac::{Hmac, Mac};
use keyring::v1::{Entry, Error as KeyringError};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use sha1::Sha1;
use sha2::{Sha256, Sha512};
use zeroize::{Zeroize, Zeroizing};

const KEYRING_SERVICE: &str = "io.oksyd.Oksyd.totp";

mod backup;
mod transaction;
pub(crate) use backup::PreparedImport;
pub use backup::{BackupImportReport, BackupPreview};
use transaction::Change;

pub(crate) struct AccountEdit<'a> {
    pub id: Option<&'a str>,
    pub issuer: &'a str,
    pub name: &'a str,
    pub secret: Option<&'a str>,
    pub settings: Option<CodeSettings>,
}

pub(crate) struct CodeSettings {
    pub algorithm: Algorithm,
    pub digits: u32,
    pub period: u64,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Algorithm {
    #[default]
    Sha1,
    Sha256,
    Sha512,
}

impl Algorithm {
    #[must_use]
    pub const fn from_ui_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::Sha1),
            1 => Some(Self::Sha256),
            2 => Some(Self::Sha512),
            _ => None,
        }
    }

    #[must_use]
    pub const fn ui_index(self) -> i32 {
        match self {
            Self::Sha1 => 0,
            Self::Sha256 => 1,
            Self::Sha512 => 2,
        }
    }
}

#[derive(Debug)]
pub struct ProvisioningUri {
    pub issuer: String,
    pub name: String,
    pub secret: Zeroizing<String>,
    pub algorithm: Algorithm,
    pub digits: u32,
    pub period: u64,
}

/// Parses a standard `otpauth://totp/…` provisioning URI.
///
/// # Errors
///
/// Returns an error when the URI type, label, secret, algorithm, digit count,
/// or refresh period cannot be used safely by oksyd.
pub fn parse_provisioning_uri(value: &str) -> Result<ProvisioningUri> {
    let url = url::Url::parse(value.trim()).context("the TOTP URI is invalid")?;
    if url.scheme() != "otpauth" || url.host_str() != Some("totp") {
        bail!("only otpauth TOTP URIs are supported");
    }

    let label = url.path().trim_start_matches('/');
    let label = percent_decode_str(label)
        .decode_utf8()
        .context("the TOTP account label is not valid UTF-8")?;
    let label = label.trim();
    if label.is_empty() {
        bail!("the TOTP URI has no account label");
    }
    let (label_issuer, label_name) = label
        .split_once(':')
        .map_or(("", label), |(issuer, name)| (issuer.trim(), name.trim()));

    let mut secret = None;
    let mut query_issuer = None;
    let mut algorithm = Algorithm::Sha1;
    let mut digits = default_digits();
    let mut period = default_period();
    let mut seen = HashSet::new();
    for (key, value) in url.query_pairs() {
        if matches!(
            key.as_ref(),
            "secret" | "issuer" | "algorithm" | "digits" | "period"
        ) {
            ensure!(
                seen.insert(key.clone()),
                "duplicate TOTP URI parameter: {key}"
            );
        }
        match key.as_ref() {
            "secret" => secret = Some(Zeroizing::new(value.into_owned())),
            "issuer" => query_issuer = Some(value.into_owned()),
            "algorithm" => {
                algorithm = match value.to_ascii_uppercase().as_str() {
                    "SHA1" => Algorithm::Sha1,
                    "SHA256" => Algorithm::Sha256,
                    "SHA512" => Algorithm::Sha512,
                    _ => bail!("the TOTP URI uses an unsupported algorithm"),
                };
            }
            "digits" => {
                digits = value
                    .parse()
                    .context("the TOTP URI digit count is invalid")?;
            }
            "period" => {
                period = value
                    .parse()
                    .context("the TOTP URI refresh period is invalid")?;
            }
            _ => {}
        }
    }

    let secret = secret.ok_or_else(|| anyhow!("the TOTP URI has no secret"))?;
    validate_secret(&secret)?;
    validate_parameters(algorithm, digits, period)?;
    let issuer = query_issuer
        .as_deref()
        .map(str::trim)
        .filter(|issuer| !issuer.is_empty())
        .unwrap_or(label_issuer)
        .to_owned();
    let name = label_name.trim().to_owned();
    if name.is_empty() {
        bail!("the TOTP URI has no account name");
    }

    Ok(ProvisioningUri {
        issuer,
        name,
        secret: Zeroizing::new(normalize_secret(&secret)),
        algorithm,
        digits,
        period,
    })
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq, Serialize)]
pub struct TotpAccount {
    pub id: String,
    pub issuer: String,
    pub name: String,
    #[serde(default)]
    pub algorithm: Algorithm,
    #[serde(default = "default_digits")]
    pub digits: u32,
    #[serde(default = "default_period")]
    pub period: u64,
}

impl TotpAccount {
    #[must_use]
    pub fn title(&self) -> String {
        if self.issuer.is_empty() {
            self.name.clone()
        } else {
            format!("{} · {}", self.issuer, self.name)
        }
    }

    #[must_use]
    pub fn searchable_text(&self) -> String {
        format!("{} {}", self.issuer, self.name).to_lowercase()
    }
}

#[derive(Debug, Default, Deserialize, Serialize)]
struct TotpConfig {
    #[serde(default = "config_version")]
    version: u32,
    #[serde(default)]
    accounts: Vec<TotpAccount>,
}

pub struct CurrentCode {
    pub value: Zeroizing<String>,
    pub valid_for_seconds: u64,
    pub valid_until: SystemTime,
}

pub struct TotpRepository {
    path: PathBuf,
    accounts: RwLock<Arc<[TotpAccount]>>,
    keyring_gate: Mutex<()>,
    secrets: Arc<dyn SecretStore>,
}

trait SecretStore: Send + Sync {
    fn get(&self, id: &str) -> Result<Option<Zeroizing<String>>>;
    fn set(&self, id: &str, secret: &str) -> Result<()>;
    fn delete(&self, id: &str) -> Result<bool>;
}

struct SystemSecretStore;

impl SecretStore for SystemSecretStore {
    fn get(&self, id: &str) -> Result<Option<Zeroizing<String>>> {
        let entry = Entry::new(KEYRING_SERVICE, id)
            .context("the system credential service is unavailable")?;
        match entry.get_password() {
            Ok(secret) => Ok(Some(Zeroizing::new(secret))),
            Err(KeyringError::NoEntry) => Ok(None),
            Err(error) => Err(error).context("failed to read the TOTP secret"),
        }
    }

    fn set(&self, id: &str, secret: &str) -> Result<()> {
        Entry::new(KEYRING_SERVICE, id)
            .context("the system credential service is unavailable")?
            .set_password(secret)
            .context("failed to write the TOTP secret")
    }

    fn delete(&self, id: &str) -> Result<bool> {
        let entry = Entry::new(KEYRING_SERVICE, id)
            .context("the system credential service is unavailable")?;
        match entry.delete_credential() {
            Ok(()) => Ok(true),
            Err(KeyringError::NoEntry) => Ok(false),
            Err(error) => Err(error).context("failed to delete the TOTP secret"),
        }
    }
}

impl TotpRepository {
    /// Loads non-secret TOTP account metadata from the user configuration directory.
    ///
    /// # Errors
    ///
    /// Returns an error when the configuration directory cannot be determined or
    /// existing metadata cannot be read and decoded.
    pub fn load() -> Result<Self> {
        let project_dirs = ProjectDirs::from("io", "oksyd", "oksyd")
            .ok_or_else(|| anyhow!("failed to determine the user configuration directory"))?;
        Self::load_from(project_dirs.config_dir().join("totp.json"))
    }

    /// Loads account metadata while preserving an unreadable file for recovery.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported state, I/O failures, or when malformed
    /// data cannot be preserved before recovery.
    pub fn load_resilient() -> Result<(Self, Option<anyhow::Error>)> {
        let project_dirs = ProjectDirs::from("io", "oksyd", "oksyd")
            .ok_or_else(|| anyhow!("failed to determine the user configuration directory"))?;
        let path = project_dirs.config_dir().join("totp.json");
        crate::persistence::load_resilient(path, Self::load_from)
    }

    fn load_from(path: PathBuf) -> Result<Self> {
        Self::load_with_store(path, Arc::new(SystemSecretStore))
    }

    fn load_with_store(path: PathBuf, secrets: Arc<dyn SecretStore>) -> Result<Self> {
        let accounts = if let Some(config) =
            crate::persistence::read_state::<TotpConfig>(&path, &[config_version()])?
        {
            let mut ids = HashSet::new();
            for account in &config.accounts {
                ensure!(
                    !account.id.is_empty() && ids.insert(&account.id),
                    "invalid or duplicate TOTP account ID"
                );
                validate_parameters(account.algorithm, account.digits, account.period)?;
            }
            config.accounts
        } else {
            Vec::new()
        };
        Ok(Self {
            path,
            accounts: RwLock::new(accounts.into()),
            keyring_gate: Mutex::new(()),
            secrets,
        })
    }

    #[must_use]
    pub fn accounts(&self) -> Vec<TotpAccount> {
        self.snapshot().to_vec()
    }

    pub(crate) fn snapshot(&self) -> Arc<[TotpAccount]> {
        self.accounts
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Validates and stores a TOTP account.
    ///
    /// The secret is written to the operating system credential store; only
    /// non-secret metadata is written to the oksyd configuration file.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid account data, an unavailable credential
    /// service, or a metadata persistence failure.
    pub fn add(&self, issuer: &str, name: &str, secret: &str) -> Result<TotpAccount> {
        self.add_configured(
            issuer,
            name,
            secret,
            Algorithm::Sha1,
            default_digits(),
            default_period(),
        )
    }

    /// Validates and stores a TOTP account with explicit RFC 6238 parameters.
    ///
    /// # Errors
    ///
    /// Returns an error for duplicate or invalid account data, credential-store
    /// failures, or metadata persistence failures.
    pub fn add_configured(
        &self,
        issuer: &str,
        name: &str,
        secret: &str,
        algorithm: Algorithm,
        digits: u32,
        period: u64,
    ) -> Result<TotpAccount> {
        self.save(AccountEdit {
            id: None,
            issuer,
            name,
            secret: Some(secret),
            settings: Some(CodeSettings {
                algorithm,
                digits,
                period,
            }),
        })
    }

    /// Applies changes to an existing account without changing its TOTP parameters.
    ///
    /// # Errors
    ///
    /// Returns an error for invalid data, duplicate accounts or a failed commit.
    pub fn update(
        &self,
        id: &str,
        issuer: &str,
        name: &str,
        secret: Option<&str>,
    ) -> Result<TotpAccount> {
        self.save(AccountEdit {
            id: Some(id),
            issuer,
            name,
            secret,
            settings: None,
        })
    }

    pub(crate) fn save(&self, edit: AccountEdit<'_>) -> Result<TotpAccount> {
        let issuer = edit.issuer.trim();
        let name = edit.name.trim();
        ensure!(!name.is_empty(), "the account name must not be empty");
        let replacement = edit
            .secret
            .filter(|s| !s.trim().is_empty())
            .map(|secret| {
                validate_secret(secret)?;
                Ok::<_, anyhow::Error>(Zeroizing::new(normalize_secret(secret)))
            })
            .transpose()?;
        ensure!(
            edit.id.is_some() || replacement.is_some(),
            "the TOTP secret must not be empty"
        );

        let transaction = self.transaction();
        let current = &transaction.base;
        let index = edit
            .id
            .map(|id| {
                current
                    .iter()
                    .position(|a| a.id == id)
                    .context("the TOTP account does not exist")
            })
            .transpose()?;
        let settings = edit
            .settings
            .or_else(|| {
                index.map(|i| {
                    let previous = &current[i];
                    CodeSettings {
                        algorithm: previous.algorithm,
                        digits: previous.digits,
                        period: previous.period,
                    }
                })
            })
            .context("TOTP parameters are required")?;
        validate_parameters(settings.algorithm, settings.digits, settings.period)?;
        for other in current.iter().filter(|a| Some(a.id.as_str()) != edit.id) {
            ensure!(
                !(other.issuer.trim().eq_ignore_ascii_case(issuer)
                    && other.name.trim().eq_ignore_ascii_case(name)),
                "a TOTP account with the same issuer and name already exists"
            );
            if let Some(secret) = &replacement
                && let Some(existing) = self.secrets.get(&other.id)?
                && Zeroizing::new(normalize_secret(&existing)) == *secret
            {
                bail!("a TOTP account with the same secret already exists");
            }
        }
        let account = TotpAccount {
            id: match edit.id {
                Some(id) => id.to_owned(),
                None => crate::persistence::random_uuid()?.to_string(),
            },
            issuer: issuer.to_owned(),
            name: name.to_owned(),
            algorithm: settings.algorithm,
            digits: settings.digits,
            period: settings.period,
        };
        let mut candidate = current.to_vec();
        if let Some(index) = index {
            candidate[index] = account.clone();
        } else {
            candidate.push(account.clone());
        }
        let change = if let Some(after) = replacement {
            let before = if index.is_some() {
                Some(
                    self.secrets
                        .get(&account.id)?
                        .context("the TOTP secret does not exist")?,
                )
            } else {
                None
            };
            Some(Change {
                id: account.id.clone(),
                before,
                after: Some(after),
            })
        } else {
            None
        };
        transaction.commit(candidate, change.as_slice())?;
        Ok(account)
    }

    /// Deletes one account and its credential.
    ///
    /// # Errors
    ///
    /// Returns an error on credential or metadata failure.
    pub fn delete(&self, id: &str) -> Result<bool> {
        self.delete_many(&[id.to_owned()]).map(|count| count > 0)
    }

    /// Moves an account one position in the user-defined management order.
    ///
    /// # Errors
    ///
    /// Returns an error when the account does not exist or the updated
    /// metadata cannot be committed.
    pub fn move_account(&self, id: &str, direction: i32) -> Result<bool> {
        if !matches!(direction, -1 | 1) {
            bail!("the TOTP move direction is invalid");
        }
        let transaction = self.transaction();
        let mut candidate = transaction.base.to_vec();
        let index = candidate
            .iter()
            .position(|account| account.id == id)
            .ok_or_else(|| anyhow!("the TOTP account does not exist"))?;
        let target = if direction < 0 {
            index.checked_sub(1)
        } else {
            index
                .checked_add(1)
                .filter(|target| *target < candidate.len())
        };
        let Some(target) = target else {
            return Ok(false);
        };
        candidate.swap(index, target);
        transaction.commit(candidate, &[])?;
        Ok(true)
    }

    /// Deletes several accounts and credentials as one recoverable
    /// transaction.
    ///
    /// # Errors
    ///
    /// Returns an error when a credential operation or metadata commit fails.
    pub fn delete_many(&self, ids: &[String]) -> Result<usize> {
        let ids: HashSet<_> = ids.iter().collect();
        let transaction = self.transaction();
        let mut candidate = Vec::new();
        let mut changes = Vec::new();
        let mut count = 0;
        for account in transaction.base.iter() {
            if ids.contains(&account.id) {
                count += 1;
                if let Some(secret) = self.secrets.get(&account.id)? {
                    changes.push(Change {
                        id: account.id.clone(),
                        before: Some(secret),
                        after: None,
                    });
                }
            } else {
                candidate.push(account.clone());
            }
        }
        if count > 0 {
            transaction.commit(candidate, &changes)?;
        }
        Ok(count)
    }

    /// Generates the current code for an account using the system clock.
    ///
    /// # Errors
    ///
    /// Returns an error when the account does not exist, the credential service
    /// cannot provide its secret, or the system time and TOTP parameters are invalid.
    pub fn current_code(&self, id: &str) -> Result<Zeroizing<String>> {
        self.current_code_with_validity(id).map(|code| code.value)
    }

    /// Generates the current code together with its remaining validity.
    ///
    /// # Errors
    ///
    /// Returns an error when the account, secret, clock or parameters are
    /// unavailable.
    pub fn current_code_with_validity(&self, id: &str) -> Result<CurrentCode> {
        self.code_with_clock(id, || {
            Ok(SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .context("the system time is earlier than the Unix epoch")?
                .as_secs())
        })
    }

    fn code_with_clock(&self, id: &str, now: impl FnOnce() -> Result<u64>) -> Result<CurrentCode> {
        let transaction = self.transaction();
        let account = transaction
            .base
            .iter()
            .find(|account| account.id == id)
            .context("the TOTP account does not exist")?;
        let secret = self
            .secrets
            .get(id)?
            .context("the TOTP secret does not exist")?;
        // Keyring access may wait on an unlock prompt across a period boundary.
        let timestamp = now()?;
        let value = generate_code(
            &secret,
            timestamp,
            account.period,
            account.digits,
            account.algorithm,
        )?;
        Ok(CurrentCode {
            value: Zeroizing::new(value),
            valid_for_seconds: account.period - timestamp % account.period,
            valid_until: UNIX_EPOCH
                .checked_add(std::time::Duration::from_secs(
                    timestamp.saturating_add(account.period - timestamp % account.period),
                ))
                .context("the TOTP expiry is outside the system clock range")?,
        })
    }

    fn persist(&self, accounts: &[TotpAccount]) -> Result<()> {
        let config = TotpConfig {
            version: config_version(),
            accounts: accounts.to_vec(),
        };
        crate::persistence::write_state(&self.path, &config)
    }
}

fn config_version() -> u32 {
    1
}

fn default_digits() -> u32 {
    6
}

fn default_period() -> u64 {
    30
}

fn normalize_secret(secret: &str) -> String {
    let mut normalized = String::with_capacity(secret.len());
    normalized.extend(secret.chars().filter(|c| !c.is_whitespace() && *c != '-'));
    normalized.truncate(normalized.trim_end_matches('=').len());
    normalized.make_ascii_uppercase();
    normalized
}

fn validate_secret(secret: &str) -> Result<()> {
    let normalized = Zeroizing::new(normalize_secret(secret));
    if normalized.is_empty() {
        bail!("the TOTP secret must not be empty");
    }
    let decoded = Zeroizing::new(
        BASE32_NOPAD
            .decode(normalized.as_bytes())
            .context("the TOTP secret is not valid Base32")?,
    );
    if decoded.len() < 10 {
        bail!("the TOTP secret is too short");
    }
    Ok(())
}

fn validate_parameters(_algorithm: Algorithm, digits: u32, period: u64) -> Result<()> {
    if !(6..=8).contains(&digits) {
        bail!("the TOTP digit count must be between 6 and 8");
    }
    if !(5..=300).contains(&period) {
        bail!("the TOTP refresh period must be between 5 and 300 seconds");
    }
    Ok(())
}

fn generate_code(
    secret: &str,
    timestamp: u64,
    period: u64,
    digits: u32,
    algorithm: Algorithm,
) -> Result<String> {
    if period == 0 || !(6..=8).contains(&digits) {
        bail!("invalid TOTP parameters");
    }
    let normalized = Zeroizing::new(normalize_secret(secret));
    let key = Zeroizing::new(
        BASE32_NOPAD
            .decode(normalized.as_bytes())
            .context("the TOTP secret is not valid Base32")?,
    );
    let counter = (timestamp / period).to_be_bytes();

    macro_rules! sign {
        ($digest:ty) => {{
            let mut mac = <Hmac<$digest> as hmac::KeyInit>::new_from_slice(&key)
                .map_err(|_| anyhow!("invalid TOTP secret"))?;
            mac.update(&counter);
            mac.finalize().into_bytes().to_vec()
        }};
    }
    let mut digest = match algorithm {
        Algorithm::Sha1 => sign!(Sha1),
        Algorithm::Sha256 => sign!(Sha256),
        Algorithm::Sha512 => sign!(Sha512),
    };

    let offset = usize::from(digest[digest.len() - 1] & 0x0f);
    let binary = (u32::from(digest[offset] & 0x7f) << 24)
        | (u32::from(digest[offset + 1]) << 16)
        | (u32::from(digest[offset + 2]) << 8)
        | u32::from(digest[offset + 3]);
    digest.zeroize();
    let modulus = 10_u32.pow(digits);
    Ok(format!(
        "{:0width$}",
        binary % modulus,
        width = digits as usize
    ))
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{
            Arc, Mutex,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
    };

    use anyhow::{Result, bail};
    use data_encoding::BASE32_NOPAD;
    use zeroize::Zeroizing;

    use super::{
        Algorithm, SecretStore, TotpRepository, generate_code, normalize_secret,
        parse_provisioning_uri,
    };

    #[derive(Default)]
    struct MemorySecretStore {
        secrets: Mutex<HashMap<String, String>>,
        fail_delete: AtomicBool,
        fail_read_id: Mutex<Option<String>>,
        fail_delete_id: Mutex<Option<String>>,
        fail_write_at: AtomicUsize,
        reads: AtomicUsize,
        writes: AtomicUsize,
    }

    impl SecretStore for MemorySecretStore {
        fn get(&self, id: &str) -> Result<Option<Zeroizing<String>>> {
            self.reads.fetch_add(1, Ordering::Relaxed);
            if self.fail_read_id.lock().unwrap().as_deref() == Some(id) {
                bail!("injected secret read failure");
            }
            Ok(self
                .secrets
                .lock()
                .unwrap()
                .get(id)
                .cloned()
                .map(Zeroizing::new))
        }

        fn set(&self, id: &str, secret: &str) -> Result<()> {
            let write = self.writes.fetch_add(1, Ordering::Relaxed) + 1;
            if self.fail_write_at.load(Ordering::Relaxed) == write {
                bail!("injected secret write failure");
            }
            self.secrets
                .lock()
                .unwrap()
                .insert(id.to_owned(), secret.to_owned());
            Ok(())
        }

        fn delete(&self, id: &str) -> Result<bool> {
            if self.fail_delete.load(Ordering::Acquire)
                || self.fail_delete_id.lock().unwrap().as_deref() == Some(id)
            {
                bail!("injected credential deletion failure");
            }
            Ok(self.secrets.lock().unwrap().remove(id).is_some())
        }
    }

    #[test]
    fn normalizes_human_entered_secret() {
        assert_eq!(
            normalize_secret("jbsw-y3dp ehpk3pxp===="),
            "JBSWY3DPEHPK3PXP"
        );
    }

    #[test]
    fn parses_standard_provisioning_uri_and_advanced_parameters() {
        let provisioning = parse_provisioning_uri(
            "otpauth://totp/Example%20Inc:ada%40example.com?secret=jbswy3dpehpk3pxp&issuer=Example%20Inc&algorithm=SHA256&digits=8&period=60",
        )
        .unwrap();
        assert_eq!(provisioning.issuer, "Example Inc");
        assert_eq!(provisioning.name, "ada@example.com");
        assert_eq!(provisioning.secret.as_str(), "JBSWY3DPEHPK3PXP");
        assert_eq!(provisioning.algorithm, Algorithm::Sha256);
        assert_eq!(provisioning.digits, 8);
        assert_eq!(provisioning.period, 60);
    }

    #[test]
    fn ambiguous_provisioning_parameters_are_rejected_without_echoing_secrets() {
        for extra in [
            "%73ecret=private-value",
            "period=60&period=90",
            "issuer=First&issuer=Second",
        ] {
            let uri = format!("otpauth://totp/Example?secret=JBSWY3DPEHPK3PXP&{extra}");
            let Err(error) = parse_provisioning_uri(&uri) else {
                panic!("accepted a duplicate field")
            };
            assert!(
                error
                    .to_string()
                    .starts_with("duplicate TOTP URI parameter:")
            );
            assert!(!error.to_string().contains("private-value"));
        }
    }

    #[test]
    fn rejects_hotp_public_parameters_and_duplicate_labels() {
        assert!(
            parse_provisioning_uri("otpauth://hotp/Example:user?secret=JBSWY3DPEHPK3PXP&counter=0")
                .is_err()
        );
        assert!(
            parse_provisioning_uri("otpauth://totp/Example:user?secret=JBSWY3DPEHPK3PXP&digits=9")
                .is_err()
        );

        let path = std::env::temp_dir().join(format!("oksyd-totp-{}.json", uuid::Uuid::new_v4()));
        let repository =
            TotpRepository::load_with_store(path.clone(), Arc::new(MemorySecretStore::default()))
                .unwrap();
        repository
            .add("Example", "Ada", "JBSWY3DPEHPK3PXP")
            .unwrap();
        assert!(
            repository
                .add("example", "ada", "JBSWY3DPEHPK3PXP")
                .is_err()
        );
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn rejects_duplicate_secrets_even_when_human_formatting_differs() {
        let path = std::env::temp_dir().join(format!("oksyd-totp-{}.json", uuid::Uuid::new_v4()));
        let repository =
            TotpRepository::load_with_store(path.clone(), Arc::new(MemorySecretStore::default()))
                .unwrap();
        repository
            .add("Example", "Ada", "JBSWY3DPEHPK3PXP")
            .unwrap();

        assert!(
            repository
                .add("Another", "Grace", "jbsw-y3dp ehpk-3pxp====")
                .is_err()
        );
        assert_eq!(repository.accounts().len(), 1);
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn account_order_and_bulk_deletion_commit_as_transactions() {
        let path = std::env::temp_dir().join(format!("oksyd-totp-{}.json", uuid::Uuid::new_v4()));
        let secrets = Arc::new(MemorySecretStore::default());
        let repository = TotpRepository::load_with_store(path.clone(), secrets.clone()).unwrap();
        let first = repository
            .add("Example", "Ada", "JBSWY3DPEHPK3PXP")
            .unwrap();
        let second = repository
            .add("Example", "Grace", "GEZDGNBVGY3TQOJQ")
            .unwrap();
        let third = repository
            .add("Example", "Linus", "MFRGGZDFMZTWQ2LK")
            .unwrap();

        assert!(repository.move_account(&third.id, -1).unwrap());
        assert_eq!(
            repository
                .accounts()
                .iter()
                .map(|account| account.name.as_str())
                .collect::<Vec<_>>(),
            ["Ada", "Linus", "Grace"]
        );
        assert_eq!(
            repository
                .delete_many(&[first.id.clone(), third.id.clone()])
                .unwrap(),
            2
        );
        assert_eq!(
            repository
                .accounts()
                .iter()
                .map(|account| account.id.as_str())
                .collect::<Vec<_>>(),
            [second.id.as_str()]
        );
        assert!(!secrets.secrets.lock().unwrap().contains_key(&first.id));
        assert!(!secrets.secrets.lock().unwrap().contains_key(&third.id));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn matches_rfc_6238_vectors_at_59_seconds() {
        let sha1 = BASE32_NOPAD.encode(b"12345678901234567890");
        let sha256 = BASE32_NOPAD.encode(b"12345678901234567890123456789012");
        let sha512 = BASE32_NOPAD
            .encode(b"1234567890123456789012345678901234567890123456789012345678901234");

        assert_eq!(
            generate_code(&sha1, 59, 30, 8, Algorithm::Sha1).unwrap(),
            "94287082"
        );
        assert_eq!(
            generate_code(&sha256, 59, 30, 8, Algorithm::Sha256).unwrap(),
            "46119246"
        );
        assert_eq!(
            generate_code(&sha512, 59, 30, 8, Algorithm::Sha512).unwrap(),
            "90693936"
        );
    }

    #[test]
    fn account_update_and_delete_keep_metadata_and_secret_consistent() {
        let path = std::env::temp_dir().join(format!("oksyd-totp-{}.json", uuid::Uuid::new_v4()));
        let secrets = Arc::new(MemorySecretStore::default());
        let repository = TotpRepository::load_with_store(path.clone(), secrets.clone()).unwrap();

        let account = repository
            .add("Example", "first@example.com", "JBSWY3DPEHPK3PXP")
            .unwrap();
        let updated = repository
            .update(&account.id, "Example", "second@example.com", None)
            .unwrap();
        assert_eq!(updated.name, "second@example.com");
        assert!(secrets.secrets.lock().unwrap().contains_key(&account.id));

        assert!(repository.delete(&account.id).unwrap());
        assert_eq!(repository.accounts().len(), 0);
        assert!(!secrets.secrets.lock().unwrap().contains_key(&account.id));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn failed_read_or_delete_of_later_entry_leaves_the_whole_batch_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        let secrets = Arc::new(MemorySecretStore::default());
        let repo = TotpRepository::load_with_store(path.clone(), secrets.clone()).unwrap();
        let first = repo.add("", "a", "JBSWY3DPEHPK3PXP").unwrap();
        let second = repo.add("", "b", "GEZDGNBVGY3TQOJQ").unwrap();
        let ids = [first.id.clone(), second.id.clone()];
        let before = secrets.secrets.lock().unwrap().clone();
        let stored = std::fs::read(&path).unwrap();
        let snapshot = repo.snapshot();

        secrets
            .fail_read_id
            .lock()
            .unwrap()
            .replace(second.id.clone());
        assert!(repo.delete_many(&ids).is_err());
        assert_eq!(*secrets.secrets.lock().unwrap(), before);
        secrets.fail_read_id.lock().unwrap().take();
        secrets.fail_delete_id.lock().unwrap().replace(second.id);
        assert!(repo.delete_many(&ids).is_err());
        assert_eq!(*secrets.secrets.lock().unwrap(), before);
        assert_eq!(std::fs::read(&path).unwrap(), stored);
        assert!(Arc::ptr_eq(&snapshot, &repo.snapshot()));
    }

    #[test]
    fn rollback_keeps_restoring_earlier_credentials_after_a_restore_failure() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("accounts.json");
        let secrets = Arc::new(MemorySecretStore::default());
        let repo = TotpRepository::load_with_store(path, secrets.clone()).unwrap();
        let first = repo.add("", "a", "JBSWY3DPEHPK3PXP").unwrap();
        let second = repo.add("", "b", "GEZDGNBVGY3TQOJQ").unwrap();
        let third = repo.add("", "c", "MFRGGZDFMZTWQ2LK").unwrap();
        secrets
            .fail_delete_id
            .lock()
            .unwrap()
            .replace(third.id.clone());
        secrets.fail_write_at.store(4, Ordering::Relaxed);
        let error = repo
            .delete_many(&[first.id.clone(), second.id, third.id])
            .unwrap_err();
        assert!(error.to_string().contains("roll back 1"));
        assert!(secrets.secrets.lock().unwrap().contains_key(&first.id));
        assert_eq!(repo.accounts().len(), 3);
    }

    #[test]
    fn clock_is_sampled_after_the_secret_is_available() {
        let dir = tempfile::tempdir().unwrap();
        let secrets = Arc::new(MemorySecretStore::default());
        let repo =
            TotpRepository::load_with_store(dir.path().join("accounts.json"), secrets.clone())
                .unwrap();
        let account = repo.add("", "a", "JBSWY3DPEHPK3PXP").unwrap();
        let code = repo
            .code_with_clock(&account.id, || {
                assert_eq!(secrets.reads.load(Ordering::Relaxed), 1);
                Ok(60)
            })
            .unwrap();
        assert_eq!(code.valid_for_seconds, 30);
    }

    #[test]
    fn credential_deletion_failure_never_hides_the_account() {
        let path = std::env::temp_dir().join(format!("oksyd-totp-{}.json", uuid::Uuid::new_v4()));
        let secrets = Arc::new(MemorySecretStore::default());
        let repository = TotpRepository::load_with_store(path.clone(), secrets.clone()).unwrap();
        let account = repository
            .add("Example", "account@example.com", "JBSWY3DPEHPK3PXP")
            .unwrap();
        secrets.fail_delete.store(true, Ordering::Release);

        assert!(repository.delete(&account.id).is_err());
        assert_eq!(
            repository.accounts().as_slice(),
            std::slice::from_ref(&account)
        );
        assert!(secrets.secrets.lock().unwrap().contains_key(&account.id));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn metadata_failure_restores_the_deleted_secret() {
        let path = std::env::temp_dir().join(format!("oksyd-totp-{}.json", uuid::Uuid::new_v4()));
        let secrets = Arc::new(MemorySecretStore::default());
        let repository = TotpRepository::load_with_store(path.clone(), secrets.clone()).unwrap();
        let account = repository
            .add("Example", "account@example.com", "JBSWY3DPEHPK3PXP")
            .unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();

        assert!(repository.delete(&account.id).is_err());
        assert_eq!(
            repository.accounts().as_slice(),
            std::slice::from_ref(&account)
        );
        assert!(secrets.secrets.lock().unwrap().contains_key(&account.id));
        std::fs::remove_dir(path).unwrap();
    }

    #[test]
    fn imports_a_v1_backup_and_reproduces_the_account_code() {
        verify_v1_restore(Arc::new(MemorySecretStore::default()));
    }

    #[cfg(target_os = "linux")]
    #[test]
    #[ignore = "requires a disposable GNOME keyring and private D-Bus session"]
    fn restores_v1_backup_with_secret_service() {
        assert_eq!(std::env::var("OKSYD_ISOLATED_KEYRING").as_deref(), Ok("1"));
        verify_v1_restore(Arc::new(super::SystemSecretStore));
    }

    fn verify_v1_restore(secrets: Arc<dyn SecretStore>) {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("v1.backup");
        std::fs::write(
            &backup,
            include_bytes!("../../tests/fixtures/totp-backup-v1.json"),
        )
        .unwrap();
        let path = dir.path().join("accounts.json");
        let repository = TotpRepository::load_with_store(path.clone(), secrets.clone()).unwrap();
        let report = repository
            .import_encrypted(&backup, "correct horse battery staple")
            .unwrap();
        assert_eq!(report.imported, 1);
        drop(repository);
        let repository = TotpRepository::load_with_store(path, secrets).unwrap();
        let account = repository.accounts().pop().unwrap();
        assert_eq!(account.name, "ada@example.com");
        assert_eq!(
            repository
                .code_with_clock(&account.id, || Ok(60))
                .unwrap()
                .value
                .as_str(),
            "36344551"
        );
        assert!(repository.delete(&account.id).unwrap());
        assert!(repository.secrets.get(&account.id).unwrap().is_none());
    }

    #[test]
    fn imports_only_the_reviewed_accounts_in_one_commit() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("backup");
        let password = "correct horse battery staple";
        let source = TotpRepository::load_with_store(
            dir.path().join("source.json"),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        source.add("First", "alice", "JBSWY3DPEHPK3PXP").unwrap();
        source.add("Second", "bob", "GEZDGNBVGY3TQOJQ").unwrap();
        source.export_encrypted(&backup, password).unwrap();

        let path = dir.path().join("target.json");
        let secrets = Arc::new(MemorySecretStore::default());
        let target = TotpRepository::load_with_store(path.clone(), secrets.clone()).unwrap();
        let (_, outdated) = target.prepare_import(&backup, password).unwrap();
        target.add("Third", "carol", "MFRGGZDFMZTWQ2LK").unwrap();
        assert!(target.apply_import(outdated).is_err());
        let before = secrets.secrets.lock().unwrap().clone();
        let stored = std::fs::read(&path).unwrap();
        let (_, fail) = target.prepare_import(&backup, password).unwrap();
        assert_eq!(secrets.reads.load(Ordering::Relaxed), 1);
        secrets.fail_write_at.store(3, Ordering::Relaxed);
        assert!(target.apply_import(fail).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), stored);
        assert_eq!(*secrets.secrets.lock().unwrap(), before);
        assert_eq!(target.accounts().len(), 1);

        let (preview, reviewed) = target.prepare_import(&backup, password).unwrap();
        std::fs::write(&backup, b"replaced file").unwrap();
        assert_eq!(
            target.apply_import(reviewed).unwrap().imported,
            preview.total
        );
        assert_eq!(secrets.reads.load(Ordering::Relaxed), 2);
        assert_eq!(target.accounts().len(), 3);
    }

    #[test]
    fn encrypted_backup_round_trips_and_rejects_wrong_password() {
        let suffix = uuid::Uuid::new_v4();
        let source_path = std::env::temp_dir().join(format!("oksyd-totp-source-{suffix}.json"));
        let target_path = std::env::temp_dir().join(format!("oksyd-totp-target-{suffix}.json"));
        let backup_path = std::env::temp_dir().join(format!("oksyd-totp-{suffix}.backup"));
        let source = TotpRepository::load_with_store(
            source_path.clone(),
            Arc::new(MemorySecretStore::default()),
        )
        .unwrap();
        source
            .add_configured(
                "Example",
                "ada@example.com",
                "JBSWY3DPEHPK3PXP",
                Algorithm::Sha256,
                8,
                60,
            )
            .unwrap();
        assert_eq!(
            source
                .export_encrypted(&backup_path, "correct horse battery staple")
                .unwrap(),
            1
        );

        let target_secrets = Arc::new(MemorySecretStore::default());
        let target =
            TotpRepository::load_with_store(target_path.clone(), target_secrets.clone()).unwrap();
        let preview = target
            .preview_encrypted(&backup_path, "correct horse battery staple")
            .unwrap();
        assert_eq!(preview.total, 1);
        assert_eq!(preview.duplicates, 0);
        assert_eq!(preview.account_labels, ["Example · ada@example.com"]);
        assert!(
            target
                .import_encrypted(&backup_path, "definitely the wrong password")
                .is_err()
        );
        let report = target
            .import_encrypted(&backup_path, "correct horse battery staple")
            .unwrap();
        assert_eq!(report.imported, 1);
        assert_eq!(report.skipped_duplicates, 0);
        assert_eq!(
            target
                .preview_encrypted(&backup_path, "correct horse battery staple")
                .unwrap()
                .duplicates,
            1
        );
        let account = target.accounts().pop().unwrap();
        assert_eq!(account.algorithm, Algorithm::Sha256);
        assert_eq!(account.digits, 8);
        assert_eq!(account.period, 60);
        assert_eq!(
            target_secrets
                .secrets
                .lock()
                .unwrap()
                .get(&account.id)
                .map(String::as_str),
            Some("JBSWY3DPEHPK3PXP")
        );

        std::fs::remove_file(source_path).unwrap();
        std::fs::remove_file(target_path).unwrap();
        std::fs::remove_file(backup_path).unwrap();
    }
}
