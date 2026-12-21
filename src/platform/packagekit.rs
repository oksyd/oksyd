//! The system package manager owns authorization and installation. No privileged
//! helper or shell command is shipped by oksyd.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Outcome {
    Installed,
    Cancelled,
}

#[cfg(not(all(target_os = "linux", target_arch = "x86_64")))]
pub(crate) fn install(_: &std::path::Path, _: &semver::Version) -> anyhow::Result<Outcome> {
    anyhow::bail!("in-app installation requires the Ubuntu amd64 package")
}

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
pub(crate) use ubuntu::install;

#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
mod ubuntu;

#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
use ubuntu::transact;
#[cfg(all(test, target_os = "linux", target_arch = "x86_64"))]
mod tests;
