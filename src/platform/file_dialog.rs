//! Native, sandbox-compatible file selection for user-owned imports and exports.

use std::path::PathBuf;

use anyhow::Result;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FileDialogKind {
    Open,
    Save,
}

pub struct FileDialogOptions<'a> {
    pub kind: FileDialogKind,
    pub title: &'a str,
    pub accept_label: &'a str,
    pub filter_label: &'a str,
    pub mime_types: &'a [&'a str],
    pub globs: &'a [&'a str],
    pub suggested_name: Option<&'a str>,
}

/// Opens the desktop file chooser and returns a local filesystem path.
///
/// `None` represents an intentional cancellation and is not an error.
///
/// # Errors
///
/// Returns an error if the portal request fails or yields a non-file URI.
#[cfg(all(unix, not(target_os = "macos")))]
pub async fn choose_file(options: &FileDialogOptions<'_>) -> Result<Option<PathBuf>> {
    use anyhow::Context;
    use ashpd::{
        Error as PortalError,
        desktop::{
            ResponseError,
            file_chooser::{FileFilter, SelectedFiles},
        },
    };

    let filter = || {
        let filter = options
            .mime_types
            .iter()
            .fold(FileFilter::new(options.filter_label), |filter, mime| {
                filter.mimetype(mime)
            });
        options
            .globs
            .iter()
            .fold(filter, |filter, glob| filter.glob(glob))
    };
    let response = match options.kind {
        FileDialogKind::Open => {
            let request = SelectedFiles::open_file()
                .title(options.title)
                .accept_label(options.accept_label)
                .modal(true)
                .filter(filter())
                .send()
                .await
                .context("failed to open the file import dialog")?;
            request.response()
        }
        FileDialogKind::Save => {
            let mut builder = SelectedFiles::save_file()
                .title(options.title)
                .accept_label(options.accept_label)
                .modal(true)
                .filter(filter());
            if let Some(name) = options.suggested_name {
                builder = builder.current_name(name);
            }
            let request = builder
                .send()
                .await
                .context("failed to open the file export dialog")?;
            request.response()
        }
    };
    let response = match response {
        Ok(response) => response,
        Err(PortalError::Response(ResponseError::Cancelled)) => return Ok(None),
        Err(error) => return Err(error).context("the file chooser request failed"),
    };
    let uri = response
        .uris()
        .first()
        .context("the file chooser returned no path")?;
    url::Url::parse(uri.as_str())
        .context("the file chooser returned an invalid URI")?
        .to_file_path()
        .map(Some)
        .map_err(|()| anyhow::anyhow!("the file chooser returned a non-file URI"))
}

#[cfg(not(all(unix, not(target_os = "macos"))))]
pub async fn choose_file(_options: &FileDialogOptions<'_>) -> Result<Option<PathBuf>> {
    anyhow::bail!("native file dialogs are not supported on this platform yet")
}
