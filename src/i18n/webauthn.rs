use crate::passkeys::engine::{WebAuthnMessage, WebAuthnMessages};

use super::{UiLanguage, active_language};

/// User-facing errors returned to the Firefox bridge before a Slint prompt can
/// be created.
pub struct ActiveWebAuthnMessages;

impl WebAuthnMessages for ActiveWebAuthnMessages {
    fn text(&self, message: WebAuthnMessage) -> &'static str {
        match active_language() {
            UiLanguage::English => english(message),
            UiLanguage::SimplifiedChinese => simplified_chinese(message),
            UiLanguage::German => german(message),
        }
    }
}

const fn english(message: WebAuthnMessage) -> &'static str {
    match message {
        WebAuthnMessage::InvalidRegistrationOptions => {
            "The passkey registration options are invalid"
        }
        WebAuthnMessage::ExternalAuthenticatorRequired => {
            "The website requires an external security key"
        }
        WebAuthnMessage::RpScopeInvalid => "The website origin isn't within the requested RP ID",
        WebAuthnMessage::InvalidAuthenticationOptions => {
            "The passkey authentication options are invalid"
        }
        WebAuthnMessage::UserSelectedFirefox => "The user selected a Firefox authenticator",
        WebAuthnMessage::UserCancelled => "The user cancelled the passkey operation",
        WebAuthnMessage::InternalAuthorizationError => "The authorization state is invalid",
        WebAuthnMessage::SecurityValidationFailed => {
            "The website origin or RP ID failed security validation"
        }
        WebAuthnMessage::CredentialNotFound => "No matching passkey was found",
        WebAuthnMessage::UnsupportedCapability => "The website requested an unsupported capability",
        WebAuthnMessage::InvalidParameters => "The website supplied invalid WebAuthn parameters",
        WebAuthnMessage::RelatedOriginRequiresFirefox => {
            "Firefox must handle this website's related origin"
        }
        WebAuthnMessage::OperationIncomplete => "The passkey operation wasn't completed",
        WebAuthnMessage::OperationFailed => "The passkey operation failed",
    }
}

const fn simplified_chinese(message: WebAuthnMessage) -> &'static str {
    match message {
        WebAuthnMessage::InvalidRegistrationOptions => "通行密钥注册参数无效",
        WebAuthnMessage::ExternalAuthenticatorRequired => "网站要求使用外置安全密钥",
        WebAuthnMessage::RpScopeInvalid => "网站来源不在请求的 RP ID 范围内",
        WebAuthnMessage::InvalidAuthenticationOptions => "通行密钥登录参数无效",
        WebAuthnMessage::UserSelectedFirefox => "用户选择使用 Firefox 的认证器",
        WebAuthnMessage::UserCancelled => "用户取消了通行密钥操作",
        WebAuthnMessage::InternalAuthorizationError => "内部授权状态错误",
        WebAuthnMessage::SecurityValidationFailed => "网站来源或 RP ID 未通过安全校验",
        WebAuthnMessage::CredentialNotFound => "没有匹配的通行密钥",
        WebAuthnMessage::UnsupportedCapability => "网站请求了尚未支持的能力",
        WebAuthnMessage::InvalidParameters => "网站提供的 WebAuthn 参数无效",
        WebAuthnMessage::RelatedOriginRequiresFirefox => "该网站需要 Firefox 处理关联来源",
        WebAuthnMessage::OperationIncomplete => "通行密钥操作未完成",
        WebAuthnMessage::OperationFailed => "通行密钥操作失败",
    }
}

const fn german(message: WebAuthnMessage) -> &'static str {
    match message {
        WebAuthnMessage::InvalidRegistrationOptions => {
            "Die Optionen für die Passkey-Registrierung sind ungültig"
        }
        WebAuthnMessage::ExternalAuthenticatorRequired => {
            "Die Website verlangt einen externen Sicherheitsschlüssel"
        }
        WebAuthnMessage::RpScopeInvalid => {
            "Der Ursprung der Website liegt nicht innerhalb der angeforderten RP-ID"
        }
        WebAuthnMessage::InvalidAuthenticationOptions => {
            "Die Optionen für die Passkey-Anmeldung sind ungültig"
        }
        WebAuthnMessage::UserSelectedFirefox => {
            "Der Benutzer hat einen Firefox-Authentifikator ausgewählt"
        }
        WebAuthnMessage::UserCancelled => "Der Benutzer hat den Passkey-Vorgang abgebrochen",
        WebAuthnMessage::InternalAuthorizationError => "Der Autorisierungsstatus ist ungültig",
        WebAuthnMessage::SecurityValidationFailed => {
            "Der Website-Ursprung oder die RP-ID hat die Sicherheitsprüfung nicht bestanden"
        }
        WebAuthnMessage::CredentialNotFound => "Es wurde kein passender Passkey gefunden",
        WebAuthnMessage::UnsupportedCapability => {
            "Die Website hat eine nicht unterstützte Funktion angefordert"
        }
        WebAuthnMessage::InvalidParameters => {
            "Die Website hat ungültige WebAuthn-Parameter übermittelt"
        }
        WebAuthnMessage::RelatedOriginRequiresFirefox => {
            "Firefox muss den zugehörigen Ursprung dieser Website verarbeiten"
        }
        WebAuthnMessage::OperationIncomplete => "Der Passkey-Vorgang wurde nicht abgeschlossen",
        WebAuthnMessage::OperationFailed => "Der Passkey-Vorgang ist fehlgeschlagen",
    }
}
