# SPEC.md — tac•tus Technical Specification

## 1. Scope & Roadmap Phases
- **v1 (PoC — Current Target):** Stock Debian 12/13 on a Linux SBC (primary reference board: Arduino UNO Q; hardware-verified on Raspberry Pi 3 Model B `arm64`; compatible with Raspberry Pi Zero W / Zero 2 W / 3B+ / 3A+ / 4 / 5 and generic `arm64`/`armhf`/`amd64` Debian SBCs), class-compliant USB-MIDI / BLE-MIDI (e.g., CME WIDI Uhost) over USB Host, dedicated WiFi AP, Rust `tactusd` bidirectional sync engine, mobile-first Web UI ("Add to Home Screen" on iOS/Android), optional MCU LED matrix heartbeat via `arduino-router`.
- **v2 (Field Hardware):** Qwiic OLED + rotary encoder + physical Direction/Resync switches on STM32U585 (Zephyr), optional hardware UART MIDI TRS/DIN, `overlayfs` rootfs protection.
- **v3 (Production Appliance):** Custom Yocto QLI image (`meta-tactus`), `read-only-rootfs`, dedicated `/data` partition, fast boot.

## 2. Sync Engine Specification (`tactus-sync-core`)

### 2.1 Operating Modes & Transitions (User-Selectable)
- `LinkToMidi`: Ableton Link timeline drives MIDI Clock output.
- `MidiToLink`: Incoming MIDI Clock drives Ableton Link tempo and phase.
- `CdjToLink` (prototype): Pro DJ Link CDJ beats drive Ableton Link tempo and phase (see §2.4); Link then drives MIDI Clock exactly as in `LinkToMidi`.
- **Direction Switch:** Switching direction MUST immediately reset estimator state (`Unlocked`). When leaving `LinkToMidi` while playing and `start_stop_sync = true`, emit MIDI `Stop (0xFC)` cleanly so downstream sequencers do not hang.
- **Clock Domain:** Official `abl_link` reads `CLOCK_MONOTONIC_RAW` on Linux (`abl_link_clock_micros()`), whereas `timerfd_settime(TFD_TIMER_ABSTIME)` uses NTP-slewed `CLOCK_MONOTONIC`. `tactusd` runs `SyncEngine` in `CLOCK_MONOTONIC_RAW` nanoseconds and explicitly bridges deadlines to `CLOCK_MONOTONIC` via `ClockBridge` (`100 ms` bracketed refresh) so slewed drift never accumulates.

### 2.2 Mode A: `LinkToMidi`
- Query Ableton Link session state (`beat`, `phase`, `tempo`, `is_playing`) at each tick deadline.
- Generate 24 PPQN (`0xF8`) ticks scheduled with absolute timestamps (`TIMER_ABSTIME`) so isolated wake-up jitter never accumulates drift.
- **Transport (when `start_stop_sync = true`):**
  - Emit MIDI `Start (0xFA)` quantized to the next Link quantum boundary (default `quantum = 4.0` beats) when Link transitions to playing (including via Web UI `SetLinkPlaying`), when `start_stop_sync` is enabled mid-playback while Link is playing, or on manual `ResyncDownbeat`.
  - Emit MIDI `Stop (0xFC)` immediately when Link stops or when `start_stop_sync` is disabled while playing.
  - When `start_stop_sync = false`, emit continuous `0xF8` clock ticks without `0xFA`/`0xFC`.
- **Latency Offset:** Apply configurable signed offset (`-50.0 ms` to `+50.0 ms`, step `0.5 ms`) to shift the emitted MIDI clock grid relative to Link peers.

### 2.3 Mode B: `MidiToLink` (Dual-Window Estimator + Phase Lock)
Designed for setups where MIDI tempo changes rarely and rock-solid Link BPM stability is prioritized over instant tracking.

1. **Timestamp Capture:**
   - Record each incoming `0xF8` with a monotonic timestamp (`CLOCK_MONOTONIC_RAW` captured immediately on ALSA RawMIDI `/dev/snd/midiC*D*` read in the `SCHED_FIFO` thread; `snd_seq` remains optional for future Yocto `meta-tactus`) and a monotonically increasing `tick_index`.
2. **Acquisition Phase (`Unlocked` → `Acquiring` → `Locked`):**
   - On first `0xF8`, enter `Acquiring` without modifying Ableton Link yet.
   - Once at least `fast_window_secs` (default `1.5 s`, minimum `24` ticks) of valid ticks are collected, commit the initial OLS BPM to Link and transition to `Locked`, then continue growing the long window up to `ols_window_secs` (default `10.0 s`, configurable up to `30.0 s`).
3. **Long Window (Frequency Lock — `ols_window_secs` up to `30.0 s`):**
   - Maintain a fixed-capacity ring buffer (`4096` samples, zero heap allocations; covers up to `340 BPM` over `30 s` or `999 BPM` over `10 s`) storing `(tick_index, timestamp_ns)` pairs within `ols_window_secs`.
   - Compute tempo via contiguous-slice **Ordinary Least Squares (OLS) linear regression** (`SampleRing::as_slices`) of `timestamp_ns` vs `tick_index`. Slope `m` (ns/tick) yields `BPM = 60_000_000_000.0 / (24.0 * m)`.
   - Once `Locked`, evaluate the long OLS window on every `6` ticks and all beat boundaries to minimize hot-path CPU overhead.
   - Apply a deadband (default `±0.05 BPM`): commit the new tempo to Ableton Link only when the OLS estimate differs from the current committed Link BPM by more than the deadband. Optionally snap committed BPM to the nearest integer when `round_bpm = true` (preserving unrounded diagnostics).
4. **Fast Window (Step-Change Detector — 1.5 s):**
   - Maintain a secondary short OLS window (default `1.5 s`, ~72 ticks at 120 BPM).
   - If `|fast_bpm - committed_bpm| > step_change_bpm` (default `1.5 BPM`) consistently for `step_change_beats` consecutive beats (default `3` beats), declare an intentional tempo change: flush the long buffer, immediately commit `fast_bpm` to Link, and resume long-window integration.
5. **Phase Lock & Transport:**
   - Apply symmetric `midi_offset_ms` (`±50.0 ms`) to incoming `Start (0xFA)` and beat-boundary denoised timestamps (negative offset compensates incoming MIDI/BLE-MIDI transport latency symmetrically with `LinkToMidi`).
   - On MIDI `Start (0xFA)`: reset `tick_index = 0`, align Link beat 0 at the offset-adjusted timestamp via `force_beat_at_time()`, and start Link transport via `set_is_playing()` (1 ms pre-downbeat margin so remote Link peers align immediately without a 1-bar preroll) if `start_stop_sync = true`.
   - On MIDI `Continue (0xFB)`: resume without resetting bar phase; start Link transport if `start_stop_sync = true`.
   - On MIDI `Stop (0xFC)`: stop Link transport if `start_stop_sync = true`; keep tempo tracking if `0xF8` ticks continue to arrive.
   - Every 24 ticks (quarter note), measure phase error between the MIDI beat timestamp and Link timeline phase.
   - If `|phase_error| > phase_deadband_ms` (default `4.0 ms`), apply a gentle bounded nudge (max `1.0 ms` correction per beat) rather than abrupt jumps, preventing audible pitch artifacts on Link loopers/DAWs.
   - On MIDI clock timeout (no `0xF8` for `> 500 ms`), transition to `Unlocked`, clear estimator buffers, and stop pushing updates to Link.
   - **RT Clock Thru (`clock_thru = true`):** Forward incoming `0xF8` (plus `0xFA`/`0xFB`/`0xFC` when `start_stop_sync = true`) directly to all other selected MIDI outputs, automatically skipping the active input port descriptor to prevent clock feedback loops. Disabling `clock_thru` while playing emits `Stop (0xFC)` cleanly to relayed outputs.

### 2.4 Mode C: `CdjToLink` (Pro DJ Link Follower, Prototype)
- **Network task (`tactusd/src/prolink/`, `tokio`, never `rt-sync`):** binds UDP `50000` (announcements/keep-alives), `50001` (broadcast beat packets) and `50002` (status packets). It tracks devices, selects the followed player and forwards its beats as internal `Copy` `RtCommand::CdjBeat { timestamp_ns, bpm, beat_in_bar }` / `RtCommand::CdjStopped` (timestamped on receipt in the engine clock; never produced by `RtCommand::try_from`, so clients cannot inject them).
- **Virtual CDJ:** only while in `CdjToLink` with `[cdj] virtual_cdj = true`, broadcasts a `0x36`-byte CDJ keep-alive every `1.5 s` (device number `[cdj] device_number`, default `7`) on `[cdj] interface`'s broadcast address so players unicast status packets. It never claims a deck number, sends status, or controls players; a channel-conflict packet or another device announcing the same number stops announcements.
- **Follow selection (`follow_player = 0`):** the tempo master while it plays; else keep the current player while it plays; else the lowest-numbered playing player. `follow_player = 1..=6` pins a player. Without status packets (passive), "playing" means a beat within `max(1.5 s, 3 beats)`. `CdjStopped` is emitted only when no followed player is playing any more.
- **Follower (`tactus-sync-core/src/cdj.rs`):** sets Link tempo to the beat packet's effective BPM (`BPM × pitch`); aligns the Link beat so `beat_in_bar` maps to the bar position (when `quantum` is a multiple of 4; otherwise to the nearest beat); hard-snaps (`force_beat_at_time`) on acquisition, `ResyncDownbeat`, a wrong bar position or errors `> 25 ms`, otherwise nudges by `50 %` of the error (deadband `1 ms`, max `5 ms` per beat); starts Link transport on the first beat and stops it on `CdjStopped` or `max(1.5 s, 3 beats)` without beats (when `start_stop_sync = true`).

## 3. MIDI I/O Specification
- Direct kernel ALSA RawMIDI (`/dev/snd/midiC*D*`) via UAPI ioctls on stock Debian (optional `snd_seq` in future Yocto `meta-tactus`).
- Select 1 MIDI input (`input_port_match`) and up to 8 simultaneous MIDI outputs (`output_port_matches`) matched by persistent card/port name substring or `hw:C,D,S` in `config.toml`.
- Automatically handle USB hotplug (`NETLINK_KOBJECT_UEVENT` + 5 s fallback rescan) and per-output fault isolation without restarting `tactusd`.

### 3.1 Optional Audio / CV Sync Output
- Direct kernel ALSA PCM & Control UAPI (`/dev/snd/pcmC*D0p`, `/dev/snd/controlC*`) via `libc` ioctls with zero `libasound` dependency, matched by ALSA card name (`card_match`). The default `"auto"` tries `ArduinoImolaHPH` (UNO Q) then `Headphones` (Raspberry Pi 3.5 mm jack); while no card matches, `audio_sync.error` reports it and `/display` shows a warning on the `CV` tab. `audio_sync.cards` lists the playback cards present (`{id, name}`, HDMI left out; refreshed on hotplug and every 5 s). `{"set_audio_sync_card": "<id>|auto"}` sets and persists `card_match`; the `rt-audio` worker closes the current card and re-opens the new one without a restart. An exact card ID match wins over substring matches.
- Dedicated `rt-audio` worker (`SCHED_FIFO` prio `70`, pinned off Core `3`), fed by a non-blocking `rtrb` SPSC event ring from `rt-sync` in both `LinkToMidi` and `MidiToLink` modes.
- Continuous `48 kHz` stereo `S16_LE` playback (`2` periods, `buf = 960` frames = `20 ms` on UNO Q) streaming idle level (`0` unipolar or `-32767` bipolar) when stopped so the codec PA never powers down or emits click transients; on `EPIPE` underrun, `rt-audio` calls `prepare()` and re-primes `1` idle period before resuming.
- **Channel mapping (3.5 mm TRS-to-dual-TS on UNO Media Carrier `A2` Headphone Out):**
  - **Left (Tip):** Configurable `1 | 2 | 4 | 24` PPQN Clock pulse (`1..=20 ms`, auto-clamped `< 45%` of period; gated by active MIDI transport state via `is_midi_transport_playing()` when `start_stop_sync = true` — suppressing `LinkToMidi` quantized pre-roll until downbeat `Start` and emitting `Stop` cleanly on transport drop, direction switch, or `500 ms` MIDI timeout — and free-running when `start_stop_sync = false`).
  - **Right (Ring):** `2 ms` Reset pulse fired `3 ms` before `Clock #0` on `Start` (`1 ms` low gap before the first clock rising edge, preserved via `min_clock_ns` clamping even under negative `offset_ms`), plus optional `2 ms` Reset pulse on `Stop` (`reset_on_stop = true`).
  - Signed latency offset (`-50.0..=50.0 ms`) aligned via `SNDRV_PCM_IOCTL_DELAY`.
  - Output level `level_db` (`-40..=0 dB`, default `0`) scales the pulse amplitude in software (`32767 × 10^(dB/20)`, bipolar idle `-amplitude`), computed on the control plane; keep `0 dB` for clock inputs.
- On `ArduinoImolaHPH`, `tactusd` explicitly programs the `PM4125-CDC` `A2` headphone mixer (`LOHIFI`, companders off, `ADC2` off, `HPHL/R Volume = 20`, equal `RX_RX0`/`RX_RX1 = 84 + unoq_gain_db`), yielding **~+1.8 V peak / ~3.6 Vpp** flat-topped pulses (cable-only for low-threshold inputs; rack gain utility for ≥2.5 V inputs; see `docs/cv-audio-sync-feasibility.md`).

## 4. Network & Mobile Web UI Specification
- **WiFi AP:** Dedicated local AP (`hostapd`) tuned for low-latency Ableton Link UDP multicast (`country_code=IT`, `multicast_to_unicast=1` when supported by driver — ignored by Raspberry Pi `brcmfmac`, `dtim_period=1`, `ap_isolate=0`), defaulting to 5 GHz non-DFS channel `36` (`5180 MHz`, `20 MHz` VHT) on radios whose kernel permits 5 GHz AP mode, with immediate 2.4 GHz channel `11` (`2462 MHz`, `20 MHz`, clear of BLE advertising channels `2402`/`2426`/`2480 MHz`) selection on 2.4 GHz-only radios or automatic fallback when 5 GHz channel `36` is `NO-IR` (for example on the stock UNO Q kernel).
- **DHCP/mDNS & Zeroconf Discovery:** Subnet `10.42.0.1/24`. `dnsmasq` MUST omit default router (`dhcp-option=3`) and DNS (`dhcp-option=6`) to prevent iOS/Android Captive Portal prompts and keep cellular data usable. Avahi announces `tactus.local` along with `_tactus._tcp` (port `80`, TXT keys `app`, `version`, `board`, `serial_number`, `path`, `ws`, `ap_ssid`, `ssh`) and `_http._tcp` (port `80`, `path=/`) on all active IP interfaces (`wlan0` AP and Ethernet), while stock `_arduino._tcp` (`arduino.service`) is disabled when trimmed.
- **Web UI:** Single embedded vanilla HTML/CSS/JS bundle served over HTTP on port `80`.
  - Meta tags for iOS fullscreen Home Screen app (`apple-mobile-web-app-capable`, `apple-mobile-web-app-status-bar-style`, SVG/PNG touch icon).
  - WebSocket `/ws` pushing telemetry snapshots at `10–15 Hz` (plus immediate push on state/downbeat change).
  - Automatic silent reconnect on `document.visibilitychange` and network resume, immediately hydrating UI from a full state snapshot.
  - Core controls: Direction toggle (`Link → MIDI` / `MIDI → Link`), Start/Stop Sync toggle, Play/Stop transport control (`Link → MIDI`), Round BPM toggle (`MIDI → Link`), BPM & Lock status readout, Link peer count, Downbeat indicator, Latency offset slider (`±50 ms`), MIDI input/output port selectors (up to `8` simultaneous outputs), CV / Audio Sync controls (enable, PPQN, polarity, reset on stop, CV latency offset), Resync button, and feature-detected Screen Wake Lock (`navigator.wakeLock` when available in secure contexts).
  - Local display UI (`/display`, `display.{html,css,js}`): landscape `800×480` tabbed touchscreen UI sharing `/ws`, served only to loopback peers (other clients get `303 See Other` → `/`). System controls (`GET /api/system`, `POST /api/system/brightness`, `POST /api/system/dim`, `POST /api/system/power`, `GET /api/system/stats`) are likewise loopback-only (remote clients get `{"local":false}` and `403`), and mutating endpoints require `Content-Type: application/json`. Brightness writes `/sys/class/backlight/*/brightness` (group `video`, clamped to `≥10%` of `max_brightness`). Auto-dim: after `[display] dim_after_s` idle seconds (set via `set_display_dim_after`, published as `display_dim_after_s`) `display.js` posts `{"dimmed":true}`, which saves the current level and drops to the minimum; the next touch posts `{"dimmed":false}` to restore it (full brightness if the saved level was the minimum) and is swallowed so it never presses a control; an explicit brightness write cancels the dim. `GET /api/system/stats` (polled every `2 s`) returns `cpu_pct` (busy share of `/proc/stat` since the previous request), `temp_c` (`thermal_zone0`), `undervoltage` (Raspberry Pi `rpi_volt` hwmon `in0_lcrit_alarm`), and `ap` (`{active, ssid, channel, clients}` from `iw dev wlan0 info` / `station dump`, cached `5 s`), each `null` when unavailable; `poweroff`/`reboot` run `systemctl --no-ask-password` via logind, authorized for the `tactus` account by `system/polkit/50-tactus-power.rules`.

## 5. Configuration Schema (`/var/lib/tactus/config.toml`)
```toml
[sync]
direction = "link_to_midi"        # "link_to_midi" | "midi_to_link" | "cdj_to_link"
start_stop_sync = true
clock_thru = true                 # Relay incoming MIDI clock/transport to other selected outputs in midi_to_link
quantum = 4.0
initial_bpm = 120.0               # Standalone Link tempo restored on boot when no peers are present
round_bpm = false                 # Snap committed MidiToLink BPM to nearest integer BPM
midi_offset_ms = 0.0
ols_window_secs = 10.0            # Max 30.0 s
fast_window_secs = 1.5
bpm_deadband = 0.05
step_change_bpm = 1.5
step_change_beats = 3
phase_deadband_ms = 4.0
max_phase_nudge_ms = 1.0

[midi]
input_port_match = "WIDI"         # Substring match on ALSA RawMIDI port name
output_port_matches = ["WIDI"]    # Up to 8 output port match rules (legacy output_port_match supported)

[audio_sync]
enabled = false                   # Continuous stereo ALSA PCM CV Clock (L) + Reset (R)
card_match = "auto"               # ALSA card ID/name match; "auto" = ArduinoImolaHPH, then Headphones (Pi)
ppqn = 4                          # 1 | 2 | 4 | 24
pulse_width_ms = 10               # 1..=20 ms (auto-clamped < 45% of clock period)
bipolar = false                   # false = 0..+FS, true = -FS..+FS
reset_on_stop = false             # Also emit 2 ms Reset pulse on Stop
offset_ms = 0.0                   # -50.0..=50.0 ms CV latency alignment
unoq_gain_db = 6                  # 0..=6 dB boost above 0 dB on UNO Q PM4125 (6 -> ~1.8 V flat-top)
level_db = 0                      # -40..=0 dB pulse level (lower for headphone listening)

[web]
listen_addr = "0.0.0.0:80"

[mcu_bridge]
enabled = false                   # true when Zephyr sketch is active
socket_path = "/var/run/arduino-router.sock"

[cdj]
enabled = true                    # Listen for Pro DJ Link on UDP 50000-50002
interface = "eth0"                # Interface on the CDJ network (keep-alive source/broadcast)
virtual_cdj = true                # Announce as a passive virtual CDJ while in cdj_to_link
device_number = 7                 # 1..=15; outside the decks' 1..4 by default
follow_player = 0                 # 0 = tempo master, 1..=6 = fixed player

[display]
dim_after_s = 0                   # Dim the local display after N idle seconds (0 = never, max 3600)
```
