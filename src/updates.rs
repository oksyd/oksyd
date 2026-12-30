//! Discover stable releases. Only a packaged Ubuntu build can prepare an
//! installer. The network never supplies an executable URL or file path.

mod cache;
mod failure;
#[cfg(test)]
mod transfer_tests;

pub(crate) use failure::Failure;

use std::{path::Path, time::Duration};

use crate::process::CancellationToken;
use anyhow::{Context, Result, ensure};
use reqx::prelude::{Client, RedirectPolicy, RetryPolicy, StatusPolicy};
use semver::Version;
use serde::Deserialize;
use url::Url;

const API: &str = "https://api.github.com/repos/oksyd/oksyd/releases/latest";
const RELEASES: &str = "https://github.com/oksyd/oksyd/releases";
const MAX_METADATA: usize = 1024 * 1024;
const MAX_PACKAGE: u64 = 256 * 1024 * 1024;
const RETRY_DELAYS: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(2)];
const RETRYABLE_STATUS: [u16; 5] = [408, 500, 502, 503, 504];

#[derive(Debug)]
pub(crate) enum Check {
    Unpublished,
    Current,
    Available(Release),
    Ready(Release),
}

#[derive(Debug)]
pub(crate) struct Release {
    pub version: Version,
    package: Result<Package, ManualReason>,
}

/// Release discovery and eligibility for in-app installation are separate:
/// a newer version can still be useful when only its release page is safe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ManualReason {
    UnsupportedBuild,
    MutableRelease,
    MissingPackage,
    InvalidPackage,
    MissingDigest,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DownloadProgress {
    Retrying(u8),
    Received(u64),
    Verifying,
}

#[derive(Debug)]
struct Package {
    name: String,
    size: u64,
    sha256: [u8; 32],
}

#[derive(Deserialize)]
struct Metadata {
    tag_name: String,
    draft: bool,
    prerelease: bool,
    #[serde(default)]
    immutable: bool,
    #[serde(default)]
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
    digest: Option<String>,
}

/// An empty setting leaves environment proxy and `NO_PROXY` rules intact.
/// Never accept credentials: this address is stored with ordinary preferences.
pub(crate) fn proxy_address(input: &str) -> Result<String> {
    let input = input.trim();
    if input.is_empty() {
        return Ok(String::new());
    }
    let address = match input.split_once("://") {
        Some((scheme, address)) if scheme.eq_ignore_ascii_case("http") => address,
        Some(_) => anyhow::bail!("expected an HTTP proxy"),
        None => input,
    };
    let authority = address.strip_suffix('/').unwrap_or(address);
    ensure!(
        !authority.contains(['@', '/', '\\', '?', '#', '%'])
            && !authority
                .chars()
                .any(|c| c.is_whitespace() || c.is_control()),
        "expected a proxy host and port without credentials"
    );
    let (host, port) = authority.rsplit_once(':').context("missing proxy port")?;
    let host = url::Host::parse(host).context("invalid proxy host")?;
    ensure!(
        port.bytes().all(|b| b.is_ascii_digit()),
        "invalid proxy port"
    );
    let port = port.parse::<u16>().context("invalid proxy port")?;
    ensure!(port != 0, "invalid proxy port");
    Ok(format!("http://{host}:{port}"))
}

fn environment(keys: &[&str]) -> Option<String> {
    keys.iter()
        .filter_map(|key| std::env::var(key).ok())
        .find(|s| !s.trim().is_empty())
}

fn client(proxy: &str) -> Result<Client> {
    let mut config = Client::builder("https://api.github.com")
        .connect_timeout(Duration::from_secs(12))
        .request_timeout(Duration::from_secs(30))
        .max_response_body_bytes(MAX_METADATA)
        // One retry budget per installer, including redirects and streamed reads.
        .retry_policy(RetryPolicy::disabled())
        .redirect_policy(RedirectPolicy::none())
        .default_status_policy(StatusPolicy::Response)
        .try_default_header("User-Agent", "oksyd")?;
    if !proxy.is_empty() {
        config = config.http_proxy(proxy.parse()?);
    } else if let Some(address) = environment(&[
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ]) {
        config = config.http_proxy(proxy_address(&address)?.parse()?);
        if let Some(rules) = environment(&["NO_PROXY", "no_proxy"]) {
            config = config.no_proxy(rules.split(',').map(str::trim).filter(|s| !s.is_empty()))?;
        }
    }
    Ok(config.build()?)
}

// The existing update worker owns the runtime. No permanent pool or UI-thread blocking.
fn run<T>(operation: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?
        .block_on(operation)
}

async fn release_metadata(client: &Client, url: &str) -> Result<reqx::Response> {
    let response = client
        .get(url)
        .try_header("Accept", "application/vnd.github+json")?
        .retry_policy(
            RetryPolicy::standard()
                .max_attempts(2)
                .retryable_status_codes(RETRYABLE_STATUS),
        )
        .request_timeout(Duration::from_secs(15))
        .total_timeout(Some(Duration::from_secs(30)))
        .send()
        .await
        .map_err(Failure::request)?;
    if !matches!(response.status().as_u16(), 200 | 404) {
        return Err(Failure::http(response.status().as_u16(), |name| {
            response.headers().get(name)?.to_str().ok()
        })
        .into());
    }
    Ok(response)
}

pub(crate) fn check(proxy: &str) -> Result<Check> {
    let response = run(async {
        let client = client(proxy).context(Failure::Other("HTTP client setup failed"))?;
        release_metadata(&client, API).await
    })?;
    if response.status() == 404 {
        return Ok(Check::Unpublished);
    }
    let packaged = cfg!(all(target_os = "linux", target_arch = "x86_64"))
        && std::env::current_exe().is_ok_and(|exe| exe == Path::new("/usr/bin/oksyd"));
    let selection = select(
        response.body(),
        &Version::parse(env!("CARGO_PKG_VERSION"))?,
        packaged,
    )
    .context(Failure::Other("invalid GitHub release metadata"))?;
    // A manual check may verify an existing installer, but must never start
    // a transfer. Do the filesystem work on the same worker as discovery.
    Ok(match selection {
        Check::Available(release) if release.cached() => Check::Ready(release),
        other => other,
    })
}

pub(crate) fn select(bytes: &[u8], installed: &Version, packaged: bool) -> Result<Check> {
    let metadata: Metadata = serde_json::from_slice(bytes)?;
    ensure!(
        !metadata.draft && !metadata.prerelease,
        "not a stable release"
    );
    let version = Version::parse(&metadata.tag_name).context("invalid release tag")?;
    ensure!(
        version.pre.is_empty() && version.build.is_empty(),
        "unexpected stable version"
    );
    if !version.cmp_precedence(installed).is_gt() {
        return Ok(Check::Current);
    }
    let package = if !packaged {
        Err(ManualReason::UnsupportedBuild)
    } else if !metadata.immutable {
        Err(ManualReason::MutableRelease)
    } else {
        installer(&version, &metadata.assets)
    };
    Ok(Check::Available(Release { version, package }))
}

fn installer(version: &Version, assets: &[Asset]) -> Result<Package, ManualReason> {
    let name = format!("oksyd_{version}-1_amd64.deb");
    let mut matches = assets.iter().filter(|asset| asset.name == name);
    let asset = matches.next().ok_or(ManualReason::MissingPackage)?;
    if matches.next().is_some()
        || asset.state != "uploaded"
        || !(1..=MAX_PACKAGE).contains(&asset.size)
    {
        return Err(ManualReason::InvalidPackage);
    }
    let hex = asset
        .digest
        .as_deref()
        .and_then(|digest| digest.strip_prefix("sha256:"))
        .filter(|hex| hex.len() == 64)
        .ok_or(ManualReason::MissingDigest)?;
    let mut sha256 = [0; 32];
    data_encoding::HEXLOWER
        .decode_mut(hex.as_bytes(), &mut sha256)
        .map_err(|_| ManualReason::MissingDigest)?;
    Ok(Package {
        name,
        size: asset.size,
        sha256,
    })
}

impl Release {
    pub(crate) fn page(&self) -> String {
        format!("{RELEASES}/tag/{}", self.version)
    }

    pub(crate) fn download_size(&self) -> Result<u64, ManualReason> {
        self.package
            .as_ref()
            .map(|package| package.size)
            .map_err(|&why| why)
    }

    fn verified_package(&self) -> Result<&Package> {
        self.package
            .as_ref()
            .map_err(|reason| anyhow::anyhow!("manual update required: {reason:?}"))
    }

    fn cached(&self) -> bool {
        let Ok(package) = &self.package else {
            return false;
        };
        cache::path()
            .and_then(|path| package.cached(&path, &CancellationToken::new()))
            .unwrap_or(false)
    }

    pub(crate) fn prepare(
        &self,
        proxy: &str,
        cancellation: &CancellationToken,
        progress: impl FnMut(DownloadProgress) -> Result<()>,
    ) -> Result<()> {
        let package = self.verified_package()?;
        let path = cache::path().context(Failure::Cache("setup"))?;
        if package
            .cached(&path, cancellation)
            .context(Failure::Cache("read"))?
        {
            return Ok(());
        }
        run(download_with_deadline(cancellation, async {
            let url = package.url(&self.version)?;
            let client = client(proxy).context(Failure::Other("HTTP client setup failed"))?;
            package
                .download(&client, &url, &path, cancellation, progress)
                .await
        }))
    }

    /// Re-read from disk after the user confirms installation. A previous
    /// successful download says nothing about the current cache contents.
    pub(crate) fn verified_installer(&self) -> Result<tempfile::TempPath> {
        let package = self.verified_package()?;
        package.stage(&cache::path()?)
    }
}

async fn download_with_deadline(
    cancellation: &CancellationToken,
    download: impl Future<Output = Result<()>>,
) -> Result<()> {
    // The deadline and cancellation cover every attempt, including backoff,
    // connection setup, proxy negotiation and stalls with no progress events.
    let mut pending = std::pin::pin!(tokio::time::timeout(Duration::from_secs(180), download));
    loop {
        ensure!(!cancellation.is_cancelled(), "download cancelled");
        if let Ok(result) = tokio::time::timeout(Duration::from_millis(100), &mut pending).await {
            return result.context(Failure::Timeout)?;
        }
    }
}

// Keep the same client (including the configured proxy) for every redirect.
// Only follow HTTPS redirects to GitHub's own release asset hosts.
fn redirect(base: &Url, location: &str) -> Result<Url> {
    let url = base.join(location)?;
    ensure!(
        url.scheme() == "https"
            && url.username().is_empty()
            && url.password().is_none()
            && url.port().is_none()
            && url.domain().is_some_and(|host| {
                host == "github.com" || host.ends_with(".githubusercontent.com")
            }),
        "unexpected installer redirect"
    );
    Ok(url)
}

async fn download_response(client: &Client, mut url: Url) -> Result<reqx::ResponseStream> {
    for _ in 0..=4 {
        let response = client
            .get(url.as_str())
            .send_stream()
            .await
            .map_err(Failure::request)?;
        match response.status().as_u16() {
            200 => return Ok(response),
            301 | 302 | 303 | 307 | 308 => {
                let location = response
                    .headers()
                    .get("location")
                    .context(Failure::Redirect)?;
                url = redirect(&url, location.to_str().context(Failure::Redirect)?)
                    .context(Failure::Redirect)?;
            }
            status => {
                return Err(Failure::http(status, |name| {
                    response.headers().get(name)?.to_str().ok()
                })
                .into());
            }
        }
    }
    Err(Failure::Redirect.into())
}

impl Package {
    fn url(&self, version: &Version) -> Result<Url> {
        Url::parse(&format!("{RELEASES}/download/{version}/{}", self.name))
            .context("invalid installer URL")
    }

    async fn download(
        &self,
        client: &Client,
        url: &Url,
        path: &Path,
        cancellation: &CancellationToken,
        mut progress: impl FnMut(DownloadProgress) -> Result<()>,
    ) -> Result<()> {
        let mut attempt = 1_u8;
        loop {
            ensure!(!cancellation.is_cancelled(), "download cancelled");
            // Start at the release URL to obtain a fresh signed redirect. Each
            // store owns its temporary file and hash until verification succeeds.
            let result = match download_response(client, url.clone()).await {
                Ok(response) => {
                    self.store(response, path, cancellation, &mut progress)
                        .await
                }
                Err(error) => Err(error),
            };
            let Err(error) = result else { return Ok(()) };
            let failure = Failure::from_error(&error);
            let Some(&delay) = RETRY_DELAYS.get(usize::from(attempt - 1)) else {
                return Err(error);
            };
            if cancellation.is_cancelled() || !failure.retryable() {
                return Err(error);
            }
            crate::diagnostics::warn(
                "update download",
                &format!("attempt {attempt} failed ({failure}), retrying"),
            );
            attempt += 1;
            progress(DownloadProgress::Retrying(attempt))?;
            tokio::time::sleep(delay).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn proxy_settings_accept_only_http_endpoints_without_secrets() {
        assert_eq!(proxy_address(" ").unwrap(), "");
        for address in [" 127.0.0.1:7890 ", "http://127.0.0.1:7890/"] {
            assert_eq!(proxy_address(address).unwrap(), "http://127.0.0.1:7890");
        }
        assert_eq!(proxy_address("[::1]:8080").unwrap(), "http://[::1]:8080");
        for address in [
            "https://host:8080",
            "socks5://host:8080",
            "host:0",
            "host:65536",
            "host",
            "http://user:private@host:3128",
            "http://host:3128/path",
            "host:8080?x=1",
            "host:8080#frag",
            "host\nname:8080",
            ":1234",
        ] {
            let error = proxy_address(address).unwrap_err();
            assert!(!format!("{error:#}").contains("private"));
        }
    }

    #[test]
    fn https_requests_use_explicit_http_proxy() -> Result<()> {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        run(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
            let proxy = format!("http://{}", listener.local_addr()?);
            let server = tokio::spawn(async move {
                let (stream, _) = listener.accept().await?;
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                reader.read_line(&mut line).await?;
                reader
                    .get_mut()
                    .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                    .await?;
                Ok::<_, std::io::Error>(line)
            });
            let result = client(&proxy)?
                .get("https://updates.invalid/test")
                .total_timeout(Some(Duration::from_secs(2)))
                .send()
                .await;
            let line = tokio::time::timeout(Duration::from_secs(2), server).await???;
            assert!(line.starts_with("CONNECT updates.invalid:443 "));
            assert!(result.is_err());
            Ok(())
        })
    }

    #[test]
    fn redirects_stay_on_https_release_hosts() {
        let base = Url::parse(RELEASES).unwrap();
        assert!(
            redirect(
                &base,
                "https://release-assets.githubusercontent.com/github/file"
            )
            .is_ok()
        );
        for url in [
            "http://github.com/file",
            "//example.org",
            "https://github.com.example.org/",
            "https://user@github.com/",
        ] {
            assert!(redirect(&base, url).is_err());
        }
    }

    fn metadata(tag: &str) -> serde_json::Value {
        json!({
            "tag_name": tag, "draft": false, "prerelease": false, "immutable": true,
            "assets": [{
                "name": "oksyd_0.10.0-1_amd64.deb", "state": "uploaded",
                "size": 4, "digest": format!("sha256:{}", "ab".repeat(32))
            }]
        })
    }

    fn choose(value: &serde_json::Value, current: &str, packaged: bool) -> Result<Check> {
        select(
            &serde_json::to_vec(value)?,
            &Version::parse(current)?,
            packaged,
        )
    }

    #[test]
    fn compares_versions_numerically_and_never_downgrades() {
        let release = metadata("0.10.0");
        for installed in ["0.9.9", "0.10.0-rc.1"] {
            let Check::Available(new) = choose(&release, installed, true).unwrap() else {
                panic!("expected an upgrade");
            };
            assert_eq!(
                new.page(),
                "https://github.com/oksyd/oksyd/releases/tag/0.10.0"
            );
            let package = new.package.as_ref().expect("expected a verified installer");
            assert_eq!(
                package.url(&new.version).unwrap().as_str(),
                "https://github.com/oksyd/oksyd/releases/download/0.10.0/oksyd_0.10.0-1_amd64.deb"
            );
        }
        for installed in ["0.10.0", "0.10.0+dev", "1.0.0"] {
            assert!(matches!(
                choose(&release, installed, true),
                Ok(Check::Current)
            ));
        }
    }

    #[test]
    fn only_stable_release_tags_can_be_used_to_construct_links() {
        for tag in ["", "1", "v1.2.3", "1.0.0-rc.1", "1.0.0+test", "1.2.3/other"] {
            assert!(choose(&metadata(tag), "0.1.0", true).is_err());
        }
        for field in ["draft", "prerelease"] {
            let mut release = metadata("1.0.0");
            release[field] = json!(true);
            assert!(choose(&release, "0.1.0", true).is_err());
        }
    }

    #[test]
    fn source_builds_and_unverified_assets_are_page_only() {
        use ManualReason::{
            InvalidPackage, MissingDigest, MissingPackage, MutableRelease, UnsupportedBuild,
        };
        let page_only = |value: &serde_json::Value, packaged, why| {
            let Check::Available(release) = choose(value, "0.1.0", packaged).unwrap() else {
                panic!("expected the release page");
            };
            assert_eq!(release.download_size(), Err(why));
            assert!(release.verified_package().is_err());
        };
        let mut release = metadata("0.10.0");
        page_only(&release, false, UnsupportedBuild);
        release["immutable"] = json!(false);
        page_only(&release, true, MutableRelease);
        release.as_object_mut().unwrap().remove("immutable");
        page_only(&release, true, MutableRelease);
        let mut duplicate = metadata("0.10.0");
        let assets = duplicate["assets"].as_array_mut().unwrap();
        assets.push(assets[0].clone());
        page_only(&duplicate, true, InvalidPackage);
        for (field, value, why) in [
            ("name", json!("oksyd_0.10.0-1_arm64.deb"), MissingPackage),
            ("name", json!("oksyd_0.9.0-1_amd64.deb"), MissingPackage),
            ("state", json!("open"), InvalidPackage),
            ("digest", json!(null), MissingDigest),
            ("digest", json!("sha256:ab"), MissingDigest),
            (
                "digest",
                json!(format!("sha256:{}", "zz".repeat(32))),
                MissingDigest,
            ),
            ("size", json!(MAX_PACKAGE + 1), InvalidPackage),
            ("size", json!(0), InvalidPackage),
        ] {
            let mut release = metadata("0.10.0");
            release["assets"][0][field] = value;
            page_only(&release, true, why);
        }
    }

    #[test]
    fn cancellation_interrupts_a_stalled_download() {
        let token = CancellationToken::new();
        let result = run(async {
            tokio::time::timeout(
                Duration::from_secs(5),
                download_with_deadline(&token, async {
                    token.cancel();
                    std::future::pending().await
                }),
            )
            .await
            .context("download ignored cancellation")?
        });
        assert_eq!(result.unwrap_err().to_string(), "download cancelled");
    }
}
