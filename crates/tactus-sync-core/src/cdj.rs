//! Mode C (`CdjToLink`): align the Ableton Link timeline to Pro DJ Link CDJ beats.
//!
//! The Pro DJ Link task in `tactusd` timestamps each beat packet of the followed player on
//! receipt and forwards its effective (pitched) BPM and beat-within-bar. This follower:
//! - sets Link tempo to the player's BPM (CDJs report it exactly, so no estimation is needed);
//! - aligns the Link phase so the CDJ's bar downbeat (`beat_in_bar == 1`) lands on a Link bar
//!   boundary: a hard snap when acquiring, after a resync request, or on large jumps (hot cues,
//!   loops, a new tempo master), and a bounded proportional nudge for small drift;
//! - starts Link transport on the first beat and stops it when the player stops or beats time out.

use tactus_protocol::{LockState, SyncConfig};

use crate::link::{ns_to_us, LinkSession};
use crate::ring::{MAX_VALID_BPM, MIN_VALID_BPM};

/// Minimum silence after the last CDJ beat before Link transport is stopped (nanoseconds).
pub const CDJ_MIN_TIMEOUT_NS: i64 = 1_500_000_000;
/// Silence, in beat periods at the last tempo, before Link transport is stopped.
const CDJ_TIMEOUT_BEATS: f64 = 3.0;
/// Phase errors beyond this snap the Link timeline instead of nudging it (microseconds).
const CDJ_SNAP_US: i64 = 25_000;
/// Phase errors below this are treated as network/scheduling jitter (microseconds).
const CDJ_DEADBAND_US: i64 = 1_000;
/// Fraction of the measured phase error corrected per beat.
const CDJ_NUDGE_GAIN: f64 = 0.5;
/// Maximum phase correction per beat (microseconds).
const CDJ_MAX_NUDGE_US: i64 = 5_000;
/// Minimum BPM difference that triggers a Link tempo update.
const CDJ_BPM_EPSILON: f64 = 0.001;

/// Follows the beats of one Pro DJ Link player and steers the Link session.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CdjFollower {
    last_beat_ns: Option<i64>,
    last_bpm: f64,
    phase_error_ms: f32,
    locked: bool,
    pending_snap: bool,
}

impl CdjFollower {
    /// Construct an idle follower.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            last_beat_ns: None,
            last_bpm: 120.0,
            phase_error_ms: 0.0,
            locked: false,
            pending_snap: false,
        }
    }

    /// Forget all tracking state.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Current lock state: `Locked` while beats are arriving, otherwise `Unlocked`.
    #[must_use]
    pub const fn lock_state(&self) -> LockState {
        if self.locked {
            LockState::Locked
        } else {
            LockState::Unlocked
        }
    }

    /// Last measured phase error of the CDJ beat against Link, in milliseconds.
    #[must_use]
    pub const fn phase_error_ms(&self) -> f32 {
        self.phase_error_ms
    }

    /// Snap the Link timeline to the CDJ grid on the next beat.
    pub fn request_resync_downbeat(&mut self) {
        self.pending_snap = true;
    }

    /// Apply one beat of the followed player received at `timestamp_ns`.
    pub fn on_beat(
        &mut self,
        timestamp_ns: i64,
        bpm: f64,
        beat_in_bar: u8,
        config: &SyncConfig,
        link: &mut impl LinkSession,
    ) {
        if !bpm.is_finite() || !(MIN_VALID_BPM..=MAX_VALID_BPM).contains(&bpm) {
            return;
        }
        let t_us = ns_to_us(timestamp_ns);
        let quantum = config.quantum;

        if (bpm - link.tempo()).abs() > CDJ_BPM_EPSILON {
            link.set_tempo(bpm, t_us);
        }

        let current = link.beat_at_time(t_us, quantum);
        let target = aligned_beat(current, beat_in_bar, quantum);
        let link_beat_time_us = link.time_at_beat(target, quantum);
        let error_us = t_us.saturating_sub(link_beat_time_us);

        let wrong_beat = (target - current).abs() > 0.5;
        if !self.locked || self.pending_snap || wrong_beat || error_us.abs() > CDJ_SNAP_US {
            link.force_beat_at_time(target, t_us, quantum);
            self.phase_error_ms = 0.0;
        } else {
            self.phase_error_ms = (error_us as f64 / 1_000.0) as f32;
            if error_us.abs() > CDJ_DEADBAND_US {
                let nudge_us = ((error_us as f64 * CDJ_NUDGE_GAIN).round() as i64)
                    .clamp(-CDJ_MAX_NUDGE_US, CDJ_MAX_NUDGE_US);
                link.force_beat_at_time(
                    target,
                    link_beat_time_us.saturating_add(nudge_us),
                    quantum,
                );
            }
        }

        if config.start_stop_sync && !link.is_playing() {
            link.set_is_playing(true, t_us);
        }

        self.locked = true;
        self.pending_snap = false;
        self.last_beat_ns = Some(timestamp_ns);
        self.last_bpm = bpm;
    }

    /// The followed player stopped (status packet) at `timestamp_ns`.
    pub fn on_stopped(
        &mut self,
        timestamp_ns: i64,
        config: &SyncConfig,
        link: &mut impl LinkSession,
    ) {
        if config.start_stop_sync && self.last_beat_ns.is_some() && link.is_playing() {
            link.set_is_playing(false, ns_to_us(timestamp_ns));
        }
        self.locked = false;
        self.last_beat_ns = None;
        self.phase_error_ms = 0.0;
    }

    /// Stop following when beats have been silent for too long. Returns `true` on timeout.
    pub fn check_timeout(
        &mut self,
        now_ns: i64,
        config: &SyncConfig,
        link: &mut impl LinkSession,
    ) -> bool {
        match self.next_timeout_deadline_ns() {
            Some(deadline) if now_ns >= deadline => {
                self.on_stopped(now_ns, config, link);
                true
            }
            _ => false,
        }
    }

    /// Monotonic deadline at which a missing beat stops transport, if following.
    #[must_use]
    pub fn next_timeout_deadline_ns(&self) -> Option<i64> {
        self.last_beat_ns.map(|last| {
            let beat_ns = (60.0e9 / self.last_bpm * CDJ_TIMEOUT_BEATS).round() as i64;
            last.saturating_add(beat_ns.max(CDJ_MIN_TIMEOUT_NS))
        })
    }
}

impl Default for CdjFollower {
    fn default() -> Self {
        Self::new()
    }
}

/// Nearest whole Link beat to `current` whose position in a 4-beat bar matches `beat_in_bar`.
///
/// CDJs only know 4/4 bars, so bar alignment is applied when the quantum is a multiple of 4
/// (4, 8, 16, …); for other quanta the beat is aligned to the nearest whole beat only.
fn aligned_beat(current: f64, beat_in_bar: u8, quantum: f64) -> f64 {
    let bar_aligned = (quantum / 4.0 - (quantum / 4.0).round()).abs() < 1e-9 && quantum >= 4.0;
    if bar_aligned && (1..=4).contains(&beat_in_bar) {
        let want = f64::from(beat_in_bar - 1);
        ((current - want) / 4.0).round() * 4.0 + want
    } else {
        current.round()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Linear Link timeline mock: `beat = origin_beat + (t - origin_us) * bpm / 60e6`.
    #[derive(Debug)]
    struct MockLink {
        bpm: f64,
        origin_us: i64,
        origin_beat: f64,
        playing: bool,
        forces: usize,
    }

    impl MockLink {
        fn new(bpm: f64) -> Self {
            Self {
                bpm,
                origin_us: 0,
                origin_beat: 0.0,
                playing: false,
                forces: 0,
            }
        }
    }

    impl LinkSession for MockLink {
        fn num_peers(&self) -> usize {
            0
        }
        fn tempo(&self) -> f64 {
            self.bpm
        }
        fn beat_at_time(&self, time_us: i64, _quantum: f64) -> f64 {
            self.origin_beat + (time_us - self.origin_us) as f64 * self.bpm / 60.0e6
        }
        fn phase_at_time(&self, time_us: i64, quantum: f64) -> f64 {
            self.beat_at_time(time_us, quantum).rem_euclid(quantum)
        }
        fn time_at_beat(&self, beat: f64, _quantum: f64) -> i64 {
            self.origin_us + ((beat - self.origin_beat) * 60.0e6 / self.bpm).round() as i64
        }
        fn is_playing(&self) -> bool {
            self.playing
        }
        fn set_tempo(&mut self, bpm: f64, at_time_us: i64) {
            let beat = self.beat_at_time(at_time_us, 4.0);
            self.origin_us = at_time_us;
            self.origin_beat = beat;
            self.bpm = bpm;
        }
        fn request_beat_at_time(&mut self, beat: f64, time_us: i64, quantum: f64) {
            self.force_beat_at_time(beat, time_us, quantum);
        }
        fn force_beat_at_time(&mut self, beat: f64, time_us: i64, _quantum: f64) {
            self.origin_us = time_us;
            self.origin_beat = beat;
            self.forces += 1;
        }
        fn set_is_playing(&mut self, is_playing: bool, _at_time_us: i64) {
            self.playing = is_playing;
        }
        fn set_is_playing_and_request_beat_at_time(
            &mut self,
            is_playing: bool,
            time_us: i64,
            beat: f64,
            quantum: f64,
        ) {
            self.playing = is_playing;
            self.force_beat_at_time(beat, time_us, quantum);
        }
    }

    const MS: i64 = 1_000_000;

    fn beat_period_ns(bpm: f64) -> i64 {
        (60.0e9 / bpm).round() as i64
    }

    #[test]
    fn aligned_beat_matches_bar_position() {
        assert_eq!(aligned_beat(10.9, 1, 4.0), 12.0);
        assert_eq!(aligned_beat(10.9, 3, 4.0), 10.0);
        assert_eq!(aligned_beat(13.2, 2, 4.0), 13.0);
        assert_eq!(aligned_beat(13.2, 2, 8.0), 13.0);
        // Non-multiple-of-4 quanta: nearest whole beat only.
        assert_eq!(aligned_beat(13.2, 1, 3.0), 13.0);
    }

    #[test]
    fn first_beat_snaps_tempo_phase_and_starts_transport() {
        let cfg = SyncConfig::default();
        let mut link = MockLink::new(120.0);
        let mut f = CdjFollower::new();

        // Third beat of the bar at t = 1.0 s, 128 BPM.
        f.on_beat(1_000 * MS, 128.0, 3, &cfg, &mut link);
        assert_eq!(link.bpm, 128.0);
        assert!(link.playing);
        assert_eq!(f.lock_state(), LockState::Locked);
        let phase = link.phase_at_time(1_000_000, 4.0);
        assert!(
            (phase - 2.0).abs() < 1e-6,
            "beat 3 must sit at phase 2.0, got {phase}"
        );
    }

    #[test]
    fn small_jitter_is_nudged_and_large_jumps_snap() {
        let cfg = SyncConfig::default();
        let bpm = 125.0;
        let period = beat_period_ns(bpm);
        let mut link = MockLink::new(bpm);
        let mut f = CdjFollower::new();

        let mut t = 2_000 * MS;
        for i in 0..8u8 {
            // ±0.4 ms alternating jitter stays inside the deadband: no corrections.
            let jitter = if i % 2 == 0 { 400_000 } else { -400_000 };
            f.on_beat(t + jitter, bpm, i % 4 + 1, &cfg, &mut link);
            t += period;
        }
        assert_eq!(link.forces, 1, "only the acquisition snap is expected");

        // A steady 3 ms lag is corrected in bounded steps.
        let mut errors = Vec::new();
        for i in 0..6u8 {
            f.on_beat(t + 3 * MS, bpm, (8 + i) % 4 + 1, &cfg, &mut link);
            errors.push(f.phase_error_ms().abs());
            t += period;
        }
        assert!(
            errors[0] > 2.5 && errors[5] < 1.1,
            "errors must converge: {errors:?}"
        );

        // A hot-cue jump to beat 1 in the middle of the bar snaps immediately.
        let before = link.forces;
        f.on_beat(t + 200 * MS, bpm, 1, &cfg, &mut link);
        assert_eq!(link.forces, before + 1);
        let phase = link.phase_at_time(ns_to_us(t + 200 * MS), 4.0);
        assert!(
            phase.abs() < 1e-6 || (phase - 4.0).abs() < 1e-6,
            "phase {phase}"
        );
    }

    #[test]
    fn tempo_follows_pitch_changes() {
        let cfg = SyncConfig::default();
        let mut link = MockLink::new(120.0);
        let mut f = CdjFollower::new();
        f.on_beat(1_000 * MS, 128.0, 1, &cfg, &mut link);
        f.on_beat(
            1_000 * MS + beat_period_ns(128.0),
            129.28,
            2,
            &cfg,
            &mut link,
        );
        assert!((link.bpm - 129.28).abs() < 1e-9);
    }

    #[test]
    fn stops_on_status_and_on_timeout() {
        let cfg = SyncConfig::default();
        let mut link = MockLink::new(128.0);
        let mut f = CdjFollower::new();

        f.on_beat(1_000 * MS, 128.0, 1, &cfg, &mut link);
        f.on_stopped(1_200 * MS, &cfg, &mut link);
        assert!(!link.playing);
        assert_eq!(f.lock_state(), LockState::Unlocked);
        assert_eq!(f.next_timeout_deadline_ns(), None);

        f.on_beat(5_000 * MS, 128.0, 1, &cfg, &mut link);
        assert!(link.playing);
        let deadline = f.next_timeout_deadline_ns().expect("deadline");
        assert_eq!(deadline, 5_000 * MS + CDJ_MIN_TIMEOUT_NS);
        assert!(!f.check_timeout(deadline - 1, &cfg, &mut link));
        assert!(f.check_timeout(deadline, &cfg, &mut link));
        assert!(!link.playing);
    }

    #[test]
    fn transport_is_left_alone_without_start_stop_sync() {
        let cfg = SyncConfig {
            start_stop_sync: false,
            ..SyncConfig::default()
        };
        let mut link = MockLink::new(120.0);
        let mut f = CdjFollower::new();
        f.on_beat(1_000 * MS, 128.0, 1, &cfg, &mut link);
        assert!(!link.playing);
        link.playing = true;
        f.on_stopped(1_500 * MS, &cfg, &mut link);
        assert!(link.playing);
    }

    #[test]
    fn rejects_invalid_bpm() {
        let cfg = SyncConfig::default();
        let mut link = MockLink::new(120.0);
        let mut f = CdjFollower::new();
        f.on_beat(1_000 * MS, f64::NAN, 1, &cfg, &mut link);
        f.on_beat(1_000 * MS, 0.0, 1, &cfg, &mut link);
        assert_eq!(f.lock_state(), LockState::Unlocked);
        assert_eq!(link.bpm, 120.0);
    }
}
