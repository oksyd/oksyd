//! A keyring cannot participate in a filesystem transaction. Stage reads
//! before writes, compensate successful operations in reverse on failure,
//! and only publish a new account snapshot after the metadata commit.

use anyhow::{Result, anyhow};
use std::sync::{Arc, MutexGuard};
use zeroize::Zeroizing;

use super::{SecretStore, TotpAccount, TotpRepository};

pub(super) struct Change {
    pub id: String,
    pub before: Option<Zeroizing<String>>,
    pub after: Option<Zeroizing<String>>,
}

impl Change {
    pub(super) fn insert(id: &str, secret: Zeroizing<String>) -> Self {
        Self {
            id: id.to_owned(),
            before: None,
            after: Some(secret),
        }
    }

    fn write(&self, store: &dyn SecretStore, value: Option<&Zeroizing<String>>) -> Result<()> {
        if let Some(secret) = value {
            store.set(&self.id, secret)
        } else {
            store.delete(&self.id).map(|_| ())
        }
    }
}

pub(super) struct Transaction<'a> {
    repository: &'a TotpRepository,
    pub base: Arc<[TotpAccount]>,
    _guard: MutexGuard<'a, ()>,
}

impl TotpRepository {
    pub(super) fn transaction(&self) -> Transaction<'_> {
        let guard = self
            .keyring_gate
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Transaction {
            repository: self,
            base: self.snapshot(),
            _guard: guard,
        }
    }
}

impl Transaction<'_> {
    pub(super) fn commit(self, accounts: Vec<TotpAccount>, changes: &[Change]) -> Result<()> {
        let store = self.repository.secrets.as_ref();
        let mut applied = 0;
        let result = changes
            .iter()
            .try_for_each(|change| {
                change.write(store, change.after.as_ref())?;
                applied += 1;
                Ok::<_, anyhow::Error>(())
            })
            .and_then(|()| self.repository.persist(&accounts));

        if let Err(error) = result {
            let mut failures = Vec::new();
            for change in changes[..applied].iter().rev() {
                if let Err(rollback) = change.write(store, change.before.as_ref()) {
                    failures.push(format!("{rollback:#}"));
                }
            }
            if !failures.is_empty() {
                return Err(anyhow!(
                    "{error:#}; failed to roll back {} TOTP credential(s): {}",
                    failures.len(),
                    failures.join("; ")
                ));
            }
            return Err(error);
        }

        *self
            .repository
            .accounts
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = accounts.into();
        Ok(())
    }
}
