> [!IMPORTANT]
> Remove this line to confirm you've reviewed this PR before submitting.

# Zzed

Zzed is a personal fork of [Zed](https://github.com/zed-industries/zed) built around working with coding agents. Its code lives on the `zzed` branch. The original Zed README starts [further down](#zed).

## What Zzed adds to Zed

These work with any agent you run in Zed, such as Claude Code, Codex or Droid, unless a line says otherwise. Most also work in SSH and WSL projects.

### Agent chats

- **Chats as tabs.** Open a chat as an editor tab, next to your code. Start one from the tab bar's **+** menu, or move an open chat between a tab and the agent panel. You can rename a tab, or make its chat ephemeral so that closing the tab deletes it.
- **Continue in New Chat.** Hand a chat over to a new one, with the same agent or another. The new chat gets the transcript, or a summary written by a model you choose.
- **Fork from any turn.** The fork button at the end of a turn starts a new chat with the history up to that point, in any agent.
- **Mention other chats.** Type `@` and pick a thread from the same worktree to give an agent that chat's transcript. **Copy Thread Reference** does the same by copy and paste.
- **Reply to a selection.** Select part of an agent's answer and press `cmd-'` (`ctrl-'` on Windows and Linux) to quote it with your comment. You can collect several quotes before you send.
- **Add code to the right chat.** The editor's right-click menu names the chat your selection will go to, and lets you pick another open one.
- **Easier long chats.** Marks along the right edge jump to each of your prompts. Long tool output is cut to a preview. Screenshots show inline, file paths are clickable, and running subagents are listed above the message box.

### Agents working together

Every agent gets built-in tools to work with your other chats. An agent can list and read open chats, message them and wait for their replies. It can also start a new chat with the agent, model and reasoning effort it chooses, in a new git worktree if needed.

### Reviewing changes

- **Keep or reject any agent's edits.** Zed's review bar also covers agents that write files to disk themselves, including edits they make with shell commands. Files deleted by a shell command aren't shown.
- **Review a diff like a pull request.** Mark files as **Viewed** to fold them, hide tests, or choose which files to show. Your progress is saved, and a file is unmarked when its diff changes. If the branch has an open GitHub pull request, the marks sync with GitHub.
- **Let an agent guide the review.** Ask an agent to show only the files behind one idea, split the diff into chapters with notes, or point at specific lines.
- **Image diffs.** Click a changed image in the git panel to see the old and new versions side by side.

### Learning design patterns

- **Notes while you work.** When an agent writes a plan or reviews a diff and spots a design pattern you're learning, it adds a short card to the chat: the situation, what goes wrong without the pattern, and an example in your repository. When a pattern is due for a recall, the card asks you for its name first.
- **Pattern journal.** The graduation cap in the status bar opens the patterns met in this repository, grouped into due, learning and solid. Click **Discuss in…** to talk one through with an agent. You can edit, remove and restore entries there, or ask an agent to. The journal can import the file of the `zk-mentor` or `pattern-mentor` skill. You can turn the notes off there, or the whole feature with the `agent.pattern_journal` setting, which keeps the history.

### Git and pull requests

- **Pull request status.** The git panel and the status bar show the branch's GitHub pull request and its CI checks. From there you can merge, turn on auto-merge, update the branch or mark a draft as ready.
- **Refresh button.** Rescan the repository from the git panel when a change made outside the editor doesn't show up.
- **Line counts.** The Staged and Unstaged headers each show their added and removed lines.

The pull request features need the [GitHub CLI](https://cli.github.com), signed in on your machine or on the project's SSH or WSL host.

### Worktrees in the sidebar

- **Only the current worktree's chats.** The sidebar hides chats from other worktrees and projects. A button in its bottom bar shows them all.
- **Worktree list.** Your other projects and worktrees are listed below the chats. A spinner marks the ones where an agent is working, and a dot marks the ones with a finished chat you haven't seen or an agent waiting for you.

### Usage and sync

- **Subscription usage.** The status bar shows how close you are to your Claude, ChatGPT, Droid or Muse Code limits. Click it for the details. Droid needs a Factory API key.
- **Chats on all your devices.** Sync chats through your own [Turso](https://turso.tech) database, encrypted before they leave your device. A chat whose agent can't load it on the current device opens as a read-only transcript. Sync is off until you run `zzed: configure cloud sync` from the command palette.

## Install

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

A plain `cargo build --release` leaves out two things. The `--features` option lets Zzed build the server for WSL and SSH connections. The `--config` option turns on the beta agent features, such as forking a chat within the same agent's session.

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
