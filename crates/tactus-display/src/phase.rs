//! Local estimate of the Link beat phase, re-anchored on every state message.
//! Port of `predictPhase` / `syncPhaseClock` in `web/display.js`.

use std::time::Instant;

use tactus_protocol::TelemetrySnapshot;

const PHASE_SNAP_MS: f64 = 35.0;
const PHASE_BLEND_ALPHA: f64 = 0.35;
const BACKWARD_GUARD_MS: f64 = 25.0;

pub struct PhaseClock {
    pub valid: bool,
    anchor_phase: f64,
    anchor: Instant,
    pub bpm: f64,
    pub quantum: f64,
    pub beat_count: i32,
}

impl Default for PhaseClock {
    fn default() -> Self {
        Self {
            valid: false,
            anchor_phase: 0.0,
            anchor: Instant::now(),
            bpm: 120.0,
            quantum: 4.0,
            beat_count: 4,
        }
    }
}

impl PhaseClock {
    pub fn predict(&self, now: Instant) -> f64 {
        let dt_ms = now.saturating_duration_since(self.anchor).as_secs_f64() * 1000.0;
        wrap(
            self.anchor_phase + dt_ms * self.bpm / 60_000.0,
            self.quantum,
        )
    }

    pub fn sync(&mut self, t: &TelemetrySnapshot, at: Instant) {
        let quantum = if t.quantum.is_finite() && t.quantum > 0.0 {
            t.quantum
        } else {
            4.0
        };
        let beat_count = quantum.round().clamp(1.0, 16.0) as i32;
        let bpm = if t.bpm_link.is_finite() && t.bpm_link > 0.0 {
            t.bpm_link
        } else {
            120.0
        };
        let server_raw = if t.beat_phase.is_finite() {
            t.beat_phase
        } else {
            0.0
        };
        let server = wrap(server_raw, quantum);

        if !self.valid || (quantum - self.quantum).abs() > 1e-6 || (bpm - self.bpm).abs() > 0.05 {
            *self = Self {
                valid: true,
                anchor_phase: server,
                anchor: at,
                bpm,
                quantum,
                beat_count,
            };
            return;
        }

        let predicted = self.predict(at);
        let err_beats = shortest_delta(server, predicted, quantum);
        let err_ms = err_beats * 60_000.0 / bpm;
        let pred_beat = predicted.floor() as i32 % beat_count;
        let server_beat = server.floor() as i32 % beat_count;
        let next = if err_ms.abs() > PHASE_SNAP_MS || (err_beats > 0.0 && server_beat != pred_beat)
        {
            server
        } else if err_beats < 0.0 && server_beat != pred_beat && err_ms.abs() <= BACKWARD_GUARD_MS {
            f64::from(pred_beat)
        } else {
            wrap(predicted + err_beats * PHASE_BLEND_ALPHA, quantum)
        };
        self.anchor_phase = next;
        self.anchor = at;
        self.bpm = bpm;
        self.quantum = quantum;
        self.beat_count = beat_count;
    }
}

fn wrap(phase: f64, quantum: f64) -> f64 {
    phase.rem_euclid(quantum)
}

fn shortest_delta(target: f64, current: f64, quantum: f64) -> f64 {
    let d = wrap(target - current, quantum);
    if d > quantum * 0.5 {
        d - quantum
    } else {
        d
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn telemetry(bpm: f64, phase: f64) -> TelemetrySnapshot {
        let mut t: TelemetrySnapshot = serde_json::from_value(serde_json::json!({
            "direction": "link_to_midi", "lock_state": "unlocked", "start_stop_sync": true,
            "clock_thru": false, "bpm_link": bpm, "bpm_midi_long": null, "bpm_midi_fast": null,
            "phase_error_ms": 0.0, "beat_phase": phase, "quantum": 4.0, "link_peers": 0,
            "is_playing": false, "midi_offset_ms": 0.0, "round_bpm": false
        }))
        .expect("telemetry json");
        t.beat_phase = phase;
        t
    }

    #[test]
    fn predicts_forward_at_tempo() {
        let mut c = PhaseClock::default();
        let t0 = Instant::now();
        c.sync(&telemetry(120.0, 1.0), t0);
        // 120 BPM = 2 beats per second.
        let p = c.predict(t0 + Duration::from_millis(250));
        assert!((p - 1.5).abs() < 1e-9, "{p}");
        let wrapped = c.predict(t0 + Duration::from_millis(1750));
        assert!((wrapped - 0.5).abs() < 1e-9, "{wrapped}");
    }

    #[test]
    fn small_errors_blend_and_large_ones_snap() {
        let mut c = PhaseClock::default();
        let t0 = Instant::now();
        c.sync(&telemetry(120.0, 1.0), t0);
        let t1 = t0 + Duration::from_millis(100); // predicted 1.2
        c.sync(&telemetry(120.0, 1.22), t1); // +10 ms: blend 35%
        assert!((c.predict(t1) - 1.207).abs() < 1e-6);
        let t2 = t1 + Duration::from_millis(100);
        c.sync(&telemetry(120.0, 2.0), t2); // far ahead: snap
        assert!((c.predict(t2) - 2.0).abs() < 1e-9);
    }
}
