//! Local, pre-capture exclusions shared by desktop reads and archive restore.
//! Reject a whole selection, including any surrounding command or message.
//! No matched text or extracted credential is returned to the caller.

pub(super) fn looks_sensitive(text: &str) -> bool {
    let trimmed = text.trim();
    if (6..=8).contains(&trimmed.len()) && trimmed.bytes().all(|byte| byte.is_ascii_digit()) {
        return true;
    }
    let lower = zeroize::Zeroizing::new(trimmed.to_ascii_lowercase());
    if contains_token(&lower)
        || lower.contains("otpauth://")
        || lower.contains("otpauth-migration://")
        || lower.contains("private key-----")
        || lower.lines().any(|line| {
            let line = line.trim_start();
            line.starts_with("authorization:")
                || line.starts_with("bearer ")
                || line.split_once('=').is_some_and(|(name, _)| {
                    matches!(name.trim_end(), "password" | "passwd" | "secret" | "token")
                })
        })
    {
        return true;
    }
    if looks_like_jwt(trimmed) {
        return true;
    }
    let digits = zeroize::Zeroizing::new(
        trimmed
            .bytes()
            .filter(u8::is_ascii_digit)
            .take(20)
            .collect::<Vec<_>>(),
    );
    (13..=19).contains(&digits.len()) && luhn_valid(&digits)
}

fn looks_like_jwt(text: &str) -> bool {
    let mut segments = text.split('.');
    (0..3).all(|_| {
        segments
            .next()
            .is_some_and(|segment| segment.len() >= 8 && segment.bytes().all(is_base64url_byte))
    }) && segments.next().is_none()
}

fn is_base64url_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_')
}

fn luhn_valid(digits: &[u8]) -> bool {
    let sum = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(index, digit)| {
            let mut value = u32::from(*digit - b'0');
            if index % 2 == 1 {
                value *= 2;
                if value > 9 {
                    value -= 9;
                }
            }
            value
        })
        .sum::<u32>();
    sum % 10 == 0
}

// Token lengths change, particularly for GitHub App installation tokens.
// Check a bounded portion after each marker, including inside a URL or snippet.
// A bare prefix in documentation is not itself a credential.
fn contains_token(lower: &str) -> bool {
    const PREFIXES: &[&str] = &[
        "github_pat_",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "glpat-",
        "gldt-",
        "glcbt-",
        "gloas-",
        "glrt-",
        "xoxb-",
        "xoxp-",
        "xapp-",
        "sk_live_",
        "sk_test_",
        "rk_live_",
        "rk_test_",
    ];
    if PREFIXES.iter().any(|&prefix| {
        lower
            .match_indices(prefix)
            .any(|(at, _)| token_body(&lower[at + prefix.len()..], 16))
    }) {
        return true;
    }

    // Shorter markers need boundaries so that e.g. a task-… identifier
    // and npm_config_… settings still make it into history.
    if lower
        .split(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '-' | '_'))
        .any(|word| {
            word.strip_prefix("sk-")
                .is_some_and(|tail| token_body(tail, 24))
                || word
                    .strip_prefix("pypi-")
                    .is_some_and(|tail| token_body(tail, 32))
                || word.strip_prefix("npm_").is_some_and(|tail| {
                    tail.len() >= 24 && tail.bytes().all(|b| b.is_ascii_alphanumeric())
                })
        })
    {
        return true;
    }

    // A token may be opaque or predate provider prefixes. Require explicit
    // credential context rather than treating every commit hash as a secret.
    lower.match_indices(['=', ':']).any(|(at, _)| {
        let before = lower[..at].trim_end_matches([' ', '\t', '"', '\'']);
        let name = before
            .rsplit(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '-' | '_'))
            .next()
            .unwrap_or_default();
        let value = lower[at + 1..].trim_start_matches([' ', '\t', '"', '\'']);
        match name {
            "authorization" | "proxy-authorization" => {
                ["bearer ", "token ", "basic "].iter().any(|scheme| {
                    value
                        .strip_prefix(scheme)
                        .is_some_and(|tail| token_body(tail.trim_start(), 12))
                })
            }
            "gh_token" | "github_token" | "gitlab_token" | "private-token" | "access_token"
            | "refresh_token" | "auth_token" | "api_key" | "api-key" | "x-api-key"
            | "client_secret" | "token" => token_body(value, 16),
            _ => false,
        }
    })
}

fn token_body(value: &str, minimum: usize) -> bool {
    value.as_bytes().get(..minimum).is_some_and(|start| {
        start.iter().copied().all(is_base64url_byte) && start.iter().any(u8::is_ascii_alphanumeric)
    })
}

#[cfg(test)]
mod tests {
    use super::looks_sensitive;

    #[test]
    fn skips_provider_tokens_anywhere_in_the_selection() {
        for prefix in [
            "ghp_",
            "github_pat_",
            "gho_",
            "ghu_",
            "ghs_",
            "ghr_",
            "glpat-",
            "gldt-",
            "glcbt-",
            "gloas-",
            "glrt-",
            "npm_",
            "pypi-",
            "xoxb-",
            "xoxp-",
            "xapp-",
            "sk_live_",
            "sk_test_",
            "rk_live_",
            "rk_test_",
            "sk-proj-",
            "sk-ant-",
            "sk-",
        ] {
            let sample = format!("{prefix}{}", "Ab2".repeat(12));
            for text in [
                sample.clone(),
                format!("示例：{sample}。"),
                format!("git clone https://user:{sample}@example.org/repo"),
                format!("notes\n  export KEY='{sample}'\nnext"),
                format!("{{\"data\":\"{sample}\"}}"),
            ] {
                assert!(looks_sensitive(&text), "missed {prefix}");
            }
        }
        let installation = format!("ghs_12345_eyJ{}.payload.signature", "x".repeat(32));
        assert!(looks_sensitive(&format!("app: {installation}")));
        assert!(looks_sensitive(&format!(
            "{} ghp_{}",
            "a".repeat(4000),
            "B".repeat(36)
        )));
    }

    #[test]
    fn opaque_values_need_credential_context() {
        let opaque = "abcdef01".repeat(5);
        for text in [
            format!("export GITHUB_TOKEN={opaque}"),
            format!("GH_TOKEN = '{opaque}'"),
            format!("{{\"access_token\": \"{opaque}\"}}"),
            format!("https://example.org/path?api_key={opaque}&page=2"),
            format!("curl -H 'Authorization: Bearer {opaque}'"),
            format!("curl -H 'PRIVATE-TOKEN: {opaque}'"),
        ] {
            assert!(looks_sensitive(&text));
        }
        for text in [
            opaque.clone(),
            format!("git show {opaque}"),
            format!("task-{opaque}"),
            format!("token_count={opaque}"),
            format!("npm_config_cache_directory_{opaque}"),
            "Documentation mentions ghp_, github_pat_ and glpat-".into(),
            "GITHUB_TOKEN=${{ secrets.GITHUB_TOKEN }}".into(),
            "curl -H 'Authorization: Bearer $TOKEN'".into(),
            "https://github.com/oksyd/oksyd".into(),
            "ghp_short".into(),
            "package source pypi-mirror-deployment-tools".into(),
        ] {
            assert!(!looks_sensitive(&text));
        }
    }
}
