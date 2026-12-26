//! MIDI port rows for the MIDI tab. Port of the matching rules in `web/display.js`
//! (`matchesRule`, `persistentMatchValue`, `findMatchedPort`, `formatPortTitle`).

use tactus_protocol::{AppState, Direction, MidiPortInfo};

pub const MAX_MIDI_OUTPUTS: usize = 8;

pub const TAG_NONE: i32 = 0;
pub const TAG_ACTIVE: i32 = 1;
pub const TAG_RELAY: i32 = 2;
pub const TAG_IDLE: i32 = 3;
pub const TAG_WAIT: i32 = 4;
pub const TAG_LOOP: i32 = 5;

/// One row as the UI shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub title: String,
    pub sub: String,
    pub selected: bool,
    pub disabled: bool,
    pub tag_kind: i32,
    pub tag: String,
    pub unplugged: bool,
}

/// What tapping a row does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Set the input match rule (empty = disabled).
    SelectInput(String),
    /// Toggle an output port, identified by its port id.
    ToggleOutput(String),
    /// Remove an unplugged output match rule.
    RemoveRule(String),
    None,
}

fn matches_rule(port: &MidiPortInfo, rule: &str) -> bool {
    let trimmed = rule.trim();
    let needle = trimmed.to_lowercase();
    if needle.is_empty() {
        return false;
    }
    if port.id == trimmed {
        return true;
    }
    let combined = format!("{} {}", port.card_name, port.port_name).to_lowercase();
    port.id.to_lowercase().contains(&needle)
        || port.card_name.to_lowercase().contains(&needle)
        || port.port_name.to_lowercase().contains(&needle)
        || combined.contains(&needle)
}

fn persistent_match_value(port: &MidiPortInfo, eligible: &[&MidiPortInfo]) -> String {
    let combined = format!("{} {}", port.card_name, port.port_name);
    for candidate in [port.port_name.as_str(), combined.as_str(), port.id.as_str()] {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && eligible.iter().filter(|p| matches_rule(p, trimmed)).count() == 1
        {
            return trimmed.to_string();
        }
    }
    port.id.clone()
}

fn find_matched<'a>(eligible: &[&'a MidiPortInfo], rule: &str) -> Option<&'a MidiPortInfo> {
    let trimmed = rule.trim();
    if trimmed.is_empty() {
        return None;
    }
    eligible
        .iter()
        .find(|p| p.id == trimmed)
        .or_else(|| eligible.iter().find(|p| matches_rule(p, trimmed)))
        .copied()
}

fn title(port: &MidiPortInfo) -> String {
    let card = port.card_name.trim();
    let name = port.port_name.trim();
    if card.is_empty() || name.to_lowercase().starts_with(&card.to_lowercase()) {
        if name.is_empty() {
            port.id.clone()
        } else {
            name.to_string()
        }
    } else {
        format!("{card} — {name}")
    }
}

fn row(title: String, sub: String) -> Row {
    Row {
        title,
        sub,
        selected: false,
        disabled: false,
        tag_kind: TAG_NONE,
        tag: String::new(),
        unplugged: false,
    }
}

/// Status pill text and kind (0 off, 1 ok, 2 waiting) for the input.
pub fn input_status(state: &AppState) -> (String, i32) {
    if let Some(id) = &state.selected_midi_input {
        (format!("Attached ({id})"), 1)
    } else if !state.midi_input_match.is_empty() {
        (format!("Waiting for \"{}\"", state.midi_input_match), 2)
    } else {
        ("Disabled".to_string(), 0)
    }
}

/// Input rows: "Disabled", every readable port, and the configured rule while unplugged.
pub fn input_rows(state: &AppState) -> Vec<(Row, Action)> {
    let eligible: Vec<&MidiPortInfo> = state
        .available_midi_ports
        .iter()
        .filter(|p| p.can_read)
        .collect();
    let selected = state.selected_midi_input.as_deref();
    let rule = state.midi_input_match.as_str();

    let mut rows = Vec::new();
    let mut none = row("Disabled (None)".into(), "No MIDI input".into());
    none.selected = selected.is_none() && rule.is_empty();
    rows.push((none, Action::SelectInput(String::new())));

    let mut matched = false;
    for port in &eligible {
        let mut r = row(title(port), port.id.clone());
        r.selected = selected == Some(port.id.as_str());
        matched |= r.selected;
        rows.push((
            r,
            Action::SelectInput(persistent_match_value(port, &eligible)),
        ));
    }
    if !matched && !rule.is_empty() {
        let mut r = row(
            format!("\"{rule}\""),
            "Unplugged — attaches when reconnected".into(),
        );
        r.selected = true;
        r.tag_kind = TAG_WAIT;
        r.tag = "Waiting".into();
        rows.push((r, Action::None));
    }
    rows
}

/// Status pill text and kind for the outputs.
pub fn output_status(state: &AppState) -> (String, i32) {
    let eligible: Vec<&MidiPortInfo> = state
        .available_midi_ports
        .iter()
        .filter(|p| p.can_write)
        .collect();
    let attached = state.selected_midi_outputs.len();
    let rules = &state.midi_output_matches;
    let unmatched = rules
        .iter()
        .filter(|r| find_matched(&eligible, r).is_none())
        .count();
    if attached > 0 && unmatched > 0 {
        (format!("{attached} attached, {unmatched} waiting"), 1)
    } else if attached > 0 {
        (format!("{attached} attached"), 1)
    } else if !rules.is_empty() {
        (format!("Waiting ({})", rules.len()), 2)
    } else {
        ("Disabled".to_string(), 0)
    }
}

pub fn output_rows(state: &AppState) -> Vec<(Row, Action)> {
    let eligible: Vec<&MidiPortInfo> = state
        .available_midi_ports
        .iter()
        .filter(|p| p.can_write)
        .collect();
    let rules = &state.midi_output_matches;
    let midi_to_link = state.telemetry.direction == Direction::MidiToLink;
    let clock_thru = state.telemetry.clock_thru;
    let input_id = state.selected_midi_input.as_deref();
    let matched: Vec<Option<&MidiPortInfo>> =
        rules.iter().map(|r| find_matched(&eligible, r)).collect();

    let mut rows = Vec::new();
    for port in &eligible {
        let attached = state.selected_midi_outputs.contains(&port.id);
        let selected = attached || matched.iter().any(|m| m.is_some_and(|m| m.id == port.id));
        let at_limit = !selected && rules.len() >= MAX_MIDI_OUTPUTS;
        let mut r = row(title(port), port.id.clone());
        r.selected = selected;
        r.disabled = at_limit;
        let (kind, tag) = if attached {
            if midi_to_link && input_id == Some(port.id.as_str()) {
                (TAG_LOOP, "IN · loop blocked")
            } else if midi_to_link && clock_thru {
                (TAG_RELAY, "Relay")
            } else if midi_to_link {
                (TAG_IDLE, "Idle")
            } else {
                (TAG_ACTIVE, "Active")
            }
        } else if selected {
            (TAG_WAIT, "Attaching")
        } else if at_limit {
            (TAG_IDLE, "Max 8")
        } else {
            (TAG_NONE, "")
        };
        r.tag_kind = kind;
        r.tag = tag.into();
        rows.push((r, Action::ToggleOutput(port.id.clone())));
    }
    for (rule, m) in rules.iter().zip(&matched) {
        if m.is_none() {
            let mut r = row(
                rule.clone(),
                "Unplugged — auto-attaches when reconnected".into(),
            );
            r.unplugged = true;
            r.tag_kind = TAG_WAIT;
            r.tag = "Waiting".into();
            rows.push((r, Action::RemoveRule(rule.clone())));
        }
    }
    rows
}

/// New output rule list after tapping the port `id`, or `None` if nothing changes.
pub fn toggled_outputs(state: &AppState, id: &str) -> Option<Vec<String>> {
    let eligible: Vec<&MidiPortInfo> = state
        .available_midi_ports
        .iter()
        .filter(|p| p.can_write)
        .collect();
    let rules = &state.midi_output_matches;
    let is_selected = rules
        .iter()
        .any(|r| find_matched(&eligible, r).is_some_and(|p| p.id == id));
    if is_selected {
        return Some(
            rules
                .iter()
                .filter(|r| find_matched(&eligible, r).is_none_or(|p| p.id != id))
                .cloned()
                .collect(),
        );
    }
    if rules.len() >= MAX_MIDI_OUTPUTS {
        return None;
    }
    let port = eligible.iter().find(|p| p.id == id)?;
    let mut next = rules.clone();
    next.push(persistent_match_value(port, &eligible));
    Some(next)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn port(id: &str, card: &str, name: &str) -> MidiPortInfo {
        MidiPortInfo {
            id: id.into(),
            card_name: card.into(),
            port_name: name.into(),
            can_read: true,
            can_write: true,
        }
    }

    fn state(ports: Vec<MidiPortInfo>, outputs: &[&str], rules: &[&str]) -> AppState {
        AppState {
            available_midi_ports: ports,
            selected_midi_outputs: outputs.iter().map(|s| (*s).to_string()).collect(),
            midi_output_matches: rules.iter().map(|s| (*s).to_string()).collect(),
            ..AppState::default()
        }
    }

    #[test]
    fn title_drops_repeated_card_name() {
        assert_eq!(
            title(&port("hw:1,0,0", "RD-9", "RD-9 MIDI 1")),
            "RD-9 MIDI 1"
        );
        assert_eq!(title(&port("hw:1,0,0", "WIDI", "Port 1")), "WIDI — Port 1");
    }

    #[test]
    fn toggling_adds_a_unique_rule_and_removes_it_again() {
        let s = state(
            vec![
                port("hw:1,0,0", "RD-9", "RD-9 MIDI 1"),
                port("hw:2,0,0", "OP-XY", "OP-XY"),
            ],
            &[],
            &[],
        );
        let added = toggled_outputs(&s, "hw:1,0,0").expect("add");
        assert_eq!(added, vec!["RD-9 MIDI 1".to_string()]);
        let s2 = state(
            s.available_midi_ports.clone(),
            &["hw:1,0,0"],
            &["RD-9 MIDI 1"],
        );
        assert_eq!(
            toggled_outputs(&s2, "hw:1,0,0").expect("remove"),
            Vec::<String>::new()
        );
    }

    #[test]
    fn unplugged_rules_become_removable_rows() {
        let s = state(vec![], &[], &["OP-XY"]);
        let rows = output_rows(&s);
        assert_eq!(rows.len(), 1);
        assert!(rows[0].0.unplugged);
        assert_eq!(rows[0].1, Action::RemoveRule("OP-XY".into()));
        assert_eq!(output_status(&s), ("Waiting (1)".into(), 2));
    }
}
