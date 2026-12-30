use std::{fmt, io};

use reqx::TransportErrorKind;

/// Only these fields may be shown or logged. Raw errors can contain proxy
/// addresses, signed redirect URLs, response bodies or local paths.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    Timeout,
    Transport(TransportErrorKind),
    Http(u16),
    RateLimited(u16),
    Redirect,
    Interrupted { received: u64, kind: io::ErrorKind },
    Size { received: u64, expected: u64 },
    Checksum,
    Cache(&'static str),
    Other(&'static str),
}

impl Failure {
    pub(super) fn request(error: reqx::Error) -> Self {
        match error {
            reqx::Error::Timeout { .. } | reqx::Error::DeadlineExceeded { .. } => Self::Timeout,
            reqx::Error::Transport { kind, .. } => {
                // A TCP connect timeout can be wrapped in a transport error.
                if anyhow::Error::new(error).chain().any(|cause| {
                    cause.is::<tokio::time::error::Elapsed>()
                        || cause
                            .downcast_ref::<io::Error>()
                            .is_some_and(|io| io.kind() == io::ErrorKind::TimedOut)
                }) {
                    return Self::Timeout;
                }
                Self::Transport(kind)
            }
            reqx::Error::ReadBody { .. } => Self::Transport(TransportErrorKind::Read),
            _ => Self::Other(error.code().as_str()),
        }
    }

    pub(super) fn http<'a>(status: u16, header: impl Fn(&str) -> Option<&'a str>) -> Self {
        if status == 429
            || (status == 403
                && (header("x-ratelimit-remaining") == Some("0")
                    || header("retry-after").is_some()))
        {
            Self::RateLimited(status)
        } else {
            Self::Http(status)
        }
    }

    pub(super) fn retryable(self) -> bool {
        match self {
            Self::Http(status) => super::RETRYABLE_STATUS.contains(&status),
            Self::Timeout
            | Self::Transport(
                TransportErrorKind::Dns | TransportErrorKind::Connect | TransportErrorKind::Read,
            )
            | Self::Interrupted { .. } => true,
            _ => false,
        }
    }

    pub(crate) fn from_error(error: &anyhow::Error) -> Self {
        error
            .downcast_ref::<Self>()
            .copied()
            .unwrap_or(Self::Other("unexpected update error"))
    }

    pub(crate) fn diagnostic(self, error: &anyhow::Error) -> String {
        if matches!(self, Self::Cache(_))
            && let Some(io) = error.downcast_ref::<io::Error>()
        {
            return format!("{self} ({:?})", io.kind());
        }
        self.to_string()
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Timeout => f.write_str("request timed out"),
            Self::Transport(kind) => write!(f, "network failure ({kind})"),
            Self::Http(status) => write!(f, "HTTP {status}"),
            Self::RateLimited(status) => write!(f, "GitHub rate limit reached (HTTP {status})"),
            Self::Redirect => f.write_str("invalid installer redirect"),
            Self::Interrupted { received, kind } => {
                write!(f, "download interrupted after {received} bytes ({kind:?})")
            }
            Self::Size { received, expected } => write!(
                f,
                "installer size mismatch (received {received}, expected {expected} bytes)"
            ),
            Self::Checksum => f.write_str("installer SHA-256 mismatch"),
            Self::Cache(stage) => write!(f, "update cache {stage} failed"),
            Self::Other(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for Failure {}
