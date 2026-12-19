//! Zzed: npx registry agents whose package bin is a native executable. Droid's postinstall
//! replaces its Node shim with the platform binary, which Node can't run.

use std::io::Read as _;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context as _, Result};
use fs::Fs;

const NATIVE_EXECUTABLE_MAGIC: &[&[u8]] = &[
    b"\x7fELF",
    b"MZ",
    // Mach-O, thin in either byte order and universal.
    b"\xfe\xed\xfa\xce",
    b"\xfe\xed\xfa\xcf",
    b"\xce\xfa\xed\xfe",
    b"\xcf\xfa\xed\xfe",
    b"\xca\xfe\xba\xbe",
];

/// The program that starts `executable` and its first arguments: the file itself when it's
/// native, else Node running it.
pub(super) async fn launch_command(
    fs: &Arc<dyn Fs>,
    node_binary: PathBuf,
    executable: PathBuf,
) -> Result<(PathBuf, Vec<String>)> {
    let mut start = Vec::new();
    fs.open_sync(&executable)
        .await
        .and_then(|file| Ok(file.take(4).read_to_end(&mut start)?))
        .with_context(|| format!("reading the agent's executable {}", executable.display()))?;
    if NATIVE_EXECUTABLE_MAGIC
        .iter()
        .any(|magic| start.starts_with(magic))
    {
        Ok((executable, Vec::new()))
    } else {
        Ok((node_binary, vec![executable.to_string_lossy().into_owned()]))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;

    #[gpui::test]
    async fn test_native_package_bins_start_without_node(cx: &mut TestAppContext) {
        cx.executor().allow_parking();
        let directory = tempfile::tempdir().expect("test directory");
        let fs: Arc<dyn Fs> = fs::RealFs::new(None, cx.executor());
        let node = PathBuf::from("/node");
        let bin = directory.path().join("droid");

        for native in [
            b"\x7fELF\x02\x01\x01".as_slice(),
            b"MZ\x90\x00",
            b"\xcf\xfa\xed\xfe\x0c",
        ] {
            std::fs::write(&bin, native).expect("native bin");
            assert_eq!(
                launch_command(&fs, node.clone(), bin.clone())
                    .await
                    .expect("native command"),
                (bin.clone(), Vec::new())
            );
        }
        for script in ["#!/usr/bin/env node\n", "x", ""] {
            std::fs::write(&bin, script).expect("script bin");
            assert_eq!(
                launch_command(&fs, node.clone(), bin.clone())
                    .await
                    .expect("script command"),
                (node.clone(), vec![bin.to_string_lossy().into_owned()])
            );
        }
    }
}
