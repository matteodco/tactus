//! Control-plane commands (`EngineCommand`) and their strictly `Copy` RT subset (`RtCommand`).

use serde::{Deserialize, Serialize};

/// Active synchronization direction between Ableton Link and MIDI Clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Direction {
    /// Ableton Link timeline drives outgoing 24 PPQN MIDI Clock.
    #[default]
    LinkToMidi,
    /// Incoming 24 PPQN MIDI Clock drives Ableton Link tempo and phase.
    MidiToLink,
    /// Pro DJ Link CDJ beats drive Ableton Link tempo and phase; Link then drives MIDI Clock.
    CdjToLink,
}

impl Direction {
    /// Whether outgoing MIDI Clock is generated from the Link timeline in this direction.
    #[must_use]
    pub const fn generates_midi_clock(self) -> bool {
        matches!(self, Self::LinkToMidi | Self::CdjToLink)
    }
}

/// Control-plane commands shared across WebSocket JSON and `arduino-router` RPC.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EngineCommand {
    /// Switch active sync direction.
    SetDirection(Direction),
    /// Enable or disable transport start/stop synchronization (`0xFA`/`0xFC`).
    SetStartStopSync(bool),
    /// Enable or disable direct RT MIDI Clock/transport relay (`MidiToLink` mode).
    SetClockThru(bool),
    /// Set signed MIDI Clock latency compensation in milliseconds (`-50.0..=50.0`).
    SetOffsetMs(f32),
    /// Set Ableton Link bar/phrase quantum in beats.
    SetQuantum(f64),
    /// Select ALSA MIDI input and output ports on the async control plane.
    SelectMidiPorts { input: String, outputs: Vec<String> },
    /// Quantize/re-align downbeat phase on the active session.
    ResyncDownbeat,
    /// Manually set Link tempo in BPM (used in `LinkToMidi` mode).
    SetLinkTempoManual(f64),
    /// Start or stop Link transport playback (used in `LinkToMidi` mode).
    SetLinkPlaying(bool),
    /// Enable or disable integer BPM rounding in `MidiToLink` mode.
    SetRoundBpm(bool),
    /// Enable or disable ALSA audio CV clock/reset output.
    SetAudioSyncEnabled(bool),
    /// Set audio CV clock PPQN (`1`, `2`, `4`, or `24`).
    SetAudioSyncPpqn(u8),
    /// Set audio CV pulse polarity (`false` = unipolar, `true` = bipolar).
    SetAudioSyncBipolar(bool),
    /// Enable or disable emitting a Reset pulse on transport stop.
    SetAudioSyncResetOnStop(bool),
    /// Set signed audio CV latency offset in milliseconds (`-50.0..=50.0`).
    SetAudioSyncOffsetMs(f32),
    /// Set audio CV pulse level relative to full scale in dB (`-40..=0`).
    SetAudioSyncLevelDb(i8),
    /// Select the CV output sound card: an ALSA card ID (as listed in
    /// `AudioSyncStatus::cards`) or `"auto"` for the board's on-board output.
    SetAudioSyncCard(String),
    /// Select which Pro DJ Link player to follow in `CdjToLink` (`0` = tempo master, `1..=6`).
    SetCdjFollowPlayer(u8),
    /// Dim the local display after this many idle seconds (`0` = never, max
    /// [`MAX_DISPLAY_DIM_AFTER_S`](crate::config::MAX_DISPLAY_DIM_AFTER_S)).
    SetDisplayDimAfter(u32),
}

/// Strictly `Copy`, zero-allocation command subset sent over `rtrb` to the `SCHED_FIFO` RT thread.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RtCommand {
    /// Switch active sync direction.
    SetDirection(Direction),
    /// Enable or disable transport start/stop synchronization.
    SetStartStopSync(bool),
    /// Enable or disable direct RT MIDI Clock/transport relay (`MidiToLink` mode).
    SetClockThru(bool),
    /// Set signed MIDI Clock latency compensation in milliseconds.
    SetOffsetMs(f32),
    /// Set Ableton Link quantum in beats.
    SetQuantum(f64),
    /// Quantize/re-align downbeat phase.
    ResyncDownbeat,
    /// Manually set Link tempo in BPM.
    SetLinkTempoManual(f64),
    /// Start or stop Link transport playback (`LinkToMidi` mode).
    SetLinkPlaying(bool),
    /// Enable or disable integer BPM rounding (`MidiToLink` mode).
    SetRoundBpm(bool),
    /// A beat from the followed Pro DJ Link player (`CdjToLink` mode). Internal only: produced
    /// by the `tactusd` Pro DJ Link task, never by [`RtCommand::try_from`].
    CdjBeat {
        /// Packet receive time in the engine clock domain (nanoseconds).
        timestamp_ns: i64,
        /// Effective (pitched) tempo of the followed player in BPM.
        bpm: f64,
        /// Position of this beat within the 4-beat bar (`1..=4`).
        beat_in_bar: u8,
    },
    /// The followed Pro DJ Link player stopped playing (`CdjToLink` mode). Internal only.
    CdjStopped {
        /// Detection time in the engine clock domain (nanoseconds).
        timestamp_ns: i64,
    },
}

impl TryFrom<&EngineCommand> for RtCommand {
    type Error = ();

    fn try_from(cmd: &EngineCommand) -> Result<Self, Self::Error> {
        match *cmd {
            EngineCommand::SetDirection(dir) => Ok(Self::SetDirection(dir)),
            EngineCommand::SetStartStopSync(enabled) => Ok(Self::SetStartStopSync(enabled)),
            EngineCommand::SetClockThru(enabled) => Ok(Self::SetClockThru(enabled)),
            EngineCommand::SetOffsetMs(offset_ms) => Ok(Self::SetOffsetMs(offset_ms)),
            EngineCommand::SetQuantum(quantum) => Ok(Self::SetQuantum(quantum)),
            // Async-only command owning heap `String`/`Vec`s; never crosses into the RT ring buffer.
            EngineCommand::SelectMidiPorts { .. } => Err(()),
            EngineCommand::ResyncDownbeat => Ok(Self::ResyncDownbeat),
            EngineCommand::SetLinkTempoManual(bpm) => Ok(Self::SetLinkTempoManual(bpm)),
            EngineCommand::SetLinkPlaying(playing) => Ok(Self::SetLinkPlaying(playing)),
            EngineCommand::SetRoundBpm(enabled) => Ok(Self::SetRoundBpm(enabled)),
            // Audio CV sync is driven by the async control plane + dedicated `rt-audio` thread.
            EngineCommand::SetAudioSyncEnabled(_)
            | EngineCommand::SetAudioSyncPpqn(_)
            | EngineCommand::SetAudioSyncBipolar(_)
            | EngineCommand::SetAudioSyncResetOnStop(_)
            | EngineCommand::SetAudioSyncOffsetMs(_)
            | EngineCommand::SetAudioSyncLevelDb(_)
            | EngineCommand::SetAudioSyncCard(_) => Err(()),
            // Pro DJ Link follow selection is handled by the async Pro DJ Link task.
            EngineCommand::SetCdjFollowPlayer(_) | EngineCommand::SetDisplayDimAfter(_) => Err(()),
        }
    }
}
