<p align="center">
  <img src="docs/images/banner.png" alt="tac•tus — MIDI Clock Hardware Bridge for Ableton Link" width="100%">
</p>

**tac•tus** is a standalone hardware sync box that connects **Ableton Link** apps (on iPad, iPhone, Mac, or PC) with **USB-MIDI and BLE-MIDI hardware** (synthesizers, drum machines, sequencers, or USB BLE-MIDI adapters like the CME WIDI Uhost) over its own built-in WiFi Access Point — no computer or external router required.

- **Bidirectional Sync:** Run **Link → MIDI** (Ableton Link sets the tempo and drives your MIDI hardware) or **MIDI → Link** (a hardware drum machine or sequencer drives Ableton Link smoothly without tempo jitter).
- **Up to 8 MIDI Outputs + Hotplug:** Plug in USB-MIDI hubs or multiple instruments anytime; tac•tus remembers your selected ports, attaches them automatically, and can relay incoming MIDI clock (`MIDI Clock Thru`) with built-in loop protection.
- **Optional Eurorack CV / Audio Sync:** Output sample-accurate stereo Clock (`1`, `2`, `4`, or `24` PPQN on Left) and Reset (`2 ms` pre-clock pulse on Right) over ALSA stereo audio—verified on the **Arduino UNO Media Carrier** (`A2` Headphone Out) with **Instruo Tàgh** and **Moog Labyrinth**.
- **Built-In WiFi Access Point:** Broadcasts the `Tactus` network (5 GHz channel `36` with automatic 2.4 GHz channel `11` fallback) without a captive portal, so your phone or iPad keeps using cellular data. Ethernet is also supported.
- **Mobile Web App:** Control tempo, direction, latency offset, and MIDI routing from any browser at `http://tactus.local`, or save it to your iOS/Android Home Screen as a fullscreen app.
- **At-a-Glance Hardware Feedback:** On the Arduino UNO Q, the onboard RGB `LED1` and optional 8×13 LED matrix + `LED3` show connection, sync direction, lock state, and beat/downbeat pulses.

```mermaid
flowchart LR
  Link["Ableton Link Apps (iPad / Mac / PC)"] <-->|"WiFi AP or Ethernet"| Tactus["tac•tus Box (UNO Q)"]
  Phone["Phone / Tablet Browser (http://tactus.local)"] -.->|"Web UI & Live Telemetry"| Tactus
  Tactus <-->|"USB-MIDI / BLE-MIDI (Up to 8 Outputs, 1 Input)"| Gear["Hardware Synths & Drum Machines"]
```

---

## Quick Start (Arduino UNO Q)

### What You Need

- **Arduino UNO Q** (stock factory Debian works out of the box — Arduino App Lab is not required)
- **USB-C cable** to connect the UNO Q to your computer for initial setup
- **Class-compliant USB-MIDI or BLE-MIDI device** (e.g., CME WIDI Uhost, USB-MIDI interface, or USB-MIDI synth) and a powered USB-C host hub if connecting multiple devices
- **`adb`** on your computer for USB-C setup (or `ssh` if the board is already on Ethernet):
  - **macOS:** `brew install android-platform-tools`
  - **Debian / Ubuntu:** `sudo apt-get install -y adb`
  - **Windows:** `winget install Google.PlatformTools`

### Step 1: Install tac•tus (Offline Turnkey Installer)

Download `tactus-<version>-unoq-arm64.tar.gz` (macOS/Linux) or `tactus-<version>-unoq-arm64.zip` (Windows) from [GitHub Releases](https://github.com/manchoz/tactus/releases), extract it, connect your UNO Q via USB-C, and run the guided installer from the extracted folder:

```bash
# macOS / Linux
./install.sh
```

```powershell
# Windows (PowerShell)
.\install.ps1
```

The installer detects your board over USB-C (or prompts for SSH), sets up your board password and SSH key on fresh boards, lets you customize the WiFi passphrase (default: `tactus-link`) and country code, installs `tactusd` + the MCU LED matrix firmware + the 5 GHz WiFi AP kernel (with automatic boot fallback), and offers to reboot.

See [system/release/INSTALL.md](system/release/INSTALL.md) for unattended/advanced flags (`--yes`, `--psk`, `--country`, `--skip-kernel`, `--skip-mcu`, `--rollback-ap`).

### Step 2: Connect MIDI Gear & Join the `Tactus` Network

1. Plug your USB-MIDI interface, synth, or BLE-MIDI host adapter into the UNO Q USB host port (tac•tus detects class-compliant MIDI devices automatically).
2. On your phone, tablet, or computer, join the **`Tactus`** WiFi network using your passphrase (default: **`tactus-link`**).
   - *Tip:* The `Tactus` network does not intercept internet traffic, so iOS and Android keep cellular data active while connected. You can also connect via Ethernet on your local network.

### Step 3: Open the Web Interface

Open **`http://tactus.local`** (or **`http://10.42.0.1`**) in your browser.

- **iOS Home Screen App:** In Safari, tap **Share → Add to Home Screen** to launch tac•tus as a fullscreen app with automatic reconnect when you wake your phone.

### Raspberry Pi & Debian Linux SBCs

Beyond the Arduino UNO Q turnkey bundle, tac•tus runs on **Raspberry Pi** boards and generic **Debian 12/13 Linux SBCs** (`arm64`, `armhf`, `amd64`) with `NetworkManager`, `systemd`, and class-compliant USB-MIDI:

| Board / Platform | Arch | WiFi AP Band | Status & Notes |
|---|---|---|---|
| **Arduino UNO Q** | `arm64` | 5 GHz ch `36` (custom kernel) / 2.4 GHz stock | **Hardware-verified** — turnkey offline bundle, RGB `LED1`, STM32 matrix |
| **Raspberry Pi 3 Model B** | `arm64` / `armhf` | 2.4 GHz ch `11` | **Hardware-verified** (`arm64` Debian 13 `trixie`) |
| **Raspberry Pi 3B+ / 3A+ / 4 / 5** | `arm64` / `armhf` | **5 GHz ch `36`** (stock RPi OS) | **Compatible** — auto-selects 5 GHz AP when country code is set |
| **Raspberry Pi Zero 2 W / Zero W** | `arm64` (2 W) / `armhf` | 2.4 GHz ch `11` | **Compatible** — micro-USB OTG adapter for MIDI; reboots into AP mode |
| **Generic Debian 12/13 SBCs** | `arm64` / `armhf` / `amd64` | 5 GHz / 2.4 GHz (or LAN-only) | **Compatible** — Ethernet-only boards auto-stage in LAN mode |

1. Flash **Raspberry Pi OS Lite** (or Debian 12/13) with SSH enabled, using a normal admin username such as **`pi`** (do **not** name the login user `tactus`, which is reserved for the system daemon).
2. Provision from your development machine (`cargo-zigbuild` required):

```bash
# Auto-detects remote architecture (arm64, armhf, amd64) and configures Tactus AP (or LAN-only if no wlan0):
./system/scripts/provision-sbc.sh --ssh pi@<board-hostname>.local --hostname tactus-pi-3b --nopasswd-sudo
```

On WiFi-only boards (such as Pi Zero W / Zero 2 W / 3A+), the script stages everything, installs `tactusd`, and prompts for a clean reboot to switch `wlan0` into `Tactus` AP mode. Pass `--stage-only` to keep the board on your existing WiFi/LAN instead. On a board with an attached touchscreen (for example the Raspberry Pi 5" DSI display), add `--native-display` to also build and install the native [local display UI](#local-display-ui-display-board-touchscreen-only) (recommended; needs `python3` on your computer and downloads its link libraries from Debian on first use), or `--with-display` for the heavier Chromium kiosk. Once joined to the `Tactus` WiFi, open `http://<hostname>.local` (or `http://10.42.0.1` immediately). See [DEVELOPMENT.md](DEVELOPMENT.md) for details.

---

## Using the Web Interface

<table>
  <tr>
    <td align="center"><img src="docs/images/ui-link-to-midi.png" alt="tac•tus Web UI in Link to MIDI mode" width="260"></td>
    <td align="center"><img src="docs/images/ui-midi-to-link.png" alt="tac•tus Web UI in MIDI to Link mode with live estimator diagnostics" width="260"></td>
    <td align="center"><img src="docs/images/ui-midi-ports.png" alt="tac•tus Web UI Sync Parameters and multi-output MIDI Ports" width="260"></td>
  </tr>
  <tr>
    <td align="center"><sub><strong>Link &rarr; MIDI</strong><br>Tempo nudge, beat strip &amp; transport</sub></td>
    <td align="center"><sub><strong>MIDI &rarr; Link</strong><br>Lock state, diagnostics &amp; Clock Thru</sub></td>
    <td align="center"><sub><strong>Parameters &amp; MIDI Ports</strong><br>Latency offset, fan-out &amp; loop guard</sub></td>
  </tr>
</table>

### Top Status Bar

- **Connection Pill:** Shows `LIVE` when connected to the box, `RECONNECTING` while recovering, or `OFFLINE` if unreachable.
- **Link Counter (`N LINK`):** Shows how many Ableton Link apps are currently active on the network.

### Tempo, Beat Strip & Transport

- **Status Badges:** Shows `PLAYING` or `STOPPED`, plus the sync state:
  - In **Link → MIDI:** `LINK CLOCK`
  - In **MIDI → Link:** `UNLOCKED` (waiting for incoming MIDI clock), `ACQUIRING` (measuring incoming tempo), or `LOCKED` (tracking hardware tempo and phase)
- **BPM & Nudge:**
  - In **Link → MIDI:** Tap the BPM readout to type an exact tempo (`20.0–300.0`, `0.1` BPM steps), or use **`-1`**, **`-0.5`**, **`+0.5`**, and **`+1`** to nudge tempo live.
  - In **MIDI → Link:** The BPM readout follows your hardware clock and displays live tracking diagnostics underneath (**`MIDI 10s`** long window average, **`Fast 1.5s`** step-change tracker, and **`Phase Err`** in milliseconds).
- **Beat Strip & Phase Bar:** Displays beats `1..N` (matching your Bar Quantum, highlighting beat `1` as the downbeat) alongside a smooth real-time progress bar.
- **`Play` / `Stop`:** Starts or stops the Ableton Link transport (and sends MIDI Start/Stop when `Start / Stop Sync` is enabled).
- **`Resync Downbeat`:** Quantizes a clean restart/alignment on the next bar downbeat.

### Sync Direction

- **`Link → MIDI`:** Ableton Link apps set the tempo and transport; tac•tus generates steady 24 PPQN MIDI Clock (`0xF8`) for your hardware.
- **`MIDI → Link`:** Incoming MIDI Clock from your selected `MIDI Input` drives Ableton Link. tac•tus smooths hardware jitter over a dual-window tracker, detects deliberate tempo changes automatically, nudges phase gently (`≤ 1 ms` per beat), and returns to `UNLOCKED` if clock stops for `500 ms`.

- **`CDJ → Link` (prototype):** Pioneer DJ CDJs on a Pro DJ Link network drive Ableton Link, and tac•tus generates MIDI Clock and CV from Link as in `Link → MIDI`. Connect the board's Ethernet port to the CDJs' switch (players without a DHCP server use `169.254.x.x` addresses; provisioning makes the board's wired port try DHCP first and fall back to a `169.254.x.x` address the same way, which needs NetworkManager 1.52+ as on Debian 13 / Raspberry Pi OS `trixie`). By default tac•tus follows the **tempo master** (choose a fixed deck under **`Follow Deck`**), takes its tempo directly from the deck's beat packets, aligns the bar downbeat, snaps on hot cues, loops or a new master, and starts/stops transport with the deck. While in this mode tac•tus announces itself on the network as a passive virtual CDJ (device `7`, configurable under `[cdj]`) so the decks send it their play/master status; it never changes anything on the players. Tracks must be analysed in rekordbox, since decks only send beats for tracks with a beat grid.

### Sync Parameters

- **`Start / Stop Sync`:** When on, MIDI Start (`0xFA`) and Stop (`0xFC`) follow transport state. Turn off to send/track continuous `0xF8` MIDI Clock only.
- **`MIDI Clock Thru`** *(shown in `MIDI → Link`)*: Relays incoming MIDI clock and transport directly to your selected MIDI outputs so secondary hardware stays tight with your master clock. tac•tus automatically blocks feedback loops back to the active input port.
- **`Round BPM to Integer`** *(shown in `MIDI → Link`)*: Snaps the tempo committed to Ableton Link to the nearest whole BPM (for example `120.0`) while keeping the unrounded measurement visible in diagnostics.
- **`MIDI Latency Offset`:** Shifts MIDI timing between **`-50.0 ms`** and **`+50.0 ms`** (`0.5 ms` steps, plus a **`0 ms`** reset button) to compensate for audio interface or synth latency in either direction.
- **`Bar Quantum`:** Choose **`3`**, **`4`**, **`6`**, or **`8`** beats per bar for downbeat alignment and visual beat strips.

### MIDI Ports

- **`MIDI Input`:** Select the single hardware port tac•tus listens to in `MIDI → Link` mode.
- **`MIDI Outputs`:** Toggle up to **8** simultaneous MIDI output ports. Each row shows a live status tag (`Active`, `Relay`, `Idle`, `IN · loop blocked`, `Attaching`, `Max 8`, or `Waiting` when unplugged).
- **Hotplug & Remembered Rules:** Unplugged devices stay remembered so they re-attach automatically when reconnected, or you can click **`Remove`** to forget an unplugged port.

### CV / Audio Sync (Eurorack / Modular)

- **Enable & Status:** Toggle **`CV / Audio Sync`** on to stream continuous `48 kHz` stereo CV pulses over ALSA (default card match `auto`: the Arduino UNO Media Carrier headphone output `ArduinoImolaHPH`, else the Raspberry Pi 3.5 mm jack `Headphones`; pick a USB sound card under **Output Device** on the local display's `CV` tab, or set `card_match` in `config.toml`). Works in both `Link → MIDI` and `MIDI → Link` modes.
- **Cable & Channel Mapping (`A2` Headphone Out):** Use a standard **3.5 mm TRS-to-dual-TS splitter** into **Eurorack inputs only** (**Left / Tip** = Clock, **Right / Ring** = Reset). Do not use `A3` (differential Ear Out) with mono TS cables.
- **Controls:** Choose **Clock PPQN** (`1`, `2`, `4`, or `24`), **Pulse Polarity** (`Unipolar 0/+1.8 V` or `Bipolar ±1.8 V`), **`Reset on Stop`**, **`CV Latency Offset`** (`-50.0` to `+50.0 ms`), and, on the local display, **`Output Level`** (`0`, `-6`, `-12`, `-20 dB`; keep `0 dB` for clock inputs and lower it before listening on headphones). On `Start`, a `2 ms` Reset pulse fires `3 ms` before `Clock #0` so modular sequencers finish resetting cleanly before the first beat.
- **Voltage Note:** The UNO Q `PM4125` headphone stage outputs **~+1.8 V peak (~3.6 Vpp)**—enough cable-only for low-threshold modules (e.g., Instruo Tàgh, Korg Volca, Pocket Operators); higher-threshold inputs (e.g., Moog Labyrinth ≥2.5 V) require a rack gain/attenuverter utility. See [docs/cv-audio-sync-feasibility.md](docs/cv-audio-sync-feasibility.md) for bench measurements.

### Local Display UI (`/display`, Board Touchscreen Only)

- **What it is:** A landscape touchscreen interface (designed for `800×480` panels such as the Raspberry Pi 5" DSI display) served at **`http://localhost/display`** to a browser running on the tac•tus board itself, for example a kiosk browser. Phones, tablets, and computers are redirected to the regular mobile Web UI.
- **Setup:** Provision with **`--with-display`** (`provision-sbc.sh` or `provision-debian.sh`). This installs `cage` and `chromium`, creates an unprivileged `kiosk` user, and enables `tactus-kiosk.service`, which opens the display UI full screen at boot with the mouse pointer hidden. On a Raspberry Pi 3 the first page load can take a few minutes after power-on, longer with a slow SD card or an under-powered supply.
- **Native UI (lighter, recommended on a Raspberry Pi 3):** Provision with **`--native-display`** (`provision-sbc.sh`, which cross-compiles it with `system/scripts/build-display.sh`) or **`--display-binary PATH`** (`provision-sbc.sh` or `provision-debian.sh`) instead, using a `tactus-display` binary built from `crates/tactus-display` (see its `README.md`). It draws the same five tabs straight to the framebuffer without a browser: on a Raspberry Pi 3 it uses about 6% of one core and 13 MB of RAM (Chromium: about 86% and 400 MB) and is up within a second of tactusd. It enables `tactus-display.service` and disables `tactus-kiosk.service` if present.
- **Tabs:** **`Play`** (large BPM, nudge or MIDI diagnostics, beat strip, `Play`/`Stop`, `Resync Downbeat`), **`Sync`** (direction, quantum, MIDI latency offset, Start/Stop Sync, Clock Thru, Round BPM), **`MIDI`** (input and output ports), **`CV`** (CV / Audio Sync), and **`System`**.
- **Top bar health:** **`AP n`** shows how many devices are connected to the `Tactus` WiFi access point (green with clients, grey with none, red **`AP OFF`** when the access point is down). Next to it, CPU load and SoC temperature, turning amber at `90%` CPU or `70 °C` and red at `80 °C`. A red **`LOW POWER`** badge appears while a Raspberry Pi reports under-voltage — use a stronger power supply or a shorter, thicker cable.
- **`System` → `Brightness`:** Shown when the board has a backlight-controllable display (`/sys/class/backlight`). The slider stops at `10%` so the screen can never be dimmed to black; `systemd-backlight` restores the last level on boot.
- **`System` → `Dim After`:** Dims the screen to its minimum after `15 s` to `10 min` without a touch (`Off` by default). The next touch brings the brightness back; that touch only wakes the screen and never presses the button underneath. The setting is saved in `config.toml` (`[display] dim_after_s`, any value up to `3600` seconds).
- **`System` → `Reboot` / `Shut Down`:** Tap once to arm (the button changes to **`Tap to Reboot`** / **`Tap to Shut Down`** for `4 s`), then tap again to confirm. Requires polkit on the board (installed by default on Raspberry Pi OS); provisioning adds a rule allowing only these two actions for the `tactus` daemon account.

### Typical Setups

1. **Hardware Synths Following Ableton Live / iPad (`Link → MIDI`):**
   - Set Sync Direction to **`Link → MIDI`**.
   - Enable the synths or interfaces you want to clock under **`MIDI Outputs`**.
   - Open your Ableton Link app on the `Tactus` WiFi network — its tempo and Play/Stop state now drive your hardware. Adjust **`MIDI Latency Offset`** if your audio path feels slightly early or late.
2. **Ableton Live / iPad + Secondary Gear Following a Hardware Drum Machine (`MIDI → Link`):**
   - Set Sync Direction to **`MIDI → Link`**.
   - Choose your drum machine under **`MIDI Input`**.
   - Enable **`MIDI Clock Thru`** and select any additional synths under **`MIDI Outputs`** (even if your drum machine appears as both input and output, tac•tus blocks the loopback automatically).
   - Press Play on your drum machine — once the badge reads **`LOCKED`**, your Link apps and secondary synths lock to the groove.

---

## Hardware Status Indicators (Arduino UNO Q)

### Onboard `LED1` (System & Sync Status)

| `LED1` Pattern | Meaning |
| :--- | :--- |
| **Blinking Blue** | Booting or waiting for the `Tactus` WiFi Access Point |
| **Solid Blue** | WiFi AP ready, idle (no Link peers and no MIDI ports attached) |
| **Solid Yellow** | MIDI device(s) attached, no Ableton Link peers connected |
| **Solid Green** | Ableton Link peer(s) connected, no MIDI device attached |
| **Solid Cyan** | Both Ableton Link peer(s) and MIDI device(s) active |
| **Fast Blinking Red** | System fault detected on the board |

### Optional 8×13 LED Matrix & `LED3` (MCU Companion)

Installed automatically by the turnkey installer (unless `--skip-mcu` is passed). See [mcu/tactus-zephyr/README.md](mcu/tactus-zephyr/README.md) for the full pixel coordinate legend.

| Indicator | Meaning |
| :--- | :--- |
| **Standby (breathing 3-pixel bar + blue `LED3`)** | Waiting for `tactusd` connection |
| **Center Arrow (`->` / `<-`)** | Sync direction (`->` for `Link → MIDI`, `<-` for `MIDI → Link`) |
| **Bottom Strip (Left / Right)** | Left side = Lock / Ready state; Right side = Play / Stop state |
| **Full Border Flash + Warm Gold/White `LED3`** | Beat `1` bar downbeat (`180 ms` decay) |
| **4-Corner Pulse + Cyan/Emerald/Amber `LED3`** | Beats `2..N` (`120 ms` pulse) |

---

## Troubleshooting

- **WiFi AP stays on 2.4 GHz after installing:** Reboot the UNO Q so the custom 5 GHz kernel (`7.2.11-arduino1-tactus+`) takes effect. If the custom kernel ever fails to boot twice, `systemd-boot` automatically rolls back to the stock kernel and 2.4 GHz channel `11` fallback.
- **USB-MIDI device is not detected:** Confirm the device is class-compliant USB-MIDI and connected to the UNO Q USB host port (use a powered USB-C hub if the device draws significant bus power).
- **Cannot reach `http://tactus.local`:** Make sure your device is joined to the `Tactus` WiFi network (or same Ethernet LAN), or open **`http://10.42.0.1`** directly.
- **Restore normal WiFi client mode (`wlan0`):** Run `./install.sh --rollback-ap` (macOS/Linux) or `.\install.ps1 -RollbackAp` (Windows) from the release package folder.
- **Fast blinking red `LED1`:** Power-cycle the board; if it persists, inspect service logs over SSH as described in [DEVELOPMENT.md](DEVELOPMENT.md).
- **CV / Audio Sync not triggering modules:** Confirm the 3.5 mm TRS-to-dual-TS cable is plugged into **`A2`** (Headphone Out, not `A3`), use a rack gain utility for `≥2.5 V` Eurorack inputs (for example Moog Labyrinth), and on UNO Q verify `remoteproc_audio_fixup.service` is active if `ArduinoImolaHPH` is not detected.
- **Settings persistence:** All Web UI changes (direction, offsets, quantum, MIDI port rules, CV / Audio Sync) are saved automatically to `/var/lib/tactus/config.toml` across reboots (schema in [SPEC.md §5](SPEC.md#L75-L113)).

---

## For Developers & Documentation

- [DEVELOPMENT.md](DEVELOPMENT.md) — Architecture, workspace layout, Rust/ARM64 build & test setup, Yocto `abl_link` overrides, from-source UNO Q provisioning, and Bonjour/SSH diagnostics
- [SPEC.md](SPEC.md) — Bidirectional sync algorithm, network, Web UI, and `config.toml` specifications
- [ARCHITECTURE.md](ARCHITECTURE.md) — Threading model, RT/async protocol contract, and boot sequence
- [MILESTONES.md](MILESTONES.md) — Phased execution and verification plan
- [docs/cv-audio-sync-feasibility.md](docs/cv-audio-sync-feasibility.md) — UNO Media Carrier (`ASX00083`) Eurorack CV Clock & Reset feasibility study and ZeroScope bench measurements
- [AGENTS.md](AGENTS.md) — Non-negotiable architectural invariants and verification gates
- `arduino-router` crate — [GitHub (`manchoz/arduino-router-rs`)](https://github.com/manchoz/arduino-router-rs) · [crates.io](https://crates.io/crates/arduino-router) · [docs.rs](https://docs.rs/arduino-router)

## License

tac•tus original source code is licensed under the **Mozilla Public License 2.0 (`MPL-2.0`)** without Exhibit B incompatibility — see [LICENSE](LICENSE) and [Cargo.toml](Cargo.toml).

tac•tus links against official [`Ableton/link`](vendor/ableton-link/LICENSE.md), which is licensed under **`GPL-2.0-or-later`** (with a commercial licensing option from Ableton AG). Under MPL-2.0 §3.3 (*Larger Work*), compiled `tactusd` binaries and appliance images incorporating open-source `Ableton/link` are distributed under **`GPL-2.0-or-later`**, while tac•tus's own source files remain available under `MPL-2.0`.

## Trademarks & Disclaimer

**tac•tus** is an independent open-source project and is not affiliated, associated, authorized, endorsed by, or in any way officially connected with **Ableton AG** (<https://www.ableton.com>) or any of its subsidiaries or affiliates.

**tac•tus** is likewise not affiliated with **AlphaTheta Corporation** or **Pioneer DJ**. Its Pro DJ Link support is an independent implementation based on the publicly documented protocol analysis by Deep Symmetry ("DJ Link Ecosystem Analysis", <https://djl-analysis.deepsymmetry.org/>).

**Ableton®** and **Link™** (*Ableton Link*) are trademarks of Ableton AG. **Pioneer DJ**, **CDJ**, **rekordbox** and **PRO DJ LINK** are trademarks of AlphaTheta Corporation. All other product names, logos, and brands mentioned in this repository—including **Arduino®**, **Raspberry Pi®**, **MIDI®**, **Apple®**, **iPad®**, **iPhone®**, **iOS**, **macOS®**, **Safari®**, **Bonjour®**, **Android™**, and **CME WIDI**—are the property of their respective owners and are used solely to identify technical compatibility.
