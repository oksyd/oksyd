use std::io::{Read, Write};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use zeroize::Zeroizing;

pub const PROTOCOL_VERSION: u32 = 1;
pub const HOST_VERSION: &str = env!("CARGO_PKG_VERSION");
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const MAX_REQUEST_ID_BYTES: usize = 128;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeRequest {
    pub version: u32,
    #[serde(default)]
    pub client_version: String,
    pub id: String,
    pub operation: Operation,
    pub origin: String,
    pub options: Value,
}

impl NativeRequest {
    /// Applies cheap envelope validation before any UI or cryptographic work.
    ///
    /// # Errors
    ///
    /// Returns an error for unsupported versions, invalid request identifiers,
    /// or missing `WebAuthn` public-key options.
    pub fn validate(&self) -> Result<()> {
        if self.version != PROTOCOL_VERSION {
            bail!("unsupported Native Messaging protocol version");
        }
        if !versions_are_compatible(&self.client_version, HOST_VERSION) {
            bail!(
                "the Firefox extension and oksyd versions are incompatible (extension {}, host {})",
                display_version(&self.client_version),
                HOST_VERSION
            );
        }
        if self.id.is_empty() || self.id.len() > MAX_REQUEST_ID_BYTES {
            bail!("invalid request ID");
        }
        if !self.options.get("publicKey").is_some_and(Value::is_object) {
            bail!("the request is missing publicKey options");
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Operation {
    Create,
    Get,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeResponse {
    pub version: u32,
    pub host_version: &'static str,
    pub id: String,
    #[serde(flatten)]
    pub result: ResponseResult,
}

impl NativeResponse {
    #[must_use]
    pub fn success(id: String, credential: Value) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            host_version: HOST_VERSION,
            id,
            result: ResponseResult::Success {
                ok: true,
                credential,
            },
        }
    }

    #[must_use]
    pub fn error(
        id: String,
        name: impl Into<String>,
        message: impl Into<String>,
        fallback: bool,
    ) -> Self {
        Self {
            version: PROTOCOL_VERSION,
            host_version: HOST_VERSION,
            id,
            result: ResponseResult::Error {
                ok: false,
                error: NativeError {
                    name: name.into(),
                    message: message.into(),
                    fallback,
                },
            },
        }
    }
}

fn versions_are_compatible(client: &str, host: &str) -> bool {
    let (Some((client_major, client_minor)), Some((host_major, host_minor))) =
        (compatibility_line(client), compatibility_line(host))
    else {
        return false;
    };
    client_major == host_major && (client_major != 0 || client_minor == host_minor)
}

fn compatibility_line(version: &str) -> Option<(u64, u64)> {
    let mut parts = version.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    Some((major, minor))
}

fn display_version(version: &str) -> &str {
    if version.is_empty() {
        "unknown"
    } else {
        version
    }
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub enum ResponseResult {
    Success { ok: bool, credential: Value },
    Error { ok: bool, error: NativeError },
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeError {
    pub name: String,
    pub message: String,
    pub fallback: bool,
}

/// Reads one length-prefixed Firefox Native Messaging message.
///
/// # Errors
///
/// Returns an error for truncated, oversized, or invalid JSON messages.
pub fn read_message(reader: &mut impl Read) -> Result<NativeRequest> {
    let mut length = [0_u8; 4];
    reader
        .read_exact(&mut length)
        .context("failed to read the Native Messaging frame length")?;
    let length = usize::try_from(u32::from_le_bytes(length))
        .map_err(|_| anyhow!("invalid Native Messaging frame length"))?;
    if length == 0 || length > MAX_MESSAGE_BYTES {
        bail!("the Native Messaging frame exceeds the size limit");
    }
    let mut payload = Zeroizing::new(vec![0_u8; length]);
    reader
        .read_exact(&mut payload)
        .context("incomplete Native Messaging frame")?;
    // Parser errors can echo arbitrary fields into the host diagnostics.
    serde_json::from_slice(&payload).map_err(|_| anyhow!("invalid Native Messaging request"))
}

/// Writes one length-prefixed Firefox Native Messaging message.
///
/// # Errors
///
/// Returns an error if serialization or output fails.
pub fn write_message(writer: &mut impl Write, response: &NativeResponse) -> Result<()> {
    let payload = Zeroizing::new(
        serde_json::to_vec(response).context("failed to encode the Native Messaging response")?,
    );
    if payload.len() > MAX_MESSAGE_BYTES {
        bail!("the Native Messaging response exceeds the size limit");
    }
    let length =
        u32::try_from(payload.len()).context("the Native Messaging response is too large")?;
    writer
        .write_all(&length.to_le_bytes())
        .context("failed to write the Native Messaging response length")?;
    writer
        .write_all(&payload)
        .context("failed to write the Native Messaging response")?;
    writer
        .flush()
        .context("failed to flush the Native Messaging response")
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use serde_json::json;

    use super::{NativeResponse, read_message, write_message};

    #[test]
    fn malformed_frames_do_not_echo_untrusted_values() {
        let payload = br#"{"version":"private-field"}"#;
        let mut framed = u32::try_from(payload.len()).unwrap().to_le_bytes().to_vec();
        framed.extend(payload);
        let error = read_message(&mut Cursor::new(framed)).unwrap_err();
        assert!(!format!("{error:#}").contains("private-field"));
    }

    #[test]
    fn reads_and_writes_native_messaging_frames() {
        let request = json!({
            "version": 1,
            "clientVersion": env!("CARGO_PKG_VERSION"),
            "id": "request-1",
            "operation": "get",
            "origin": "https://example.com",
            "options": {"publicKey": {"challenge": "AQ"}}
        });
        let payload = serde_json::to_vec(&request).unwrap();
        let mut framed = Vec::new();
        framed.extend(u32::try_from(payload.len()).unwrap().to_le_bytes());
        framed.extend(payload);

        let parsed = read_message(&mut Cursor::new(framed)).unwrap();
        parsed.validate().unwrap();
        assert_eq!(parsed.id, "request-1");

        let response = NativeResponse::success(parsed.id, json!({"id": "credential"}));
        let mut output = Vec::new();
        write_message(&mut output, &response).unwrap();
        assert_eq!(
            u32::from_le_bytes(output[..4].try_into().unwrap()) as usize,
            output.len() - 4
        );
    }

    #[test]
    fn rejects_oversized_frames_before_allocating_payload() {
        let mut input = Cursor::new((1024_u32 * 1024 + 1).to_le_bytes());
        assert!(read_message(&mut input).is_err());
    }

    #[test]
    fn pre_one_versions_require_the_same_minor_release() {
        assert!(super::versions_are_compatible("0.1.8", "0.1.0"));
        assert!(!super::versions_are_compatible("0.2.0", "0.1.9"));
        assert!(super::versions_are_compatible("2.4.0", "2.9.1"));
        assert!(!super::versions_are_compatible("", "0.1.0"));
    }
}
