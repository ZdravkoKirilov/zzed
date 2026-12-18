//! Updates and remote servers for published Zzed builds, from the fork's GitHub releases.

use std::sync::Arc;

use anyhow::{Context as _, Result};
use http_client::HttpClient;
use release_channel::zzed_release::RELEASE_TAG;
use semver::Version;

use crate::{AutoUpdateStatus, ReleaseAsset};

const REPOSITORY: &str = "ZdravkoKirilov/zzed";

/// The requested asset from the fork's releases. Zed's own releases are never an answer: the app
/// would replace Zzed, and the remote server lacks Zzed's protocol messages.
///
/// The remote server comes from the release this build belongs to, and the app from the latest.
pub(crate) async fn release_asset(
    asset: &str,
    os: &str,
    arch: &str,
    http_client: Arc<dyn HttpClient>,
) -> Result<ReleaseAsset> {
    let tag = RELEASE_TAG.context(
        "this Zzed build was not published as a release, so it has nothing to download; \
         to connect to remote projects, build Zzed with \
         `--features remote/build-remote-server-binary`",
    )?;
    if asset == "zed-remote-server" {
        return Ok(ReleaseAsset {
            version: tag.to_string(),
            url: remote_server_url(tag, os, arch),
        });
    }

    let release =
        github_releases::latest_github_release(REPOSITORY, true, false, http_client).await?;
    let version = release_version(&release.tag_name)?;
    let installer = format!("Zzed-{os}-{arch}.exe");
    let url = release
        .assets
        .into_iter()
        .find(|asset| asset.name == installer)
        .with_context(|| format!("Zzed release {} has no {installer}", release.tag_name))?
        .browser_download_url;
    Ok(ReleaseAsset {
        version: version.to_string(),
        url,
    })
}

/// The version to update to, if the fetched one is newer than the installed or downloaded one.
///
/// Upstream's check ignores the pre-release field, which is where Zzed keeps its build number.
pub(crate) fn newer_version(
    installed_tag: &str,
    fetched_version: &str,
    status: AutoUpdateStatus,
) -> Result<Option<Version>> {
    let fetched_version = fetched_version.parse::<Version>()?;
    let current_version = match status {
        AutoUpdateStatus::Updated { version } => version,
        _ => release_version(installed_tag)?,
    };
    Ok((fetched_version > current_version).then_some(fetched_version))
}

pub(crate) fn release_notes_url() -> Option<String> {
    RELEASE_TAG.map(|tag| format!("https://github.com/{REPOSITORY}/releases/tag/{tag}"))
}

fn release_version(tag: &str) -> Result<Version> {
    tag.strip_prefix("zzed-v")
        .with_context(|| format!("{tag:?} is not a Zzed release tag"))?
        .parse()
        .with_context(|| format!("parsing the version in Zzed release tag {tag:?}"))
}

fn remote_server_url(tag: &str, os: &str, arch: &str) -> String {
    let extension = if os == "windows" { "zip" } else { "gz" };
    format!(
        "https://github.com/{REPOSITORY}/releases/download/{tag}/zed-remote-server-{os}-{arch}.{extension}"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_remote_server_url() {
        assert_eq!(
            remote_server_url("zzed-v1.34.0-1", "linux", "x86_64"),
            "https://github.com/ZdravkoKirilov/zzed/releases/download/zzed-v1.34.0-1/zed-remote-server-linux-x86_64.gz"
        );
    }

    #[test]
    fn test_newer_version_compares_build_numbers() -> Result<()> {
        let newer = |installed, fetched| newer_version(installed, fetched, AutoUpdateStatus::Idle);

        assert_eq!(newer("zzed-v1.34.0-9", "1.34.0-9")?, None);
        assert_eq!(newer("zzed-v1.34.0-9", "1.34.0-8")?, None);
        assert_eq!(
            newer("zzed-v1.34.0-9", "1.34.0-10")?,
            Some("1.34.0-10".parse()?)
        );
        assert_eq!(
            newer("zzed-v1.34.0-9", "1.35.0-10")?,
            Some("1.35.0-10".parse()?)
        );
        Ok(())
    }

    #[test]
    fn test_newer_version_skips_an_update_that_is_already_downloaded() -> Result<()> {
        let status = AutoUpdateStatus::Updated {
            version: "1.34.0-10".parse()?,
        };
        assert_eq!(newer_version("zzed-v1.34.0-9", "1.34.0-10", status)?, None);
        Ok(())
    }
}
