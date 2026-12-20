//! Process-wide host identity for xdg-desktop-portal.
//!
//! ashpd intentionally shares one session-bus connection across its proxies.
//! The host registry permits exactly one application ID per connection, so
//! every Portal-backed feature must share this registration result.

use std::{future::Future, str::FromStr};

use anyhow::{Context, Result};
use futures_util::lock::Mutex;

static HOST_APP_REGISTRATION: PortalRegistration = PortalRegistration::new();

struct PortalRegistration {
    registered: Mutex<bool>,
}

impl PortalRegistration {
    const fn new() -> Self {
        Self {
            registered: Mutex::new(false),
        }
    }

    async fn ensure_with<F, Fut>(&self, register: F) -> Result<()>
    where
        F: FnOnce() -> Fut,
        Fut: Future<Output = Result<()>>,
    {
        let mut registered = self.registered.lock().await;
        if *registered {
            return Ok(());
        }
        register().await?;
        *registered = true;
        Ok(())
    }
}

/// Associates ashpd's shared D-Bus connection with the oksyd application ID.
///
/// A failed attempt is not cached, allowing a development build to recover
/// after its desktop integration is installed.
///
/// # Errors
///
/// Returns an error when the application ID is invalid or the desktop portal
/// cannot associate it with the installed desktop entry.
pub(crate) async fn ensure_host_app_registered() -> Result<()> {
    HOST_APP_REGISTRATION
        .ensure_with(|| async {
            let app_id = ashpd::AppID::from_str(crate::APP_ID).context("invalid application ID")?;
            ashpd::register_host_app(app_id)
                .await
                .context("failed to register oksyd with the desktop portal")
        })
        .await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use anyhow::anyhow;

    use super::PortalRegistration;

    #[test]
    fn successful_registration_is_shared_by_every_consumer() {
        let registration = PortalRegistration::new();
        let calls = AtomicUsize::new(0);

        pollster::block_on(async {
            registration
                .ensure_with(|| async {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                })
                .await
                .unwrap();
            registration
                .ensure_with(|| async {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                })
                .await
                .unwrap();
        });

        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn failed_registration_can_be_retried_after_installation() {
        let registration = PortalRegistration::new();
        let calls = AtomicUsize::new(0);

        pollster::block_on(async {
            assert!(
                registration
                    .ensure_with(|| async {
                        calls.fetch_add(1, Ordering::Relaxed);
                        Err(anyhow!("desktop entry missing"))
                    })
                    .await
                    .is_err()
            );
            registration
                .ensure_with(|| async {
                    calls.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                })
                .await
                .unwrap();
        });

        assert_eq!(calls.load(Ordering::Relaxed), 2);
    }
}
