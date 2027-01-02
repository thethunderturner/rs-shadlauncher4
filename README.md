<!--
SPDX-FileCopyrightText: 2026 rs-shadLauncher4 Project
SPDX-License-Identifier: GPL-2.0-or-later
-->

<p align="center">
  <img src="src/assets/icon.png" alt="rs-shadLauncher4 icon" width="256" height="256">
</p>

An egui-based game launcher for the shadPS4 emulator. This launcher helps you efficiently manage your PS4 library, and their compatibility statuses according to the [compatibility repo](https://github.com/shadps4-compatibility/shadps4-game-compatibility). You can launch your titles with either default or custom configurations. The launcher is written in Rust, so it's designed to be fast. Your game metadata are stored locally in a sqlite file.

---
## Features

- **Game List:** See your games in a table like format. Grid view coming soon. You can search by title ID or title, by category (Demo, TV, etc), and also make your own folders which you can add any game you want.
- **PKG Install** - Coming soon.
- **ZArchive (.zar) Support** - Right-click a title and choose **ZAR Compression** to compress or extract the game and its patch. Confirm which original folders or archives will be deleted before starting. The launcher verifies the archives, updates the game list, and automatically deletes the originals after successful conversion. You can launch archived games directly.
- **Trophy Viewer** - Coming soon.
- **DLC Viewer** - Coming soon.
- **SFO Viewer** - Right-click a title and choose **SFO Viewer**. Select **App** or **Patch** to inspect its `param.sfo` in a dark table with keys, types, values, and descriptions for supported fields. Edit text or unsigned integers inline, then **Save** or **Discard** your changes before switching files or closing. `TITLE_ID`, `CONTENT_ID`, raw data, and special-format fields are read-only. Extract ZAR archives before editing.
- **npbind.dat Viewer** - Coming soon.
- **Cheats & Patches** - Coming soon.
- **Game Compatibility** - View title compatibility reports, or you can submit one.
- **Crypto Key Manager** - Open **Utilities → Crypto Key Manager** to load, edit, and save keys for title update checks, trophies, and package installation.
- **Network Host Overrides** - Coming soon.
- **User Accounts** - Open **Manage → Manage Users** to create or delete users. Right-click a user to set their color, assign a controller port, or configure shadNet.
- **Controls Configuration** - Coming soon.
- **Hotkeys** - Coming soon.
- **Per-Game Custom Configuration** - You can create custom configurations (settings) for each title and launch it with that.
- **Desktop Shortcuts** - Coming soon.
- **Settings** - General, Frontend, Graphics, User, Input, Network, Paths, Log, Debug, Experimental
- **Version Manager & Changelog** - Launch your titles with releases, pre-releases or custom shadPS4 forks.
- **Update Checker** - You can update the launcher from the launcher.
- **Logging** - View title log from the launcher, and makes it easy to submit reports
- **UI Customization** - Choose themes, background title music, background and icon for each title (if applicable), language support coming soon.


# Clone the repository
Install Git first if it is missing. On Windows, use [Git for Windows](https://git-scm.com/install/windows).

```sh
git clone --recursive https://github.com/thethunderturner/rs-shadlauncher4.git
cd rs-shadlauncher4

# If you cloned without --recursive:
git submodule update --init --recursive
```

# Build on Linux
## Arch Linux
### Installation

```sh
sudo pacman -S --needed base-devel git cmake rustup alsa-lib openal \
  libx11 libxext libxrandr libxcursor libxfixes libxi libxss libxtst libxkbcommon wayland
rustup default stable
```

## Ubuntu
### Installation

```sh
sudo apt update
sudo apt install build-essential git curl cmake pkg-config \
  libasound2-dev libopenal1 libx11-dev libxext-dev libxrandr-dev \
  libxcursor-dev libxfixes-dev libxi-dev libxss-dev libxtst-dev \
  libxkbcommon-dev libwayland-dev

curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh
. "$HOME/.cargo/env"
```

## Build and run
From the repository directory, run `cargo build --release --locked` to build or
`cargo run --release --locked` to build and open the launcher. The executable is
`target/release/rs-shadLauncher4`.

# Build on Windows
## Installation
1. Install the [Visual Studio C++ Build Tools](https://rust-lang.github.io/rustup/installation/windows-msvc.html) with the **Desktop development with C++** workload and a Windows SDK.
2. Install [CMake](https://cmake.org/download/) and add it to your `PATH` during installation.
3. Install [Rust with rustup](https://rust-lang.org/tools/install/) and select the MSVC toolchain.

## Build and run
Open **Developer PowerShell for Visual Studio** and change to the repository
directory. On x64 Windows, run `rustup default stable-x86_64-pc-windows-msvc` to
select the stable MSVC toolchain. Then run `cargo build --release --locked` to build or
`cargo run --release --locked` to build and open the launcher. The executable is
`target\release\rs-shadLauncher4.exe`.
