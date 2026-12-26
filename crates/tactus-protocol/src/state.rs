//! Async control-plane application state (`AppState`) and discovered MIDI port metadata.

use serde::{Deserialize, Serialize};

use crate::TelemetrySnapshot;

/// Metadata for an ALSA MIDI port discovered on the async control plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MidiPortInfo {
    /// Stable backend port identifier (e.g. `"hw:1,0,0"` for RawMIDI, `"20:0"` for `snd_seq`).
    pub id: String,
    /// Human-readable hardware/card/client name (e.g. `"WIDI Uhost"`).
    pub card_name: String,
    /// Human-readable device/subdevice port name (e.g. `"WIDI Uhost MIDI 1"`).
    pub port_name: String,
    /// Whether the port supports MIDI input.
    pub can_read: bool,
    /// Whether the port supports MIDI output.
    pub can_write: bool,
}

/// Live status and active parameters for the optional ALSA audio CV clock/reset output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioSyncStatus {
    /// Whether audio CV sync is enabled in configuration.
    pub enabled: bool,
    /// Whether the ALSA PCM stream is currently open and streaming.
    pub active: bool,
    /// Configured ALSA card match rule.
    pub card_match: String,
    /// Currently attached ALSA card name/ID when `active == true`.
    pub attached_card: Option<String>,
    /// Active clock resolution in pulses per quarter note (`1`, `2`, `4`, or `24`).
    pub ppqn: u8,
    /// Active pulse width in milliseconds (`1..=20`).
    pub pulse_width_ms: u8,
    /// Active pulse polarity (`false` = unipolar `0..+FS`, `true` = bipolar `-FS..+FS`).
    pub bipolar: bool,
    /// Whether Reset pulses are also emitted on transport stop.
    pub reset_on_stop: bool,
    /// Signed CV latency compensation in milliseconds (`-50.0..=50.0`).
    pub offset_ms: f32,
    /// Pulse level relative to full scale in dB (`-40..=0`).
    pub level_db: i8,
    /// Non-fatal status/error detail when `enabled == true` and `active == false`.
    pub error: Option<String>,
    /// Playback sound cards present now, offered as CV output choices.
    pub cards: Vec<AudioCardInfo>,
}

/// A playback-capable ALSA sound card that can carry the CV output.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioCardInfo {
    /// ALSA card ID (e.g. `"Headphones"`, `"Device"`); the value to put in `card_match`.
    pub id: String,
    /// ALSA card name (e.g. `"USB PnP Sound Device"`).
    pub name: String,
}

impl Default for AudioSyncStatus {
    fn default() -> Self {
        Self {
            enabled: false,
            active: false,
            card_match: crate::config::AUDIO_CARD_AUTO.to_string(),
            attached_card: None,
            ppqn: 4,
            pulse_width_ms: 10,
            bipolar: false,
            reset_on_stop: false,
            offset_ms: 0.0,
            level_db: 0,
            error: None,
            cards: Vec::new(),
        }
    }
}

/// A Pro DJ Link device seen on the network.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CdjPlayerInfo {
    /// Device (player) number; `33` is the mixer.
    pub number: u8,
    /// Device name from its keep-alive or beat packets (e.g. `"CDJ-900NXS"`).
    pub name: String,
    /// IPv4 address, when a keep-alive has been seen.
    pub ip: Option<String>,
    /// Effective (pitched) tempo in BPM, when known.
    pub bpm: Option<f64>,
    /// Pitch adjustment in percent, when known.
    pub pitch_pct: Option<f64>,
    /// Last reported beat within the bar (`1..=4`), when known.
    pub beat_in_bar: Option<u8>,
    /// Whether the player is playing (from status, else from recent beats).
    pub playing: bool,
    /// Whether the player reports itself as tempo master (status packets only).
    pub master: bool,
    /// Whether the player reports itself on air (status packets only; needs a mixer).
    pub on_air: bool,
    /// Whether status packets are being received from this device.
    pub has_status: bool,
}

/// Live state of the Pro DJ Link (CDJ) clock source.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct CdjStatus {
    /// Whether Pro DJ Link listening is enabled in configuration.
    pub enabled: bool,
    /// Whether the UDP sockets are bound and receiving.
    pub listening: bool,
    /// Configured network interface.
    pub interface: String,
    /// IPv4 address of the interface, when available.
    pub interface_ip: Option<String>,
    /// Whether `tactus` is currently announcing itself as a virtual CDJ.
    pub virtual_cdj_active: bool,
    /// Configured virtual CDJ device number.
    pub device_number: u8,
    /// Configured follow rule: `0` = tempo master, `1..=6` = player number.
    pub follow_player: u8,
    /// Player currently being followed, if any.
    pub followed: Option<u8>,
    /// Devices seen on the network, sorted by number.
    pub players: Vec<CdjPlayerInfo>,
    /// Non-fatal status or error detail.
    pub error: Option<String>,
}

/// Complete application state maintained on the `tokio` async control plane (`watch::Sender<AppState>`).
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct AppState {
    /// Latest RT engine telemetry snapshot.
    pub telemetry: TelemetrySnapshot,
    /// Available ALSA MIDI ports enumerated outside the RT hot path.
    pub available_midi_ports: Vec<MidiPortInfo>,
    /// Currently selected MIDI input port identifier (when attached).
    pub selected_midi_input: Option<String>,
    /// Currently attached MIDI output port identifiers.
    #[serde(default)]
    pub selected_midi_outputs: Vec<String>,
    /// Configured MIDI input match rule persisted in `config.toml` (e.g. `"WIDI"` or port name).
    #[serde(default)]
    pub midi_input_match: String,
    /// Configured MIDI output match rules persisted in `config.toml` (e.g. `["WIDI", "OP-XY"]`).
    #[serde(default)]
    pub midi_output_matches: Vec<String>,
    /// Live status and settings of the optional ALSA audio CV clock/reset output.
    #[serde(default)]
    pub audio_sync: AudioSyncStatus,
    /// Live state of the Pro DJ Link (CDJ) clock source.
    #[serde(default)]
    pub cdj: CdjStatus,
    /// Seconds of inactivity before the local display dims (`0` = never).
    #[serde(default)]
    pub display_dim_after_s: u32,
}
