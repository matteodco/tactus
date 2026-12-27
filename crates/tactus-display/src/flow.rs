//! Home-page text: where the clock comes from, where it goes, and who owns
//! transport. Pure functions of `AppState`, so they are unit-tested here.

use tactus_protocol::{AppState, Direction};

/// Status colour of an output chip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChipKind {
    Off = 0,
    Ok = 1,
    Warn = 2,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chip {
    pub name: String,
    pub detail: String,
    pub kind: ChipKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Flow {
    /// Top bar: "Link → RD-9 · CV".
    pub sentence: String,
    /// Home: MIDI out, CV, Link.
    pub chips: Vec<Chip>,
    /// Home: the line under the BPM.
    pub tempo_sub: String,
    /// Home, when tac•tus follows another clock: "Playing" / "Stopped".
    pub transport_text: String,
    /// Home, when following: who starts and stops ("Start/Stop from RD-9").
    pub transport_why: String,
}

fn port_name(state: &AppState, id: &str) -> String {
    state
        .available_midi_ports
        .iter()
        .find(|p| p.id == id)
        .map_or_else(|| id.to_string(), |p| p.card_name.clone())
}

fn plural(n: usize, word: &str) -> String {
    format!("{n} {word}{}", if n == 1 { "" } else { "s" })
}

#[must_use]
pub fn flow(state: &AppState) -> Flow {
    let t = &state.telemetry;
    let peers = t.link_peers;
    let input = state
        .selected_midi_input
        .as_deref()
        .map(|id| port_name(state, id));
    let mut outs: Vec<String> = state
        .selected_midi_outputs
        .iter()
        .map(|id| port_name(state, id))
        .collect();
    outs.dedup();
    let followed = state
        .cdj
        .followed
        .and_then(|n| state.cdj.players.iter().find(|p| p.number == n));

    // MIDI out only carries clock when tac•tus makes it, or relays it (Clock Thru).
    let midi_out_live = t.direction != Direction::MidiToLink || t.clock_thru;
    let cv = &state.audio_sync;

    let source = match t.direction {
        Direction::LinkToMidi => "Link".to_string(),
        Direction::MidiToLink => input.clone().unwrap_or_else(|| "MIDI In".into()),
        Direction::CdjToLink => {
            followed.map_or_else(|| "CDJ".to_string(), |p| format!("CDJ {}", p.number))
        }
    };
    let mut targets = Vec::new();
    if t.direction != Direction::LinkToMidi {
        targets.push("Link".to_string());
    }
    if midi_out_live {
        let thru = t.direction == Direction::MidiToLink;
        targets.extend(
            outs.iter()
                .map(|o| if thru { format!("{o} thru") } else { o.clone() }),
        );
    }
    if cv.enabled && cv.active {
        targets.push("CV".to_string());
    }
    let sentence = if targets.is_empty() {
        format!("{source} → no outputs")
    } else {
        format!("{source} → {}", targets.join(" · "))
    };

    let midi_chip = if outs.is_empty() {
        Chip {
            name: "MIDI out".into(),
            detail: "no port".into(),
            kind: ChipKind::Off,
        }
    } else {
        Chip {
            name: outs.join(", "),
            detail: if t.direction == Direction::MidiToLink && midi_out_live {
                "clock thru".into()
            } else if midi_out_live {
                "MIDI clock out".into()
            } else {
                "idle (Clock Thru off)".into()
            },
            kind: if midi_out_live {
                ChipKind::Ok
            } else {
                ChipKind::Off
            },
        }
    };
    let cv_chip = if !cv.enabled {
        Chip {
            name: "CV".into(),
            detail: "off".into(),
            kind: ChipKind::Off,
        }
    } else if cv.active {
        let card = cv
            .attached_card
            .as_deref()
            .and_then(|c| c.split_once('(').map(|(_, r)| r.trim_end_matches(')')))
            .unwrap_or(&cv.card_match);
        Chip {
            name: "CV".into(),
            detail: card.to_string(),
            kind: ChipKind::Ok,
        }
    } else {
        Chip {
            name: "CV".into(),
            detail: "no sound card".into(),
            kind: ChipKind::Warn,
        }
    };
    let link_chip = Chip {
        name: "Link".into(),
        detail: if peers == 0 {
            "no peers".into()
        } else {
            plural(peers, "peer")
        },
        kind: if peers == 0 {
            ChipKind::Off
        } else {
            ChipKind::Ok
        },
    };

    let (tempo_sub, transport_text, transport_why) = match t.direction {
        Direction::LinkToMidi => (
            if peers == 0 {
                "Your tempo · no Link peers yet".to_string()
            } else {
                format!("Your tempo · shared with {}", plural(peers, "Link peer"))
            },
            String::new(),
            String::new(),
        ),
        Direction::MidiToLink => (
            input.as_ref().map_or_else(
                || "No MIDI input selected".to_string(),
                |name| format!("From {name} MIDI clock"),
            ),
            if t.is_playing { "Playing" } else { "Stopped" }.to_string(),
            if t.start_stop_sync {
                format!(
                    "Start/Stop from {}",
                    input.as_deref().unwrap_or("the MIDI input")
                )
            } else {
                "Start/Stop sync is off".to_string()
            },
        ),
        Direction::CdjToLink => match followed {
            Some(p) => (
                format!(
                    "Deck {}{}",
                    p.number,
                    p.pitch_pct.map_or_else(String::new, |v| format!(
                        " · pitch {}{v:.2}%",
                        if v > 0.0 { "+" } else { "" }
                    ))
                ),
                format!(
                    "Deck {} {}",
                    p.number,
                    if p.playing { "playing" } else { "stopped" }
                ),
                "follows the deck".to_string(),
            ),
            None => (
                "Waiting for a deck".to_string(),
                if t.is_playing { "Playing" } else { "Stopped" }.to_string(),
                "follows the deck".to_string(),
            ),
        },
    };

    Flow {
        sentence,
        chips: vec![midi_chip, cv_chip, link_chip],
        tempo_sub,
        transport_text,
        transport_why,
    }
}

/// Tap tempo: BPM from the mean interval of recent taps, `None` until two
/// taps fall within `MAX_GAP` of each other.
#[derive(Debug, Default)]
pub struct TapTempo {
    taps: Vec<std::time::Instant>,
}

impl TapTempo {
    const MAX_GAP: std::time::Duration = std::time::Duration::from_secs(2);
    const MAX_TAPS: usize = 6;

    pub fn tap(&mut self, now: std::time::Instant) -> Option<f64> {
        if self
            .taps
            .last()
            .is_some_and(|last| now.duration_since(*last) > Self::MAX_GAP)
        {
            self.taps.clear();
        }
        self.taps.push(now);
        if self.taps.len() > Self::MAX_TAPS {
            self.taps.remove(0);
        }
        let first = *self.taps.first()?;
        let intervals = self.taps.len().checked_sub(1).filter(|n| *n > 0)?;
        let span = now.duration_since(first).as_secs_f64();
        let bpm = 60.0 * intervals as f64 / span;
        Some((bpm * 10.0).round() / 10.0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};
    use tactus_protocol::MidiPortInfo;

    fn state(direction: Direction) -> AppState {
        let mut s = AppState::default();
        s.telemetry.direction = direction;
        s.available_midi_ports = vec![MidiPortInfo {
            id: "hw:1,0,0".into(),
            card_name: "RD-9".into(),
            port_name: "RD-9 MIDI 1".into(),
            can_read: true,
            can_write: true,
        }];
        s.selected_midi_input = Some("hw:1,0,0".into());
        s.selected_midi_outputs = vec!["hw:1,0,0".into()];
        s.audio_sync.enabled = true;
        s.audio_sync.active = true;
        s.audio_sync.attached_card = Some("hw:0,0 (Headphones)".into());
        s
    }

    #[test]
    fn link_source_reads_as_a_sentence() {
        let f = flow(&state(Direction::LinkToMidi));
        assert_eq!(f.sentence, "Link → RD-9 · CV");
        assert_eq!(f.chips[0].name, "RD-9");
        assert_eq!(f.chips[1].detail, "Headphones");
        assert!(f.transport_text.is_empty());
    }

    #[test]
    fn midi_source_names_the_input_and_owner_of_transport() {
        let mut s = state(Direction::MidiToLink);
        s.telemetry.clock_thru = false;
        s.telemetry.start_stop_sync = true;
        s.telemetry.is_playing = true;
        let f = flow(&s);
        assert_eq!(f.sentence, "RD-9 → Link · CV");
        assert_eq!(f.chips[0].kind, ChipKind::Off);
        assert_eq!(f.tempo_sub, "From RD-9 MIDI clock");
        assert_eq!(f.transport_text, "Playing");
        assert_eq!(f.transport_why, "Start/Stop from RD-9");
    }

    #[test]
    fn clock_thru_outputs_are_marked() {
        let mut s = state(Direction::MidiToLink);
        s.telemetry.clock_thru = true;
        let f = flow(&s);
        assert_eq!(f.sentence, "RD-9 → Link · RD-9 thru · CV");
        assert_eq!(f.chips[0].detail, "clock thru");
    }

    #[test]
    fn missing_cv_card_warns() {
        let mut s = state(Direction::LinkToMidi);
        s.audio_sync.active = false;
        let f = flow(&s);
        assert_eq!(f.chips[1].kind, ChipKind::Warn);
        assert_eq!(f.sentence, "Link → RD-9");
    }

    #[test]
    fn tap_tempo_averages_and_resets_after_a_pause() {
        let mut tap = TapTempo::default();
        let t0 = Instant::now();
        assert_eq!(tap.tap(t0), None);
        assert_eq!(tap.tap(t0 + Duration::from_millis(500)), Some(120.0));
        assert_eq!(tap.tap(t0 + Duration::from_millis(1000)), Some(120.0));
        assert_eq!(tap.tap(t0 + Duration::from_millis(4000)), None);
    }
}
