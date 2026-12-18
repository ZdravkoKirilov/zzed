//! Ties a published Zzed build to the GitHub release it ships in.

/// The fork's release tag this build was published under, such as `zzed-v1.34.0-1`. The release
/// workflow sets it at compile time; local builds have none.
pub const RELEASE_TAG: Option<&str> = option_env!("ZZED_RELEASE_TAG");

/// The version part of a dev-channel remote server's file name on the host.
///
/// Upstream always uses `build`, and a host that already has that file keeps it. A published
/// build names the file after its release instead, so installing a newer Zzed fetches a newer
/// server.
pub fn dev_remote_server_version() -> String {
    RELEASE_TAG.unwrap_or("build").to_string()
}
