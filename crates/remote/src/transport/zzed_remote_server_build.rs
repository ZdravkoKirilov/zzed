#[cfg(any(debug_assertions, feature = "build-remote-server-binary"))]
use anyhow::{Context as _, Result};
#[cfg(any(debug_assertions, feature = "build-remote-server-binary"))]
use gpui::{AppContext as _, AsyncApp};
use settings::{RegisterSetting, Settings};
use settings_content::RemoteServerBuild;

#[derive(Clone, Copy, Debug, RegisterSetting)]
pub struct RemoteServerBuildSettings {
    // Only builds that compile the remote server from source read it; release builds
    // download the server instead.
    #[cfg_attr(
        not(any(debug_assertions, feature = "build-remote-server-binary")),
        allow(dead_code)
    )]
    pub build: RemoteServerBuild,
}

impl Settings for RemoteServerBuildSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self {
            build: content.remote.remote_server_build.unwrap_or_default(),
        }
    }
}

/// The `ZED_BUILD_REMOTE_SERVER` mode to use, and whether to skip cargo when the sources are
/// unchanged. The environment variable wins over the setting so one-off runs can still force a
/// mode.
#[cfg(any(debug_assertions, feature = "build-remote-server-binary"))]
pub(super) fn build_mode(cx: &AsyncApp) -> (String, bool) {
    if let Ok(value) = std::env::var("ZED_BUILD_REMOTE_SERVER") {
        return (value, false);
    }
    match RemoteServerBuildSettings::try_read_global(cx, |settings| settings.build)
        .unwrap_or_default()
    {
        RemoteServerBuild::Always => ("nocompress".to_string(), false),
        RemoteServerBuild::WhenChanged => ("nocompress".to_string(), true),
        RemoteServerBuild::Never => ("false".to_string(), false),
    }
}

/// Hashes everything that decides what `cargo build --package remote_server` produces: the
/// files of every workspace crate in its dependency graph (by path, size and modification
/// time, as cargo itself does), the workspace manifests and toolchain pins, the embedded
/// assets, and the build flags. Registry crates are pinned by Cargo.lock.
#[cfg(any(debug_assertions, feature = "build-remote-server-binary"))]
pub(super) async fn source_fingerprint(
    repo_root: &std::path::Path,
    triple: &str,
    build_inputs: String,
    cx: &mut AsyncApp,
) -> Result<String> {
    use collections::{HashMap, HashSet};
    use serde::Deserialize;
    use sha2::{Digest as _, Sha256};
    use std::path::PathBuf;

    #[derive(Deserialize)]
    struct Metadata {
        packages: Vec<Package>,
        resolve: Resolve,
    }
    #[derive(Deserialize)]
    struct Package {
        id: String,
        name: String,
        manifest_path: PathBuf,
        source: Option<String>,
    }
    #[derive(Deserialize)]
    struct Resolve {
        nodes: Vec<Node>,
    }
    #[derive(Deserialize)]
    struct Node {
        id: String,
        deps: Vec<NodeDependency>,
    }
    #[derive(Deserialize)]
    struct NodeDependency {
        pkg: String,
        dep_kinds: Vec<DependencyKind>,
    }
    #[derive(Deserialize)]
    struct DependencyKind {
        kind: Option<String>,
    }

    let output = util::command::new_command("cargo")
        .current_dir(repo_root)
        .args([
            "metadata",
            "--format-version",
            "1",
            "--filter-platform",
            triple,
        ])
        .kill_on_drop(true)
        .output()
        .await?;
    anyhow::ensure!(
        output.status.success(),
        "cargo metadata failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let repo_root = repo_root.to_path_buf();
    cx.background_spawn(async move {
        let metadata: Metadata = serde_json::from_slice(&output.stdout)?;
        let root_package = metadata
            .packages
            .iter()
            .find(|package| package.name == "remote_server" && package.source.is_none())
            .context("remote_server is not in the workspace metadata")?;
        let dependencies_by_package: HashMap<&str, Vec<&str>> = metadata
            .resolve
            .nodes
            .iter()
            .map(|node| {
                let dependencies = node
                    .deps
                    .iter()
                    // Dev-dependencies are only built for tests, not for the server binary.
                    .filter(|dependency| {
                        dependency
                            .dep_kinds
                            .iter()
                            .any(|kind| kind.kind.as_deref() != Some("dev"))
                    })
                    .map(|dependency| dependency.pkg.as_str())
                    .collect();
                (node.id.as_str(), dependencies)
            })
            .collect();

        let mut reachable = HashSet::default();
        let mut pending = vec![root_package.id.as_str()];
        while let Some(package_id) = pending.pop() {
            if reachable.insert(package_id) {
                pending.extend(
                    dependencies_by_package
                        .get(package_id)
                        .into_iter()
                        .flatten()
                        .copied(),
                );
            }
        }

        let mut source_roots: Vec<PathBuf> = metadata
            .packages
            .iter()
            .filter(|package| package.source.is_none() && reachable.contains(package.id.as_str()))
            .filter_map(|package| package.manifest_path.parent().map(PathBuf::from))
            .collect();
        // `debug-embed` compiles the assets folder into the binary.
        source_roots.push(repo_root.join("assets"));
        for file in [
            "Cargo.toml",
            "Cargo.lock",
            "rust-toolchain.toml",
            ".cargo/config.toml",
            // remote_server's build script reads the version from here.
            "crates/zed/Cargo.toml",
        ] {
            source_roots.push(repo_root.join(file));
        }
        source_roots.retain(|path| path.exists());
        source_roots.sort();
        source_roots.dedup();

        let mut hasher = Sha256::new();
        hasher.update(build_inputs.as_bytes());
        for source_root in &source_roots {
            let entries = walkdir::WalkDir::new(source_root)
                .sort_by_file_name()
                .into_iter()
                .filter_entry(|entry| {
                    !(entry.file_type().is_dir()
                        && matches!(
                            entry.file_name().to_str(),
                            Some("target" | ".git" | "node_modules")
                        ))
                });
            for entry in entries {
                let entry = entry?;
                if entry.file_type().is_dir() {
                    continue;
                }
                let file_metadata = entry.metadata()?;
                let modified = file_metadata
                    .modified()?
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default();
                hasher.update(entry.path().to_string_lossy().as_bytes());
                hasher.update(file_metadata.len().to_le_bytes());
                hasher.update(modified.as_nanos().to_le_bytes());
            }
        }
        anyhow::Ok(format!("{:x}", hasher.finalize()))
    })
    .await
}
