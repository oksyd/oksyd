use std::{path::Path, process::Command, time::Duration};

use anyhow::{Context, Result, bail, ensure};
use async_io::Timer;
use futures_util::{
    StreamExt,
    future::{Either, select},
};
use semver::Version;
use zbus::{Connection, Proxy, proxy::MethodFlags, zvariant::OwnedObjectPath};

use super::Outcome;

const SERVICE: &str = "org.freedesktop.PackageKit";
const TRANSACTION: &str = "org.freedesktop.PackageKit.Transaction";
const TIMEOUT: Duration = Duration::from_mins(10);
const FIELDS: &str = "--showformat=${Package}\t${Version}\t${Architecture}";

pub(crate) fn install(path: &Path, version: &Version) -> Result<Outcome> {
    let expected = format!("oksyd\t{version}-1\tamd64");
    let installed = installed_package()?;
    if installed == expected {
        // The user may have completed an earlier attempt outside this process.
        return Ok(Outcome::Installed);
    }
    ensure!(
        installed == format!("oksyd\t{}-1\tamd64", env!("CARGO_PKG_VERSION")),
        "the installed package changed since launch"
    );
    let package = Command::new("/usr/bin/dpkg-deb")
        .args(["--show", FIELDS, "--"])
        .arg(path)
        .output()
        .context("failed to inspect the update package")?;
    ensure!(
        package.status.success() && package.stdout == expected.as_bytes(),
        "unexpected update package identity"
    );

    let file = path.to_str().context("the update path is not UTF-8")?;
    let result = async_io::block_on(async {
        let installation = async {
            let connection = Connection::system().await?;
            transact(&connection, file).await
        };
        match select(std::pin::pin!(installation), Timer::after(TIMEOUT)).await {
            Either::Left((result, _)) => result,
            Either::Right(_) => bail!("package installation timed out"),
        }
    })?;
    if result == Outcome::Installed {
        ensure!(
            installed_package()? == expected,
            "the package manager did not install the requested version"
        );
    }
    Ok(result)
}

fn installed_package() -> Result<String> {
    let info = Command::new("/usr/bin/dpkg-query")
        .args(["--show", &format!("{FIELDS}\t${{Status}}"), "oksyd"])
        .output()
        .context("failed to read the installed package version")?;
    ensure!(info.status.success(), "oksyd is not installed by dpkg");
    let identity = std::str::from_utf8(&info.stdout)?
        .strip_suffix("\tinstall ok installed")
        .context("oksyd is held or incompletely installed")?;
    Ok(identity.to_owned())
}

// PackageKit's stable wire values (PkExitEnum and PkErrorEnum).
const SUCCESS: u32 = 1;
const CANCELLED: u32 = 3;
const TRANSACTION_CANCELLED: u32 = 17;
const NOT_AUTHORIZED: u32 = 48;

pub(super) async fn transact(connection: &Connection, path: &str) -> Result<Outcome> {
    let service = Proxy::new(connection, SERVICE, "/org/freedesktop/PackageKit", SERVICE).await?;
    let id: OwnedObjectPath = service.call("CreateTransaction", &()).await?;
    let transaction = Proxy::new(connection, SERVICE, id, TRANSACTION).await?;
    let (): () = transaction
        .call("SetHints", &(["interactive=true"].as_slice(),))
        .await?;
    // Subscribe before issuing the request. Successful dispatch is not success:
    // polkit may still refuse authorization or the package manager may fail.
    let mut signals = transaction.receive_all_signals().await?;
    let request = transaction
        .call_with_flags::<_, _, ()>(
            "InstallFiles",
            MethodFlags::AllowInteractiveAuth.into(),
            &(0_u64, [path].as_slice()),
        )
        .await;
    match request {
        Err(zbus::Error::MethodError(name, _, _))
            if matches!(
                name.as_str(),
                "org.freedesktop.PackageKit.Transaction.RefusedByPolicy"
                    | "org.freedesktop.PolicyKit1.Error.Cancelled"
                    | "org.freedesktop.PackageKit.Transaction.NotAuthorized"
            ) =>
        {
            return Ok(Outcome::Cancelled);
        }
        result => {
            result.context("PackageKit rejected the installation request")?;
        }
    }
    let mut error = None;
    while let Some(message) = signals.next().await {
        match message
            .header()
            .member()
            .map(zbus::names::MemberName::as_str)
        {
            Some("ErrorCode") => {
                // Do not log backend details; they may contain private paths.
                let (code, _): (u32, String) = message.body().deserialize()?;
                error = Some(code);
            }
            Some("Finished") => {
                let (exit, _): (u32, u32) = message.body().deserialize()?;
                return match (exit, error) {
                    (SUCCESS, None) => Ok(Outcome::Installed),
                    (CANCELLED, _) | (_, Some(TRANSACTION_CANCELLED | NOT_AUTHORIZED)) => {
                        Ok(Outcome::Cancelled)
                    }
                    _ => bail!("PackageKit installation failed (exit {exit}, error {error:?})"),
                };
            }
            Some("Destroy") => break,
            _ => {}
        }
    }
    bail!("PackageKit transaction ended without a result")
}
