use std::path::Path;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use passkey_authenticator::{Authenticator, UiHint, UserCheck, UserValidationMethod};
use passkey_client::{Client, DefaultClientData, WebauthnError};
use passkey_crypto::rust_crypto::RustCryptoBackend;
use passkey_types::{
    Passkey,
    ctap2::{Aaguid, Ctap2Error},
    webauthn::{
        AuthenticatorAttachment, AuthenticatorTransport, CredentialCreationOptions,
        CredentialRequestOptions, PublicKeyCredentialType,
    },
};
use url::Url;

use super::{
    protocol::{NativeRequest, NativeResponse, Operation},
    vault::{VaultSession, VaultStore, exists},
};

pub struct PromptContext {
    pub operation: Operation,
    pub origin: String,
    pub rp_id: String,
    pub rp_name: String,
    pub account_name: String,
    pub allow_credential_ids: Option<Vec<Vec<u8>>>,
    pub vault_exists: bool,
    pub blocking_reason: Option<BlockingReason>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BlockingReason {
    VaultNotConfigured,
}

/// Semantic messages emitted by the `WebAuthn` domain.
///
/// The engine owns these cases, while an outer adapter decides how they are
/// presented in the active user language.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WebAuthnMessage {
    InvalidRegistrationOptions,
    ExternalAuthenticatorRequired,
    RpScopeInvalid,
    InvalidAuthenticationOptions,
    UserSelectedFirefox,
    UserCancelled,
    InternalAuthorizationError,
    SecurityValidationFailed,
    CredentialNotFound,
    UnsupportedCapability,
    InvalidParameters,
    RelatedOriginRequiresFirefox,
    OperationIncomplete,
    OperationFailed,
}

/// Presentation port used by the domain to obtain localized protocol messages.
pub trait WebAuthnMessages {
    fn text(&self, message: WebAuthnMessage) -> &'static str;
}

pub enum Authorization {
    Approved(VaultSession),
    Fallback,
    Denied,
}

pub trait Authorizer {
    /// Obtains explicit user authorization and unlocks the encrypted vault.
    ///
    /// # Errors
    ///
    /// Returns an error if the authorization UI or vault cannot be used.
    fn authorize(&self, context: &PromptContext, vault_path: &Path) -> Result<Authorization>;
}

/// Processes a single `WebAuthn` operation from the Firefox extension.
///
/// # Errors
///
/// Returns only local processing failures that cannot be represented as a
/// `WebAuthn` `DOMException`. Protocol and `WebAuthn` failures are returned as normal
/// Native Messaging responses.
pub fn process(
    request: NativeRequest,
    vault_path: &Path,
    authorizer: &impl Authorizer,
    messages: &impl WebAuthnMessages,
) -> Result<NativeResponse> {
    let id = request.id.clone();
    if let Err(error) = request.validate() {
        return Ok(NativeResponse::error(
            id,
            "TypeError",
            error.to_string(),
            false,
        ));
    }

    let origin = match validate_origin(&request.origin) {
        Ok(origin) => origin,
        Err(error) => {
            return Ok(NativeResponse::error(
                id,
                "SecurityError",
                error.to_string(),
                false,
            ));
        }
    };

    match request.operation {
        Operation::Create => process_create(request, &origin, vault_path, authorizer, messages),
        Operation::Get => process_get(request, &origin, vault_path, authorizer, messages),
    }
}

fn process_create(
    request: NativeRequest,
    origin: &Url,
    vault_path: &Path,
    authorizer: &impl Authorizer,
    messages: &impl WebAuthnMessages,
) -> Result<NativeResponse> {
    let id = request.id;
    let Ok(options) = serde_json::from_value::<CredentialCreationOptions>(request.options) else {
        // A serde error can contain the website's original field value.
        crate::diagnostics::warn("passkey registration options", "invalid request");
        return Ok(NativeResponse::error(
            id,
            "TypeError",
            messages.text(WebAuthnMessage::InvalidRegistrationOptions),
            false,
        ));
    };

    let supports_es256 = options
        .public_key
        .pub_key_cred_params
        .iter()
        .any(|parameters| {
            parameters.ty == PublicKeyCredentialType::PublicKey
                && parameters.alg == coset::iana::Algorithm::ES256
        });
    if !supports_es256 {
        return Ok(NativeResponse::error(
            id,
            "NotSupportedError",
            messages.text(WebAuthnMessage::UnsupportedCapability),
            true,
        ));
    }

    if options
        .public_key
        .authenticator_selection
        .as_ref()
        .and_then(|selection| selection.authenticator_attachment)
        == Some(AuthenticatorAttachment::CrossPlatform)
    {
        return Ok(NativeResponse::error(
            id,
            "NotAllowedError",
            messages.text(WebAuthnMessage::ExternalAuthenticatorRequired),
            true,
        ));
    }

    let context = PromptContext {
        operation: Operation::Create,
        origin: origin.origin().ascii_serialization(),
        rp_id: options
            .public_key
            .rp
            .id
            .clone()
            .unwrap_or_else(|| origin.domain().unwrap_or_default().to_owned()),
        rp_name: options.public_key.rp.name.clone(),
        account_name: options.public_key.user.name.clone(),
        allow_credential_ids: None,
        vault_exists: exists(vault_path),
        blocking_reason: None,
    };
    if !rp_is_same_or_parent(origin, &context.rp_id) {
        return Ok(NativeResponse::error(
            id,
            "SecurityError",
            messages.text(WebAuthnMessage::RpScopeInvalid),
            false,
        ));
    }
    let authorization = authorizer.authorize(&context, vault_path)?;
    let Authorization::Approved(mut session) = authorization else {
        return Ok(authorization_rejection(id, &authorization, messages));
    };

    let store = std::mem::take(&mut session.store);
    let authenticator = vault_authenticator(store)?;
    let mut client = Client::new(authenticator).allows_insecure_localhost(true);
    let result = pollster::block_on(client.register(origin, options, DefaultClientData));
    match result {
        Ok(credential) => {
            session.store = std::mem::take(client.authenticator_mut().store_mut());
            session.persist()?;
            Ok(NativeResponse::success(
                id,
                serde_json::to_value(credential)
                    .context("failed to encode the passkey registration result")?,
            ))
        }
        Err(error) => Ok(webauthn_error(id, &error, messages)),
    }
}

fn process_get(
    request: NativeRequest,
    origin: &Url,
    vault_path: &Path,
    authorizer: &impl Authorizer,
    messages: &impl WebAuthnMessages,
) -> Result<NativeResponse> {
    let id = request.id;
    let Ok(options) = serde_json::from_value::<CredentialRequestOptions>(request.options) else {
        crate::diagnostics::warn("passkey authentication options", "invalid request");
        return Ok(NativeResponse::error(
            id,
            "TypeError",
            messages.text(WebAuthnMessage::InvalidAuthenticationOptions),
            false,
        ));
    };
    let vault_exists = exists(vault_path);
    let context =
        PromptContext {
            operation: Operation::Get,
            origin: origin.origin().ascii_serialization(),
            rp_id: options
                .public_key
                .rp_id
                .clone()
                .unwrap_or_else(|| origin.domain().unwrap_or_default().to_owned()),
            rp_name: origin.domain().unwrap_or_default().to_owned(),
            account_name: String::new(),
            allow_credential_ids: options.public_key.allow_credentials.as_ref().map(
                |credentials| {
                    credentials
                        .iter()
                        .map(|credential| credential.id.to_vec())
                        .collect()
                },
            ),
            vault_exists,
            blocking_reason: (!vault_exists).then_some(BlockingReason::VaultNotConfigured),
        };
    if !rp_is_same_or_parent(origin, &context.rp_id) {
        return Ok(NativeResponse::error(
            id,
            "SecurityError",
            messages.text(WebAuthnMessage::RpScopeInvalid),
            false,
        ));
    }
    let authorization = authorizer.authorize(&context, vault_path)?;
    let Authorization::Approved(mut session) = authorization else {
        return Ok(authorization_rejection(id, &authorization, messages));
    };

    let store = std::mem::take(&mut session.store);
    let authenticator = vault_authenticator(store)?;
    let mut client = Client::new(authenticator).allows_insecure_localhost(true);
    match pollster::block_on(client.authenticate(origin, options, DefaultClientData)) {
        Ok(credential) => {
            session.store = std::mem::take(client.authenticator_mut().store_mut());
            session.persist()?;
            Ok(NativeResponse::success(
                id,
                serde_json::to_value(credential)
                    .context("failed to encode the passkey authentication result")?,
            ))
        }
        Err(error) => Ok(webauthn_error(id, &error, messages)),
    }
}

fn vault_authenticator(
    store: VaultStore,
) -> Result<Authenticator<VaultStore, PreauthorizedUser, RustCryptoBackend>> {
    let mut authenticator = Authenticator::new(
        Aaguid::new_empty(),
        store,
        PreauthorizedUser,
        RustCryptoBackend,
    )
    .transports(vec![AuthenticatorTransport::Internal]);
    authenticator
        .set_algorithms(&[coset::iana::Algorithm::ES256])
        .map_err(|error| anyhow::anyhow!("failed to enable ES256 for the vault: {error:?}"))?;
    Ok(authenticator)
}

struct PreauthorizedUser;

#[async_trait]
impl UserValidationMethod for PreauthorizedUser {
    type PasskeyItem = Passkey;

    async fn check_user<'a>(
        &self,
        _hint: UiHint<'a, Self::PasskeyItem>,
        presence: bool,
        verification: bool,
    ) -> Result<UserCheck, Ctap2Error> {
        Ok(UserCheck {
            presence,
            verification,
        })
    }

    fn is_presence_enabled(&self) -> bool {
        true
    }

    fn is_verification_enabled(&self) -> Option<bool> {
        Some(true)
    }
}

fn validate_origin(value: &str) -> Result<Url> {
    let origin = Url::parse(value).context("the website origin is not a valid URL")?;
    if origin.host_str().is_none() {
        bail!("the website origin has no host name");
    }
    if origin.scheme() != "https"
        && !(origin.scheme() == "http" && origin.domain() == Some("localhost"))
    {
        bail!("passkeys are only available to HTTPS websites and localhost");
    }
    if origin.origin().ascii_serialization() != value {
        bail!("expected a serialized website origin");
    }
    Ok(origin)
}

fn rp_is_same_or_parent(origin: &Url, rp_id: &str) -> bool {
    let Some(origin_domain) = origin.domain() else {
        return false;
    };
    let origin_domain = origin_domain.trim_end_matches('.').to_ascii_lowercase();
    let Some(rp_id) = canonicalize_rp_id(rp_id) else {
        return false;
    };

    if origin_domain == rp_id {
        return true;
    }

    origin_domain
        .strip_suffix(&rp_id)
        .is_some_and(|prefix| prefix.ends_with('.'))
        // A plain DNS suffix is not necessarily a registrable domain. Without
        // this check values such as `com` or `co.uk` would scope a credential
        // across unrelated relying parties.
        && psl::domain_str(&rp_id).is_some()
}

fn canonicalize_rp_id(value: &str) -> Option<String> {
    if value.is_empty()
        || value.contains(['/', '\\', ':', '@', '#', '?', '%'])
        || value.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }

    // Reuse the URL parser's IDNA processing instead of attempting to
    // normalize Unicode host names independently.
    let url::Host::Domain(domain) = url::Host::parse(value).ok()? else {
        return None;
    };
    let domain = domain.strip_suffix('.').unwrap_or(&domain);
    (!domain.split('.').any(str::is_empty)).then(|| domain.to_owned())
}

fn authorization_rejection(
    id: String,
    authorization: &Authorization,
    messages: &impl WebAuthnMessages,
) -> NativeResponse {
    match authorization {
        Authorization::Fallback => NativeResponse::error(
            id,
            "NotAllowedError",
            messages.text(WebAuthnMessage::UserSelectedFirefox),
            true,
        ),
        Authorization::Denied => NativeResponse::error(
            id,
            "NotAllowedError",
            messages.text(WebAuthnMessage::UserCancelled),
            false,
        ),
        Authorization::Approved(_) => NativeResponse::error(
            id,
            "UnknownError",
            messages.text(WebAuthnMessage::InternalAuthorizationError),
            false,
        ),
    }
}

fn webauthn_error(
    id: String,
    error: &WebauthnError,
    messages: &impl WebAuthnMessages,
) -> NativeResponse {
    let (name, message, fallback) = match error {
        WebauthnError::OriginMissingDomain
        | WebauthnError::OriginRpMissmatch
        | WebauthnError::UnprotectedOrigin
        | WebauthnError::InvalidRpId => (
            "SecurityError",
            messages.text(WebAuthnMessage::SecurityValidationFailed),
            false,
        ),
        WebauthnError::CredentialNotFound => (
            "NotAllowedError",
            messages.text(WebAuthnMessage::CredentialNotFound),
            false,
        ),
        WebauthnError::NotSupportedError => (
            "NotSupportedError",
            messages.text(WebAuthnMessage::UnsupportedCapability),
            false,
        ),
        WebauthnError::SyntaxError | WebauthnError::ValidationError { .. } => (
            "TypeError",
            messages.text(WebAuthnMessage::InvalidParameters),
            false,
        ),
        WebauthnError::RequiresRelatedOriginsSupport
        | WebauthnError::FetcherError
        | WebauthnError::RedirectError
        | WebauthnError::ExceedsMaxLabelLimit => (
            "NotSupportedError",
            messages.text(WebAuthnMessage::RelatedOriginRequiresFirefox),
            false,
        ),
        WebauthnError::AuthenticatorError(_) => (
            "NotAllowedError",
            messages.text(WebAuthnMessage::OperationIncomplete),
            false,
        ),
        _ => (
            "NotAllowedError",
            messages.text(WebAuthnMessage::OperationFailed),
            false,
        ),
    };
    NativeResponse::error(id, name, message, fallback)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use serde_json::json;

    use super::{
        Authorization, Authorizer, BlockingReason, PromptContext, WebAuthnMessage,
        WebAuthnMessages, process, rp_is_same_or_parent,
    };
    use crate::passkeys::{
        protocol::{NativeRequest, Operation},
        vault::VaultSession,
    };

    struct PasswordAuthorizer;

    struct TestMessages;

    impl WebAuthnMessages for TestMessages {
        fn text(&self, _message: WebAuthnMessage) -> &'static str {
            "WebAuthn operation failed"
        }
    }

    impl Authorizer for PasswordAuthorizer {
        fn authorize(
            &self,
            context: &PromptContext,
            vault_path: &Path,
        ) -> anyhow::Result<Authorization> {
            let mut session = if context.vault_exists {
                VaultSession::open(vault_path.to_path_buf(), "correct horse battery staple")?
            } else {
                VaultSession::create(vault_path.to_path_buf(), "correct horse battery staple")?
            };
            if matches!(context.operation, Operation::Get) {
                let summary = session
                    .summaries_for(&context.rp_id, context.allow_credential_ids.as_deref())
                    .into_iter()
                    .next()
                    .expect("credential created by registration");
                session.select_credential(Some(summary.credential_id));
            }
            Ok(Authorization::Approved(session))
        }
    }

    struct UnavailableAuthorizer;

    struct UnexpectedAuthorizer;

    impl Authorizer for UnexpectedAuthorizer {
        fn authorize(
            &self,
            _context: &PromptContext,
            _vault_path: &Path,
        ) -> anyhow::Result<Authorization> {
            panic!("unsupported registration must fail before prompting")
        }
    }

    impl Authorizer for UnavailableAuthorizer {
        fn authorize(
            &self,
            context: &PromptContext,
            _vault_path: &Path,
        ) -> anyhow::Result<Authorization> {
            assert!(!context.vault_exists);
            assert_eq!(
                context.blocking_reason,
                Some(BlockingReason::VaultNotConfigured)
            );
            Ok(Authorization::Denied)
        }
    }

    #[test]
    fn native_requests_only_accept_serialized_origins_and_domain_rp_ids() {
        let origin = super::validate_origin("https://login.example.com:8443").unwrap();
        assert!(super::validate_origin("http://localhost:3000").is_ok());
        for value in [
            "https://login.example.com/account",
            "https://login.example.com?token=example",
            "https://user@login.example.com",
            "http://login.example.com",
        ] {
            assert!(super::validate_origin(value).is_err());
        }
        for value in [
            "example.com?query",
            "example.com#id",
            "example.com\\path",
            "example.com..",
            " example.com",
        ] {
            assert!(!rp_is_same_or_parent(&origin, value));
        }
    }

    #[test]
    fn rp_scope_requires_a_dns_label_boundary() {
        let legitimate = url::Url::parse("https://login.example.com").unwrap();
        let lookalike = url::Url::parse("https://notexample.com").unwrap();

        assert!(rp_is_same_or_parent(&legitimate, "login.example.com"));
        assert!(rp_is_same_or_parent(&legitimate, "example.com"));
        assert!(!rp_is_same_or_parent(&lookalike, "example.com"));
        assert!(!rp_is_same_or_parent(&legitimate, "com"));
        assert!(!rp_is_same_or_parent(&legitimate, "COM."));
        assert!(!rp_is_same_or_parent(&legitimate, "https://example.com"));
        assert!(!rp_is_same_or_parent(&legitimate, "127.0.0.1"));
    }

    #[test]
    fn rp_scope_respects_multi_label_public_suffixes_and_idna() {
        let origin = url::Url::parse("https://login.example.co.uk").unwrap();
        assert!(rp_is_same_or_parent(&origin, "example.co.uk"));
        assert!(!rp_is_same_or_parent(&origin, "co.uk"));

        let origin = url::Url::parse("https://login.xn--bcher-kva.example").unwrap();
        assert!(rp_is_same_or_parent(&origin, "bücher.example"));
        assert!(!rp_is_same_or_parent(&origin, "example"));
    }

    #[test]
    fn completes_a_registration_and_authentication_ceremony() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let create = NativeRequest {
            version: 1,
            client_version: env!("CARGO_PKG_VERSION").into(),
            id: "create-1".into(),
            operation: Operation::Create,
            origin: "https://login.example.com".into(),
            options: json!({
                "publicKey": {
                    "rp": {"id": "example.com", "name": "Example"},
                    "user": {
                        "id": "AQIDBA",
                        "name": "ada@example.com",
                        "displayName": "Ada"
                    },
                    "challenge": "BQYHCA",
                    "pubKeyCredParams": [
                        {"type": "public-key", "alg": -8},
                        {"type": "public-key", "alg": -7}
                    ],
                    "authenticatorSelection": {
                        "residentKey": "required",
                        "userVerification": "required"
                    },
                    "attestation": "none"
                }
            }),
        };
        let created = process(create, &path, &PasswordAuthorizer, &TestMessages).unwrap();
        let created = serde_json::to_value(created).unwrap();
        assert_eq!(created["ok"], true);
        assert_eq!(created["credential"]["response"]["publicKeyAlgorithm"], -7);
        let credential_id = created["credential"]["rawId"]
            .as_str()
            .expect("credential id")
            .to_owned();

        assert_can_authenticate(&path, &credential_id);
    }

    #[test]
    fn authenticates_with_a_v1_vault_from_the_previous_crypto_backend() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        std::fs::write(
            &path,
            include_bytes!("../../tests/fixtures/passkey-vault-v1.json"),
        )
        .unwrap();
        assert_can_authenticate(&path, "AQIDBA");
    }

    fn assert_can_authenticate(path: &Path, credential_id: &str) {
        let get = NativeRequest {
            version: 1,
            client_version: env!("CARGO_PKG_VERSION").into(),
            id: "get-1".into(),
            operation: Operation::Get,
            origin: "https://login.example.com".into(),
            options: json!({
                "publicKey": {
                    "challenge": "CQoLDA",
                    "rpId": "example.com",
                    "allowCredentials": [{
                        "type": "public-key",
                        "id": credential_id
                    }],
                    "userVerification": "required"
                }
            }),
        };
        let authenticated = process(get, path, &PasswordAuthorizer, &TestMessages).unwrap();
        let authenticated = serde_json::to_value(authenticated).unwrap();
        assert_eq!(authenticated["ok"], true);
        assert_eq!(authenticated["credential"]["rawId"], credential_id);
        assert!(
            authenticated["credential"]["response"]["signature"]
                .as_str()
                .is_some_and(|signature| !signature.is_empty())
        );
    }

    #[test]
    fn missing_vault_requires_an_explicit_user_choice_instead_of_silent_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vault");
        let request = NativeRequest {
            version: 1,
            client_version: env!("CARGO_PKG_VERSION").into(),
            id: "get-without-vault".into(),
            operation: Operation::Get,
            origin: "https://example.com".into(),
            options: json!({
                "publicKey": {
                    "challenge": "CQoLDA",
                    "rpId": "example.com",
                    "userVerification": "required"
                }
            }),
        };

        let response = process(request, &path, &UnavailableAuthorizer, &TestMessages).unwrap();
        let response = serde_json::to_value(response).unwrap();
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"]["fallback"], false);
        assert_eq!(response["error"]["name"], "NotAllowedError");
    }

    #[test]
    fn unsupported_registration_algorithm_falls_back_before_prompting() {
        let request = NativeRequest {
            version: 1,
            client_version: env!("CARGO_PKG_VERSION").into(),
            id: "unsupported-algorithm".into(),
            operation: Operation::Create,
            origin: "https://example.com".into(),
            options: json!({
                "publicKey": {
                    "rp": {"id": "example.com", "name": "Example"},
                    "user": {
                        "id": "AQIDBA",
                        "name": "ada@example.com",
                        "displayName": "Ada"
                    },
                    "challenge": "BQYHCA",
                    "pubKeyCredParams": [{"type": "public-key", "alg": -257}]
                }
            }),
        };
        let path = PathBuf::from("/tmp/oksyd-unused-vault");
        let response = process(request, &path, &UnexpectedAuthorizer, &TestMessages).unwrap();
        let response = serde_json::to_value(response).unwrap();
        assert_eq!(response["ok"], false);
        assert_eq!(response["error"]["name"], "NotSupportedError");
        assert_eq!(response["error"]["fallback"], true);
    }
}
