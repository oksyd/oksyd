//! Validate locally, then edit the original query. Serializing a parsed URL
//! would also rewrite hosts, default ports, escapes and sometimes paths.
use std::cell::Cell;

use url::{Url, form_urlencoded};

pub(super) fn clean_link(text: &str) -> Option<String> {
    let (address, fragment) = text.split_at(text.find('#').unwrap_or(text.len()));
    let (base, query) = address.split_once('?')?;
    // Some servers treat a semicolon as a second query separator.
    if query.contains(';') || text.contains(char::is_whitespace) {
        return None;
    }
    // Reject even recoverable errors, including embedded credentials,
    // missing slashes, malformed escapes and ignored control characters.
    let invalid = Cell::new(false);
    let url = Url::options()
        .syntax_violation_callback(Some(&|_| invalid.set(true)))
        .parse(text)
        .ok()?;
    if invalid.get() || !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return None;
    }

    // OAuth responses can carry their credentials after the hash.
    for part in fragment.split(['#', '?', '&', ';']) {
        if let Some((key, _)) = part.split_once('=') {
            checked_key(key)?;
        }
    }
    let mut output = String::with_capacity(text.len());
    output.push_str(base);
    let mut changed = false;
    for part in query.split('&') {
        let key = checked_key(part.split_once('=').map_or(part, |(name, _)| name))?;
        if is_tracker(&key) {
            changed = true;
            continue;
        }
        output.push(if output.len() == base.len() { '?' } else { '&' });
        output.push_str(part);
    }
    if !changed {
        return None;
    }
    output.push_str(fragment);
    Some(output)
}

// Decode names only. Refuse ambiguous keys and common signed or authenticated
// URLs, even when a tracking field appears before the protected parameter.
fn checked_key(raw: &str) -> Option<String> {
    let (key, _) = form_urlencoded::parse(raw.as_bytes()).next()?;
    if key.contains(['%', '?', '#', '&', ';', '=', '\u{fffd}'])
        || key.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return None;
    }
    let name = key.to_ascii_lowercase();
    let compact = name.replace(['-', '_', '.'], "");
    let key = compact.as_str();
    let protected = key.starts_with("xamz")
        || key.starts_with("xgoog")
        || key.starts_with("oauth")
        || key.ends_with("token")
        || key.ends_with("signature")
        || key.ends_with("secret")
        || matches!(
            key,
            "sig" | "sign" | "signed" | "hmac" | "hash" | "digest" | "policy"
        )
        || matches!(
            key,
            "expires" | "expiry" | "exp" | "keypairid" | "awsaccesskeyid" | "googleaccessid"
        )
        || matches!(
            key,
            "key" | "apikey" | "xapikey" | "accesskey" | "accesskeyid" | "authkey"
        )
        || matches!(
            key,
            "credential" | "auth" | "authorization" | "bearer" | "jwt"
        )
        || matches!(
            key,
            "code" | "state" | "nonce" | "clientid" | "codechallenge" | "codeverifier"
        )
        || matches!(key, "password" | "passwd" | "pwd" | "passphrase")
        || matches!(
            key,
            "session" | "sessionid" | "sid" | "ticket" | "samlrequest" | "samlresponse"
        );
    (!protected).then_some(name)
}

fn is_tracker(name: &str) -> bool {
    if let Some(tag) = name.strip_prefix("utm_") {
        return matches!(
            tag,
            "source" | "medium" | "campaign" | "id" | "term" | "content"
        ) || matches!(
            tag,
            "source_platform" | "creative_format" | "marketing_tactic"
        );
    }
    matches!(
        name,
        "fbclid" | "gclid" | "dclid" | "msclkid" | "gbraid" | "wbraid"
    ) || matches!(name, "ttclid" | "twclid" | "yclid" | "igshid" | "li_fat_id")
        || matches!(name, "mc_cid" | "mc_eid")
}

#[cfg(test)]
mod tests {
    use super::clean_link;

    #[test]
    fn only_tracking_fields_change_even_for_noncanonical_urls() {
        let input = "HTTPS://ExAmple.org:443/a/../%2f?U%54M_Source=a&X=a+b%20%2F&fbclid=b&flag&X=2=3&empty=&GCLID#route?utm_term=keep";
        let expected =
            "HTTPS://ExAmple.org:443/a/../%2f?X=a+b%20%2F&flag&X=2=3&empty=#route?utm_term=keep";
        assert_eq!(clean_link(input).as_deref(), Some(expected));
        assert_eq!(clean_link(expected), None);
        assert_eq!(
            clean_link("http://例子.测试/路径?关键词=中文&utm_medium=外部#标题").as_deref(),
            Some("http://例子.测试/路径?关键词=中文#标题")
        );
    }

    #[test]
    fn only_known_names_are_removed_and_the_query_can_disappear() {
        let base = "http://[::1]:80";
        let tags = concat!(
            "utm_id=1&utm_campaign=a&utm_content=b&utm_term=c&utm_source_platform=d&",
            "utm_creative_format=e&utm_marketing_tactic=f&msclkid=1&msclkid=2&",
            "dclid=a&gbraid=b&wbraid=c&ttclid=d&twclid=e&yclid=f&igshid=g&li_fat_id=h&mc_cid=i"
        );
        assert_eq!(clean_link(&format!("{base}?{tags}")).as_deref(), Some(base));
        assert_eq!(
            clean_link("https://example.org?gclid=#").as_deref(),
            Some("https://example.org#")
        );
        let kept =
            "https://example.org?ref=1&source=2&id=3&utm_custom=4&referrer=5&next=%3Ffbclid%3D6";
        assert_eq!(
            clean_link(&format!("{kept}&mc_eid=x")).as_deref(),
            Some(kept)
        );
        for unchanged in [
            kept,
            "https://example.org",
            "https://example.org/#?utm_source=test",
        ] {
            assert_eq!(clean_link(unchanged), None);
        }
    }

    #[test]
    fn authority_query_and_fragment_credentials_prevent_changes() {
        for protected in [
            "https://user@example.org?utm_source=x",
            "https://user:pass@example.org?utm_source=x",
            "https://@example.org?utm_source=x",
            "https://example.org?utm_source=x#access_token=value",
            "https://example.org?utm_source=x#/callback?ID_TOKEN=value",
        ] {
            assert_eq!(clean_link(protected), None);
        }
        for name in [
            "sig",
            "SignAture",
            "X-Amz-Date",
            "X-Goog-Signature",
            "Key-Pair-Id",
            "Expires",
            "AUTH",
            "x-api-key",
            "access%5Ftoken",
            "s%69g",
            "sessionId",
            "client_id",
            "%63ode_challenge",
            "code",
            "state",
            "JWT",
        ] {
            assert_eq!(
                clean_link(&format!("https://example.org?fbclid=x&{name}=test")),
                None
            );
        }
    }

    #[test]
    fn malformed_or_ambiguous_input_is_not_repaired() {
        for input in [
            " https://example.org?gclid=x",
            "https://example.org?gclid=x\n",
            "https://example.org?gclid=x\u{3000}",
            "https://example.org?gclid=x\nhttps://other.test",
            "ftp://example.org?gclid=x",
            "//example.org?gclid=x",
            "https:example.org?gclid=x",
            "https:///example.org?gclid=x",
            "https://example.org\\path?gclid=x",
            "https://example.org?gclid=x&&id=1",
            "https://example.org?gclid=x&amp;id=1",
            "https://example.org?gclid=x&=value",
            "https://example.org?gclid=x&s%2569g=value",
            "https://example.org?gclid=x&%ff=value",
            "https://example.org?gclid=x&id=%zz",
        ] {
            assert_eq!(clean_link(input), None, "{input}");
        }
    }
}
