use super::*;
use sha2::{Digest, Sha256};
use std::fs;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const UNAVAILABLE: &str = "503 Unavailable\r\nContent-Length: 0\r\n\r\n";
const LIMITED: &str = "403 Forbidden\r\nX-RateLimit-Remaining: 0\r\nContent-Length: 0\r\n\r\n";
const COMPLETE: &str = "200 OK\r\nContent-Length: 4\r\n\r\ngood";

// Use the real HTTP reader so a socket closed mid-body is distinguishable
// from a complete response containing an invalid installer.
async fn server(responses: &'static [&'static str]) -> Result<(Client, Url)> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = Url::parse(&format!("http://{}/package", listener.local_addr()?))?;
    let client = Client::builder(url.origin().ascii_serialization())
        .retry_policy(RetryPolicy::disabled())
        .redirect_policy(RedirectPolicy::none())
        .default_status_policy(StatusPolicy::Response)
        .request_timeout(Duration::from_secs(2))
        .build()?;
    tokio::spawn(async move {
        for response in responses {
            let (socket, _) = listener.accept().await?;
            let mut reader = BufReader::new(socket);
            let mut line = String::new();
            while reader.read_line(&mut line).await? != 0 && line != "\r\n" {
                line.clear();
            }
            let response =
                format!("HTTP/1.1 {response}").replacen("\r\n", "\r\nConnection: close\r\n", 1);
            reader.get_mut().write_all(response.as_bytes()).await?;
        }
        Ok::<_, std::io::Error>(())
    });
    Ok((client, url))
}

fn package() -> Package {
    Package {
        name: "test.deb".into(),
        size: 4,
        sha256: Sha256::digest(b"good").into(),
    }
}

#[test]
fn a_stalled_request_is_retryable_and_does_not_log_its_url() -> Result<()> {
    run(async {
        // Listen without answering the request.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = Url::parse(&format!(
            "http://{}/package?token=secret",
            listener.local_addr()?
        ))?;
        let client = Client::builder(url.origin().ascii_serialization())
            .retry_policy(RetryPolicy::disabled())
            .request_timeout(Duration::from_millis(100))
            .build()?;
        let error = download_response(&client, url).await.unwrap_err();
        let failure = Failure::from_error(&error);
        assert_eq!(failure, Failure::Timeout);
        assert!(failure.retryable());
        assert!(!failure.diagnostic(&error).contains("secret"));
        Ok(())
    })
}

#[test]
fn cache_errors_include_the_operation_but_never_retry_or_log_the_path() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("private").join("installer");
    let error = run(package().store(&b"good"[..], &path, &CancellationToken::new(), |_| Ok(())))
        .unwrap_err();
    let failure = Failure::from_error(&error);
    assert_eq!(failure, Failure::Cache("open"));
    assert!(!failure.retryable());
    assert_eq!(
        failure.diagnostic(&error),
        "update cache open failed (NotFound)"
    );
    Ok(())
}

#[test]
fn check_retries_unavailable_but_preserves_rate_limit_and_forbidden() -> Result<()> {
    run(async {
        let (client, url) = server(&[UNAVAILABLE, COMPLETE]).await?;
        assert_eq!(
            release_metadata(&client, url.as_str())
                .await?
                .body()
                .as_ref(),
            b"good"
        );
        for (responses, expected) in [
            (&[LIMITED, COMPLETE], Failure::RateLimited(403)),
            (
                &["403 Forbidden\r\nContent-Length: 0\r\n\r\n", COMPLETE],
                Failure::Http(403),
            ),
            (
                &[
                    "429 Too Many Requests\r\nContent-Length: 0\r\n\r\n",
                    COMPLETE,
                ],
                Failure::RateLimited(429),
            ),
        ] {
            let (client, url) = server(responses).await?;
            let error = release_metadata(&client, url.as_str()).await.unwrap_err();
            assert_eq!(Failure::from_error(&error), expected);
        }
        Ok(())
    })
}

#[test]
fn interrupted_body_restarts_cleanly_and_shares_retry_budget_with_http_errors() -> Result<()> {
    use DownloadProgress::{Received, Retrying, Verifying};

    run(async {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("installer");
        fs::write(&path, b"old")?;
        let (client, url) = server(&[
            "200 OK\r\nContent-Length: 4\r\n\r\nxx",
            UNAVAILABLE,
            COMPLETE,
        ])
        .await?;
        let mut events = Vec::new();
        package()
            .download(&client, &url, &path, &CancellationToken::new(), |event| {
                assert_eq!(fs::read(&path)?, b"old");
                events.push(event);
                Ok(())
            })
            .await?;
        assert_eq!(
            events,
            [
                Received(0),
                Received(2),
                Retrying(2),
                Retrying(3),
                Received(0),
                Received(4),
                Verifying
            ]
        );
        assert_eq!(fs::read(&path)?, b"good");
        assert_eq!(fs::read_dir(dir.path())?.count(), 1);
        Ok(())
    })
}

#[test]
fn retries_are_bounded_and_cancellable_during_backoff() -> Result<()> {
    run(async {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("installer");
        for cancel in [false, true] {
            let (client, url) = server(&[UNAVAILABLE, UNAVAILABLE, UNAVAILABLE, COMPLETE]).await?;
            let token = CancellationToken::new();
            let mut retries = Vec::new();
            let package = package();
            let download = package.download(&client, &url, &path, &token, |event| {
                retries.push(event);
                if cancel {
                    token.cancel();
                }
                Ok(())
            });
            let error = download_with_deadline(&token, download).await.unwrap_err();
            if cancel {
                assert_eq!(error.to_string(), "download cancelled");
                assert_eq!(retries, [DownloadProgress::Retrying(2)]);
            } else {
                assert_eq!(Failure::from_error(&error), Failure::Http(503));
                assert_eq!(
                    retries,
                    [DownloadProgress::Retrying(2), DownloadProgress::Retrying(3)]
                );
            }
            assert!(!path.exists());
        }
        Ok(())
    })
}

#[test]
fn invalid_downloads_are_not_retried_or_logged_verbatim() -> Result<()> {
    run(async {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("installer");
        for (responses, expected) in [
            (&[LIMITED, COMPLETE], Failure::RateLimited(403)),
            (
                &[
                    "302 Found\r\nLocation: https://private.invalid/file?token=secret\r\nContent-Length: 0\r\n\r\n",
                    COMPLETE,
                ],
                Failure::Redirect,
            ),
            (
                &["200 OK\r\nContent-Length: 4\r\n\r\noops", COMPLETE],
                Failure::Checksum,
            ),
            (
                &["200 OK\r\nContent-Length: 2\r\n\r\ngo", COMPLETE],
                Failure::Size {
                    received: 2,
                    expected: 4,
                },
            ),
        ] {
            let (client, url) = server(responses).await?;
            let error = package()
                .download(&client, &url, &path, &CancellationToken::new(), |event| {
                    assert!(!matches!(event, DownloadProgress::Retrying(_)));
                    Ok(())
                })
                .await
                .unwrap_err();
            let failure = Failure::from_error(&error);
            assert_eq!(failure, expected);
            assert!(!failure.diagnostic(&error).contains("secret"));
            assert!(!path.exists());
        }
        Ok(())
    })
}
