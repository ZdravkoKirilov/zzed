> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Zzed

Zzed is a personal fork of [Zed](https://github.com/zed-industries/zed) built around working with coding agents. Its code lives on the `zzed` branch. The original Zed README starts [further down](#zed).

| Where you want to run it | How to get it |
|---|---|
| Windows, including projects in WSL | [Download the installer](#windows-and-wsl) |
| macOS | [Build it](#macos) |
| Linux, or inside WSL as a Linux app | [Build it](#linux-or-inside-wsl) |

Zzed calls itself "Zed Dev" in menus and windows. It can sit next to the official Zed, but both read the same settings file unless you start Zzed with `--user-data-dir <folder>`.

## Windows and WSL

1. Download `Zzed-windows-x86_64.exe` from the [latest release](https://github.com/ZdravkoKirilov/zzed/releases/latest) and run it.
2. The installer isn't signed, so Windows SmartScreen stops it the first time. Choose **More info**, then **Run anyway**.
3. Open **Zed Dev** from the Start menu.
4. To work on a project in WSL, open the command palette with `ctrl-shift-p`, run `projects: open wsl` and pick your distribution. Keep the project on the Linux disk (such as `~/projects`), because `/mnt/c` is slow and misses file changes.

The first WSL or SSH connection downloads the Linux server from the same release as the app. You don't need Rust or a build on either side.

Zzed checks this repository's releases every hour and offers the update in the title bar, as Zed does. To check right away, run `auto update: check` from the command palette. After an update, the next connection fetches the matching server.

## macOS

You need about 20 GB of free disk space, and:

- [rustup](https://rustup.rs). The repository pins its Rust version, and rustup installs it. If mise or asdf also manages Rust, run `~/.cargo/bin/cargo` so the pinned version is used.
- Xcode, opened once, plus its Metal compiler: `xcodebuild -downloadComponent MetalToolchain`.
- CMake and Zig: `brew install cmake zig`. Zig builds the Linux server when you connect to WSL or SSH.

```bash
git clone --branch zzed https://github.com/ZdravkoKirilov/zzed.git
cd zzed
cargo build --release -p zed --features remote/build-remote-server-binary --config 'profile.release.package.feature_flags.debug-assertions=true'
```

A plain `cargo build --release` leaves out two things. The `--features` option lets Zzed build the server for WSL and SSH connections. The `--config` option turns on the beta agent features, such as "Fork from here".

Run it with its own settings and data folder:

```bash
target/release/zed --user-data-dir ~/zzed-data
```

To open it like any other app, make a small launcher. Run this in the repository folder:

```bash
app=~/Applications/Zzed.app/Contents
mkdir -p "$app/MacOS"
cat > "$app/Info.plist" <<'PLIST'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleName</key><string>Zzed</string>
  <key>CFBundleIdentifier</key><string>dev.zzed.launcher</string>
  <key>CFBundleExecutable</key><string>Zzed</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>LSUIElement</key><true/>
</dict>
</plist>
PLIST
cat > "$app/MacOS/Zzed" <<LAUNCHER
#!/bin/sh
exec "$PWD/target/release/zed" --user-data-dir "$HOME/zzed-data" "\$@"
LAUNCHER
chmod +x "$app/MacOS/Zzed"
```

To update, run `git pull` and the build command again. Quit Zzed before you reopen it, because two copies can run on the same data.

## Linux, or inside WSL

On Windows, the [installer](#windows-and-wsl) is the easier choice. Build here if you want Zzed to run as a Linux app. In WSL its window opens through WSLg.

Clone to the Linux disk, not `/mnt/c`. The build needs tens of GB (check with `df -h ~`).

```bash
curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
. "$HOME/.cargo/env"
git clone --branch zzed https://github.com/ZdravkoKirilov/zzed.git ~/projects/zzed
cd ~/projects/zzed
./script/linux
cargo build --release -p zed --features remote/build-remote-server-binary --config 'profile.release.package.feature_flags.debug-assertions=true'
target/release/zed
```

`./script/linux` installs the system packages and asks for your sudo password.

## Publish a release

Releases are built only when someone starts them:

1. Open the [`zzed_release` workflow](https://github.com/ZdravkoKirilov/zzed/actions/workflows/zzed_release.yml).
2. Choose **Run workflow**, pick the `zzed` branch and confirm.

It builds the Windows installer and the Linux servers (x86_64 and aarch64), then publishes them together as a GitHub release. The release is named after the Zed version and the workflow's run number, such as `zzed-v1.34.0-7`. Installed copies of Zzed offer it as an update.

---

# Zed

[![Zed](https://img.shields.io/endpoint?url=https://raw.githubusercontent.com/zed-industries/zed/main/assets/badge/v0.json)](https://zed.dev)
[![CI](https://github.com/zed-industries/zed/actions/workflows/run_tests.yml/badge.svg)](https://github.com/zed-industries/zed/actions/workflows/run_tests.yml)

Welcome to Zed, a high-performance, multiplayer code editor from the creators of [Atom](https://github.com/atom/atom) and [Tree-sitter](https://github.com/tree-sitter/tree-sitter).

---

### Installation

On macOS, Linux, and Windows you can [download Zed directly](https://zed.dev/download) or install Zed via your local package manager ([macOS](https://zed.dev/docs/installation#macos)/[Linux](https://zed.dev/docs/linux#installing-via-a-package-manager)/[Windows](https://zed.dev/docs/windows#package-managers)).

Other platforms are not yet available:

- Web ([tracking discussion](https://github.com/zed-industries/zed/discussions/26195))

### Developing Zed

- [Building Zed for macOS](./docs/src/development/macos.md)
- [Building Zed for Linux](./docs/src/development/linux.md)
- [Building Zed for Windows](./docs/src/development/windows.md)

### Contributing

See [CONTRIBUTING.md](./CONTRIBUTING.md) for ways you can contribute to Zed.

Also... we're hiring! Check out our [jobs](https://zed.dev/jobs) page for open roles.

### Licensing

Zed source code is licensed primarily under GPL-3.0-or-later, with Apache-2.0 components where marked.

License information for third party dependencies must be correctly provided for CI to pass.

We use [`cargo-about`](https://github.com/EmbarkStudios/cargo-about) to automatically comply with open source licenses. If CI is failing, check the following:

- Is it showing a `no license specified` error for a crate you've created? If so, add `publish = false` under `[package]` in your crate's Cargo.toml.
- Is the error `failed to satisfy license requirements` for a dependency? If so, first determine what license the project has and whether this system is sufficient to comply with this license's requirements. If you're unsure, ask a lawyer. Once you've verified that this system is acceptable add the license's SPDX identifier to the `accepted` array in `script/licenses/zed-licenses.toml`.
- Is `cargo-about` unable to find the license for a dependency? If so, add a clarification field at the end of `script/licenses/zed-licenses.toml`, as specified in the [cargo-about book](https://embarkstudios.github.io/cargo-about/cli/generate/config.html#crate-configuration).

## Sponsorship

Zed is developed by **Zed Industries, Inc.**, a for-profit company.

If you’d like to financially support the project, you can do so via GitHub Sponsors.
Sponsorships go directly to Zed Industries and are used as general company revenue.
There are no perks or entitlements associated with sponsorship.
