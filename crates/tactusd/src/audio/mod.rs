//! Optional ALSA PCM Eurorack CV Clock & Reset output (`A2` Headphone Out on UNO Media Carrier).

pub mod pcm_uapi;
pub mod synth;
pub mod worker;

pub use synth::{AudioSyncEvent, AudioSyncEventKind};
pub use worker::AudioSyncController;

use tactus_protocol::AudioCardInfo;

/// Playback sound cards present now that can carry the CV output (none off Linux).
#[must_use]
pub fn list_cv_cards() -> Vec<AudioCardInfo> {
    #[cfg(target_os = "linux")]
    {
        pcm_uapi::list_pcm_cards()
            .into_iter()
            .map(|card| AudioCardInfo {
                id: card.card_id,
                name: card.card_name,
            })
            .collect()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Vec::new()
    }
}
