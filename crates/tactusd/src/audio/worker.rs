//! Dedicated `rt-audio` worker thread streaming continuous ALSA PCM CV Clock + Reset pulses.

use std::sync::atomic::{AtomicBool, AtomicI16, AtomicI32, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
#[cfg(target_os = "linux")]
use std::time::Duration;

use rtrb::Consumer;
use tactus_protocol::{AudioSyncConfig, AudioSyncStatus, AUDIO_CARD_AUTO};

#[cfg(target_os = "linux")]
use crate::audio::pcm_uapi::{configure_unoq_hph_mixer, find_pcm_card, AlsaPcmOut};
#[cfg(target_os = "linux")]
use crate::audio::synth::AudioRuntimeConfig;
use crate::audio::synth::{level_db_to_amplitude, AudioSyncEvent, AudioSyncSynth};
#[cfg(target_os = "linux")]
use crate::clock::now_mono_ns;
#[cfg(target_os = "linux")]
use crate::log::log_info;
use crate::log::log_warn;
#[cfg(target_os = "linux")]
use crate::rt_os::set_current_thread_fifo;

/// `SCHED_FIFO` priority for `rt-audio` (strictly below `rt-sync`'s `75`).
#[cfg(target_os = "linux")]
pub const AUDIO_SCHED_FIFO_PRIO: i32 = 70;

#[cfg(target_os = "linux")]
const CARD_RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// Cards tried in order when `card_match = "auto"`: UNO Q headphones, then the
/// Raspberry Pi 3.5 mm jack (card ID `Headphones` on Pi 3/4 kernels).
const AUTO_CARD_CANDIDATES: [&str; 2] = ["ArduinoImolaHPH", "Headphones"];

/// Match rules to try, in order, for a configured `card_match`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn card_candidates(card_match: &str) -> Vec<&str> {
    if card_match.trim().eq_ignore_ascii_case(AUDIO_CARD_AUTO) {
        AUTO_CARD_CANDIDATES.to_vec()
    } else {
        vec![card_match]
    }
}

/// Status text shown while no matching card is present.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn waiting_for_card_message(card_match: &str) -> String {
    if card_match.trim().eq_ignore_ascii_case(AUDIO_CARD_AUTO) {
        format!(
            "Sound card not found (looked for {})",
            AUTO_CARD_CANDIDATES.join(" or ")
        )
    } else {
        format!("Sound card not found (looked for {card_match})")
    }
}

#[derive(Debug, Clone, Default)]
struct AudioWorkerState {
    active: bool,
    attached_card: Option<String>,
    error: Option<String>,
}

struct SharedAudioState {
    enabled: AtomicBool,
    ppqn: AtomicU8,
    pulse_width_ms: AtomicU8,
    bipolar: AtomicBool,
    reset_on_stop: AtomicBool,
    offset_tenths: AtomicI32,
    level_db: AtomicI16,
    amplitude: AtomicI16,
    shutdown: AtomicBool,
    /// Read by the worker only between streams, never inside the PCM loop.
    card_match: Mutex<String>,
    /// Set when `card_match` changes: the PCM loop closes the card and re-scans.
    card_changed: AtomicBool,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    unoq_gain_db: u8,
    worker_state: Mutex<AudioWorkerState>,
    wake_cv: Condvar,
}

impl SharedAudioState {
    fn from_config(cfg: &AudioSyncConfig, enabled_flag: Arc<AtomicBool>) -> Self {
        enabled_flag.store(cfg.enabled, Ordering::Release);
        Self {
            enabled: AtomicBool::new(cfg.enabled),
            ppqn: AtomicU8::new(cfg.ppqn),
            pulse_width_ms: AtomicU8::new(cfg.pulse_width_ms),
            bipolar: AtomicBool::new(cfg.bipolar),
            reset_on_stop: AtomicBool::new(cfg.reset_on_stop),
            offset_tenths: AtomicI32::new((cfg.offset_ms * 10.0).round() as i32),
            level_db: AtomicI16::new(i16::from(cfg.level_db)),
            amplitude: AtomicI16::new(level_db_to_amplitude(cfg.level_db)),
            shutdown: AtomicBool::new(false),
            card_match: Mutex::new(cfg.card_match.clone()),
            card_changed: AtomicBool::new(false),
            unoq_gain_db: cfg.unoq_gain_db,
            worker_state: Mutex::new(AudioWorkerState::default()),
            wake_cv: Condvar::new(),
        }
    }

    #[cfg(target_os = "linux")]
    fn runtime_config(&self, sample_rate: u32) -> AudioRuntimeConfig {
        AudioRuntimeConfig {
            sample_rate,
            ppqn: self.ppqn.load(Ordering::Acquire),
            pulse_width_ms: self.pulse_width_ms.load(Ordering::Acquire),
            bipolar: self.bipolar.load(Ordering::Acquire),
            reset_on_stop: self.reset_on_stop.load(Ordering::Acquire),
            offset_ms: (self.offset_tenths.load(Ordering::Acquire) as f32) / 10.0,
            amplitude: self.amplitude.load(Ordering::Acquire),
        }
    }

    fn update_status(&self, active: bool, attached_card: Option<String>, error: Option<String>) {
        if let Ok(mut st) = self.worker_state.lock() {
            st.active = active;
            st.attached_card = attached_card;
            st.error = error;
        }
    }
}

/// Async control-plane handle to the `rt-audio` worker thread.
pub struct AudioSyncController {
    shared: Arc<SharedAudioState>,
    rt_enabled_flag: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl AudioSyncController {
    /// Spawn the `rt-audio` worker thread (inherits main's non-Core-3 CPU affinity).
    pub fn spawn(
        cfg: &AudioSyncConfig,
        rt_enabled_flag: Arc<AtomicBool>,
        ev_rx: Consumer<AudioSyncEvent>,
    ) -> Self {
        let shared = Arc::new(SharedAudioState::from_config(
            cfg,
            Arc::clone(&rt_enabled_flag),
        ));
        let worker_shared = Arc::clone(&shared);
        let handle = thread::Builder::new()
            .name("rt-audio".to_string())
            .spawn(move || run_audio_worker(worker_shared, ev_rx))
            .ok();
        if handle.is_none() {
            log_warn!("failed to spawn rt-audio thread; audio CV sync unavailable");
        }
        Self {
            shared,
            rt_enabled_flag,
            handle,
        }
    }

    /// Apply updated `[audio_sync]` settings lock-free.
    pub fn apply_config(&self, cfg: &AudioSyncConfig) {
        self.shared.ppqn.store(cfg.ppqn, Ordering::Release);
        self.shared
            .pulse_width_ms
            .store(cfg.pulse_width_ms, Ordering::Release);
        self.shared.bipolar.store(cfg.bipolar, Ordering::Release);
        self.shared
            .reset_on_stop
            .store(cfg.reset_on_stop, Ordering::Release);
        self.shared
            .offset_tenths
            .store((cfg.offset_ms * 10.0).round() as i32, Ordering::Release);
        self.shared
            .level_db
            .store(i16::from(cfg.level_db), Ordering::Release);
        self.shared
            .amplitude
            .store(level_db_to_amplitude(cfg.level_db), Ordering::Release);
        if let Ok(mut current) = self.shared.card_match.lock() {
            if *current != cfg.card_match {
                current.clone_from(&cfg.card_match);
                self.shared.card_changed.store(true, Ordering::Release);
            }
        }
        self.rt_enabled_flag.store(cfg.enabled, Ordering::Release);
        self.shared.enabled.store(cfg.enabled, Ordering::Release);
        self.shared.wake_cv.notify_all();
    }

    /// Snapshot current live audio sync status for `AppState`.
    #[must_use]
    pub fn status(&self) -> AudioSyncStatus {
        let ws = self
            .shared
            .worker_state
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        AudioSyncStatus {
            enabled: self.shared.enabled.load(Ordering::Acquire),
            active: ws.active,
            card_match: self
                .shared
                .card_match
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default(),
            attached_card: ws.attached_card,
            ppqn: self.shared.ppqn.load(Ordering::Acquire),
            pulse_width_ms: self.shared.pulse_width_ms.load(Ordering::Acquire),
            bipolar: self.shared.bipolar.load(Ordering::Acquire),
            reset_on_stop: self.shared.reset_on_stop.load(Ordering::Acquire),
            offset_ms: (self.shared.offset_tenths.load(Ordering::Acquire) as f32) / 10.0,
            level_db: i8::try_from(self.shared.level_db.load(Ordering::Acquire)).unwrap_or(0),
            error: ws.error,
            cards: Vec::new(),
        }
    }

    /// Signal shutdown and join the `rt-audio` worker thread.
    pub fn shutdown(&mut self) {
        self.rt_enabled_flag.store(false, Ordering::Release);
        self.shared.enabled.store(false, Ordering::Release);
        self.shared.shutdown.store(true, Ordering::Release);
        self.shared.wake_cv.notify_all();
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn run_audio_worker(shared: Arc<SharedAudioState>, mut ev_rx: Consumer<AudioSyncEvent>) {
    #[cfg(target_os = "linux")]
    match set_current_thread_fifo(AUDIO_SCHED_FIFO_PRIO) {
        Ok(prio) => log_info!("rt-audio thread active (SCHED_FIFO={prio})"),
        Err(errno) => log_warn!(
            "rt-audio SCHED_FIFO={AUDIO_SCHED_FIFO_PRIO} unavailable ({}); continuing",
            std::io::Error::from_raw_os_error(errno)
        ),
    }

    let mut synth = AudioSyncSynth::new();

    while !shared.shutdown.load(Ordering::Acquire) {
        if !shared.enabled.load(Ordering::Acquire) {
            shared.update_status(false, None, None);
            synth.reset();
            while ev_rx.pop().is_ok() {}
            if let Ok(guard) = shared.worker_state.lock() {
                drop(shared.wake_cv.wait_while(guard, |_| {
                    !shared.enabled.load(Ordering::Acquire)
                        && !shared.shutdown.load(Ordering::Acquire)
                }));
            }
            continue;
        }

        #[cfg(not(target_os = "linux"))]
        {
            while ev_rx.pop().is_ok() {}
            shared.update_status(
                false,
                None,
                Some("Audio CV sync requires Linux ALSA".to_string()),
            );
            if let Ok(guard) = shared.worker_state.lock() {
                drop(shared.wake_cv.wait_while(guard, |_| {
                    shared.enabled.load(Ordering::Acquire)
                        && !shared.shutdown.load(Ordering::Acquire)
                }));
            }
        }

        #[cfg(target_os = "linux")]
        {
            shared.card_changed.store(false, Ordering::Release);
            let card_match = shared
                .card_match
                .lock()
                .map(|guard| guard.clone())
                .unwrap_or_default();
            let card_match = card_match.as_str();

            let found = card_candidates(card_match)
                .into_iter()
                .find_map(|candidate| find_pcm_card(candidate).transpose());
            let card = match found.transpose() {
                Ok(Some(c)) => c,
                Ok(None) => {
                    while ev_rx.pop().is_ok() {}
                    shared.update_status(false, None, Some(waiting_for_card_message(card_match)));
                    if let Ok(guard) = shared.worker_state.lock() {
                        let _ = shared.wake_cv.wait_timeout(guard, CARD_RETRY_INTERVAL);
                    }
                    continue;
                }
                Err(err) => {
                    shared.update_status(false, None, Some(format!("ALSA scan error: {err}")));
                    if let Ok(guard) = shared.worker_state.lock() {
                        let _ = shared.wake_cv.wait_timeout(guard, CARD_RETRY_INTERVAL);
                    }
                    continue;
                }
            };

            if card.card_id.contains("ArduinoImola") || card.card_name.contains("Arduino-Imola") {
                if let Err(err) = configure_unoq_hph_mixer(card.card_index, shared.unoq_gain_db) {
                    log_warn!("failed to configure ArduinoImolaHPH mixer: {err}");
                }
            }

            let pcm = match AlsaPcmOut::open(card.card_index, 0) {
                Ok(p) => p,
                Err(err) => {
                    shared.update_status(false, None, Some(format!("ALSA open failed: {err}")));
                    if let Ok(guard) = shared.worker_state.lock() {
                        let _ = shared.wake_cv.wait_timeout(guard, CARD_RETRY_INTERVAL);
                    }
                    continue;
                }
            };

            let card_label = format!("hw:{},0 ({})", card.card_index, card.card_id);
            log_info!(
                "audio CV sync streaming on {card_label} ({} Hz, period={} frames, buf={} frames)",
                pcm.sample_rate,
                pcm.period_frames,
                pcm.buffer_frames
            );
            shared.update_status(true, Some(card_label), None);

            // Drain stale events accumulated while disabled, then stream continuously.
            while ev_rx.pop().is_ok() {}
            synth.reset();

            let period_frames = pcm.period_frames as usize;
            let period_ns =
                (i64::from(pcm.period_frames) * 1_000_000_000) / i64::from(pcm.sample_rate.max(1));
            let lead_ns = period_ns.saturating_mul(2).saturating_add(2_000_000);
            let mut buf = vec![0i16; period_frames * 2];

            // Pre-prime one period of idle level before entering the main loop.
            let init_cfg = shared.runtime_config(pcm.sample_rate);
            buf.fill(init_cfg.idle_level());
            let _ = pcm.write_interleaved(&buf);

            while shared.enabled.load(Ordering::Acquire)
                && !shared.shutdown.load(Ordering::Acquire)
                && !shared.card_changed.load(Ordering::Acquire)
            {
                let cfg = shared.runtime_config(pcm.sample_rate);
                while let Ok(ev) = ev_rx.pop() {
                    synth.push_event(ev, cfg, lead_ns);
                }

                let delay_frames = pcm.delay_frames().unwrap_or(0).max(0);
                let delay_ns = (delay_frames * 1_000_000_000) / i64::from(pcm.sample_rate.max(1));
                let buf_start_ns = now_mono_ns().saturating_add(delay_ns);

                synth.render_period(buf_start_ns, cfg, &mut buf);

                if let Err(err) = pcm.write_interleaved(&buf) {
                    let raw = err.raw_os_error().unwrap_or(0);
                    if raw == libc::EPIPE {
                        log_warn!("rt-audio PCM underrun (EPIPE); recovering");
                        if pcm.prepare().is_ok() {
                            buf.fill(cfg.idle_level());
                            let _ = pcm.write_interleaved(&buf);
                        }
                        continue;
                    }
                    if raw == libc::EINTR {
                        continue;
                    }
                    log_warn!("rt-audio PCM write failed ({err}); detaching");
                    shared.update_status(false, None, Some(format!("ALSA write error: {err}")));
                    break;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto_card_match_tries_known_onboard_outputs() {
        assert_eq!(card_candidates("auto"), ["ArduinoImolaHPH", "Headphones"]);
        assert_eq!(card_candidates(" Auto "), ["ArduinoImolaHPH", "Headphones"]);
        assert_eq!(card_candidates("USB Audio"), ["USB Audio"]);
        assert_eq!(
            waiting_for_card_message("auto"),
            "Sound card not found (looked for ArduinoImolaHPH or Headphones)"
        );
        assert_eq!(
            waiting_for_card_message("ArduinoImolaHPH"),
            "Sound card not found (looked for ArduinoImolaHPH)"
        );
    }
}
