# tactus-display

Native touchscreen UI for tac•tus boards with an attached display (for example the
Raspberry Pi 5" DSI display). It shows the same five tabs as the web `/display` page
(Play, Sync, MIDI, CV, System), drawn with [Slint](https://slint.dev)'s software
renderer straight to `/dev/fb0`, with touch input from libinput. No browser,
compositor or kiosk user is needed.

It is a separate process: it talks to `tactusd` only through the loopback `/ws`
WebSocket and the local-only `/api/system/*` endpoints, exactly like `/display`.
`tactusd` is unchanged, and a crash here never affects the `rt-sync` thread.

Measured on a Raspberry Pi 3B+ (CPU throttled to 600 MHz), Play tab at 25 fps:

| | Chromium kiosk | tactus-display |
|---|---|---|
| CPU | ~86% of one core | ~6–7% of one core |
| Memory | ~400 MB | ~13 MB |
| Start to connected | 1–5 minutes | < 1 s |

## Build

The crate has its own Cargo workspace (Slint's Linux backend only builds for Linux),
so the main workspace checks do not build it. It links against the board's
`libinput`, `libxkbcommon`, `libudev` and `fontconfig`.

Cross-compiling from macOS or Linux with `cargo-zigbuild` needs those libraries for
the target. `system/scripts/build-display.sh` does everything: on the first run it
downloads them (and their dependencies) from Debian into `target/display-sysroot/`
with `system/scripts/display-sysroot.py`, so no board is needed, then builds:

```bash
./system/scripts/build-display.sh                                          # arm64 (Pi 3/4/5, Zero 2 W)
./system/scripts/build-display.sh --target arm-unknown-linux-gnueabihf.2.36  # armhf
# -> target/display/<triple>/release/tactus-display
```

It needs `python3`, `cargo-zigbuild` and the Rust target (`rustup target add
aarch64-unknown-linux-gnu`). The build is equivalent to:

```bash
PKG_CONFIG_ALLOW_CROSS=1 PKG_CONFIG_PATH=$SYSROOT/pc PKG_CONFIG_LIBDIR=$SYSROOT/pc \
CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS="-L native=$SYSROOT/lib -C link-arg=-Wl,--allow-shlib-undefined" \
  cargo zigbuild --release --target aarch64-unknown-linux-gnu.2.36
```

`--allow-shlib-undefined` is needed because Debian 13's libraries use glibc 2.38+
symbols that the 2.36 baseline does not declare; they resolve on the board.

On the board itself (or in a Debian arm64 container) a plain `cargo build --release`
works after `apt install libinput-dev libxkbcommon-dev libudev-dev libfontconfig-dev`.

## Install

From your computer, `provision-sbc.sh --native-display` builds and installs it with
the rest of tac•tus (or pass `--display-binary FILE` to install a prebuilt one):

```bash
./system/scripts/provision-sbc.sh --ssh pi@<board>.local --native-display
```

On the board itself:

```bash
sudo ./system/scripts/provision-debian.sh --display-binary /path/to/tactus-display
```

This installs `/usr/local/bin/tactus-display` and `tactus-display.service`, and
disables the Chromium kiosk (`tactus-kiosk.service`) if it was set up. To go back:
`sudo systemctl disable --now tactus-display && sudo systemctl enable --now tactus-kiosk`.

## Run by hand

```bash
sudo systemctl stop tactus-display tactus-kiosk
sudo SLINT_BACKEND_LINUXFB=1 tactus-display            # default 127.0.0.1:80
sudo SLINT_BACKEND_LINUXFB=1 TACTUS_DISPLAY_TAB=2 tactus-display   # start on the MIDI tab
```

`SLINT_BACKEND_LINUXFB=1` matters: with DRM dumb buffers Slint redraws the whole
screen every frame (about 45% of a core on a Pi 3); through the framebuffer it
repaints only what changed.

## License

Source: MPL-2.0, like the rest of tac•tus. Slint is used under its GPL-3.0-only
option (its royalty-free license excludes embedded devices), so distributed
`tactus-display` binaries are GPL-3.0-only.
