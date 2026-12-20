//! Discover stable releases. Only a packaged Ubuntu build can hand a verified
//! installer to the desktop. The network never supplies an executable URL.

use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    time::Duration,
};

use anyhow::{Context, Result, ensure};
use atomic_write_file::AtomicWriteFile;
use directories::ProjectDirs;
use reqx::prelude::{Client, RedirectPolicy, RetryPolicy, StatusPolicy};
use semver::Version;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt};
use url::Url;

const API: &str = "https://api.github.com/repos/oksyd/oksyd/releases/latest";
const RELEASES: &str = "https://github.com/oksyd/oksyd/releases";
const MAX_METADATA: usize = 1024 * 1024;
const MAX_PACKAGE: u64 = 256 * 1024 * 1024;

#[derive(Debug)]
pub(crate) enum Check {
    Unpublished,
    Current,
    Available(Release),
}

#[derive(Debug)]
pub(crate) struct Release {
    pub version: Version,
    package: Option<Package>,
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
        .connect_timeout(Duration::from_secs(5))
        .request_timeout(Duration::from_secs(12))
        .max_response_body_bytes(MAX_METADATA)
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

pub(crate) fn check(proxy: &str) -> Result<Check> {
    let response = run(async {
        Ok(client(proxy)?
            .get(API)
            .try_header("Accept", "application/vnd.github+json")?
            .total_timeout(Some(Duration::from_secs(15)))
            .send()
            .await?)
    })
    .context("GitHub release check failed")?;
    if response.status() == 404 {
        return Ok(Check::Unpublished);
    }
    ensure!(response.status() == 200, "unexpected release response");
    let packaged = cfg!(all(target_os = "linux", target_arch = "x86_64"))
        && std::env::current_exe().is_ok_and(|exe| exe == Path::new("/usr/bin/oksyd"));
    select(
        response.body(),
        &Version::parse(env!("CARGO_PKG_VERSION"))?,
        packaged,
    )
}

fn select(bytes: &[u8], installed: &Version, packaged: bool) -> Result<Check> {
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
    let package = if packaged && metadata.immutable {
        installer(&version, &metadata.assets)
    } else {
        None
    };
    Ok(Check::Available(Release { version, package }))
}

fn installer(version: &Version, assets: &[Asset]) -> Option<Package> {
    let name = format!("oksyd_{version}-1_amd64.deb");
    let mut matches = assets.iter().filter(|asset| asset.name == name);
    let asset = matches.next()?;
    if matches.next().is_some()
        || asset.state != "uploaded"
        || !(1..=MAX_PACKAGE).contains(&asset.size)
    {
        return None;
    }
    let hex = asset.digest.as_deref()?.strip_prefix("sha256:")?;
    if hex.len() != 64 {
        return None;
    }
    let mut sha256 = [0; 32];
    data_encoding::HEXLOWER
        .decode_mut(hex.as_bytes(), &mut sha256)
        .ok()?;
    Some(Package {
        name,
        size: asset.size,
        sha256,
    })
}

impl Release {
    pub(crate) fn page(&self) -> String {
        format!("{RELEASES}/tag/{}", self.version)
    }

    pub(crate) const fn has_installer(&self) -> bool {
        self.package.is_some()
    }

    pub(crate) fn download(
        &self,
        proxy: &str,
        progress: impl FnMut(u8) -> Result<()>,
    ) -> Result<PathBuf> {
        let package = self.package.as_ref().context("no verified installer")?;
        let url = package.url(&self.version)?;
        let dirs = ProjectDirs::from("io", "oksyd", "oksyd").context("no cache directory")?;
        let directory = dirs.cache_dir().join("updates");
        fs::create_dir_all(&directory)?;
        let path = directory.join("oksyd_amd64.deb");
        run(async {
            tokio::time::timeout(Duration::from_secs(180), async {
                let response = download_response(&client(proxy)?, url).await?;
                package.store(response, &path, progress).await
            })
            .await
            .context("installer download timed out")?
        })?;
        Ok(path)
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
        let response = client.get(url.as_str()).send_stream().await?;
        match response.status().as_u16() {
            200 => return Ok(response),
            301 | 302 | 303 | 307 | 308 => {
                let location = response
                    .headers()
                    .get("location")
                    .context("missing redirect")?;
                url = redirect(&url, location.to_str()?)?;
            }
            _ => anyhow::bail!("unexpected installer response"),
        }
    }
    anyhow::bail!("too many installer redirects")
}

impl Package {
    fn url(&self, version: &Version) -> Result<Url> {
        Url::parse(&format!("{RELEASES}/download/{version}/{}", self.name))
            .context("invalid installer URL")
    }

    async fn store(
        &self,
        mut reader: impl AsyncRead + Unpin,
        path: &Path,
        mut progress: impl FnMut(u8) -> Result<()>,
    ) -> Result<()> {
        let mut output = AtomicWriteFile::open(path)?;
        let mut hash = Sha256::new();
        let mut total = 0;
        let mut percent = 0;
        let mut buffer = [0; 16 * 1024];
        loop {
            let n = reader.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            total += n as u64;
            ensure!(total <= self.size, "installer exceeds the declared size");
            hash.update(&buffer[..n]);
            output.write_all(&buffer[..n])?;
            let next = u8::try_from(total * 100 / self.size)?;
            if next != percent {
                percent = next;
                progress(percent)?;
            }
        }
        ensure!(total == self.size, "incomplete installer");
        ensure!(
            <[u8; 32]>::from(hash.finalize()) == self.sha256,
            "installer SHA-256 mismatch"
        );
        output.commit()?;
        Ok(())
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
        let page_only = |value: &serde_json::Value, packaged| {
            let Check::Available(release) = choose(value, "0.1.0", packaged).unwrap() else {
                panic!("expected the release page");
            };
            assert!(!release.has_installer());
        };
        let mut release = metadata("0.10.0");
        page_only(&release, false);
        release["immutable"] = json!(false);
        page_only(&release, true);
        for (field, value) in [
            ("name", json!("oksyd_0.10.0-1_arm64.deb")),
            ("name", json!("oksyd_0.9.0-1_amd64.deb")),
            ("state", json!("open")),
            ("digest", json!(null)),
            ("digest", json!("sha256:ab")),
            ("digest", json!(format!("sha256:{}", "zz".repeat(32)))),
            ("size", json!(MAX_PACKAGE + 1)),
            ("size", json!(0)),
        ] {
            let mut release = metadata("0.10.0");
            release["assets"][0][field] = value;
            page_only(&release, true);
        }
    }

    #[test]
    fn only_an_intact_completed_download_replaces_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("payload");
        let package = Package {
            name: "payload".into(),
            size: 4,
            sha256: Sha256::digest(b"good").into(),
        };
        fs::write(&file, b"old").unwrap();
        for input in ["bad!", "go", "good!"] {
            assert!(run(package.store(input.as_bytes(), &file, |_| Ok(()))).is_err());
            assert_eq!(fs::read(&file).unwrap(), b"old");
        }
        assert!(run(package.store(&b"good"[..], &file, |_| anyhow::bail!("cancelled"))).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"old");
        let mut progress = Vec::new();
        run(package.store(&b"good"[..], &file, |pct| {
            progress.push(pct);
            Ok(())
        }))
        .unwrap();
        assert_eq!(progress, [100]);
        assert_eq!(fs::read(file).unwrap(), b"good");
    }
}
