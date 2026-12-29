//! Pro DJ Link device tracking and follow-player selection (pure, clock passed in).

use std::collections::BTreeMap;
use std::net::Ipv4Addr;

use tactus_protocol::{CdjPlayerInfo, RtCommand};

use super::packet::{pitch_percent, BeatPacket, CdjStatusPacket, MIXER_DEVICE_NUMBER};

/// Devices silent for this long are dropped from the list (nanoseconds).
const DEVICE_EXPIRY_NS: i64 = 5_000_000_000;
/// Status packets older than this no longer describe the player (nanoseconds).
const STATUS_FRESH_NS: i64 = 1_000_000_000;
/// Minimum silence after a beat before a player without status counts as stopped (ns).
const BEAT_FRESH_MIN_NS: i64 = 1_500_000_000;

#[derive(Debug, Clone, Default)]
struct Device {
    name: String,
    ip: Option<Ipv4Addr>,
    last_seen_ns: i64,
    bpm: Option<f64>,
    pitch_pct: Option<f64>,
    beat_in_bar: Option<u8>,
    last_beat_ns: Option<i64>,
    status_playing: bool,
    master: bool,
    on_air: bool,
    last_status_ns: Option<i64>,
}

impl Device {
    fn has_fresh_status(&self, now_ns: i64) -> bool {
        self.last_status_ns
            .is_some_and(|t| now_ns.saturating_sub(t) <= STATUS_FRESH_NS)
    }

    fn beats_fresh(&self, now_ns: i64) -> bool {
        let window = self
            .bpm
            .filter(|bpm| *bpm > 0.0)
            .map_or(BEAT_FRESH_MIN_NS, |bpm| {
                ((60.0e9 / bpm) * 3.0).round().max(BEAT_FRESH_MIN_NS as f64) as i64
            });
        self.last_beat_ns
            .is_some_and(|t| now_ns.saturating_sub(t) <= window)
    }

    fn is_playing(&self, now_ns: i64) -> bool {
        if self.has_fresh_status(now_ns) {
            self.status_playing
        } else {
            self.beats_fresh(now_ns)
        }
    }

    fn is_master(&self, now_ns: i64) -> bool {
        self.has_fresh_status(now_ns) && self.master
    }
}

/// Tracks Pro DJ Link devices and decides which player's beats drive the clock.
#[derive(Debug, Default)]
pub struct Tracker {
    devices: BTreeMap<u8, Device>,
    follow_player: u8,
    followed: Option<u8>,
    followed_playing: bool,
    own_number: Option<u8>,
    own_ips: Vec<Ipv4Addr>,
}

impl Tracker {
    /// Create a tracker following `follow_player` (`0` = tempo master).
    #[must_use]
    pub fn new(follow_player: u8) -> Self {
        Self {
            follow_player,
            ..Self::default()
        }
    }

    /// Change the follow rule (`0` = tempo master, `1..=6` = player number).
    pub fn set_follow_player(&mut self, follow_player: u8) {
        self.follow_player = follow_player;
    }

    /// Our own number and every address of our interface, so our keep-alives echoing back
    /// are ignored even when the interface has several addresses (DHCP + link-local).
    pub fn set_own_identity(&mut self, number: Option<u8>, ips: &[Ipv4Addr]) {
        self.own_number = number;
        ips.clone_into(&mut self.own_ips);
    }

    /// IPv4 addresses of the devices seen, excluding ourselves.
    pub fn peer_ips(&self) -> impl Iterator<Item = Ipv4Addr> + '_ {
        self.devices.values().filter_map(|dev| dev.ip)
    }

    /// Player currently followed, if any.
    #[must_use]
    pub const fn followed(&self) -> Option<u8> {
        self.followed
    }

    /// Number of devices seen, excluding ourselves.
    #[must_use]
    pub fn device_count(&self) -> usize {
        self.devices.len()
    }

    /// Return the name of another device announcing `number` from an IP that is not ours.
    #[must_use]
    pub fn number_conflict(&self, number: u8) -> Option<String> {
        self.devices
            .get(&number)
            .filter(|dev| dev.ip.is_some_and(|ip| !self.own_ips.contains(&ip)))
            .map(|dev| dev.name.clone())
    }

    fn is_self(&self, number: u8, ip: Option<Ipv4Addr>) -> bool {
        ip.is_some_and(|ip| self.own_ips.contains(&ip)) && Some(number) == self.own_number
    }

    fn device(&mut self, number: u8, name: &str, now_ns: i64) -> &mut Device {
        let dev = self.devices.entry(number).or_default();
        if !name.is_empty() {
            name.clone_into(&mut dev.name);
        }
        dev.last_seen_ns = now_ns;
        dev
    }

    /// Record a keep-alive from `number` at `ip`.
    pub fn on_keep_alive(&mut self, number: u8, name: &str, ip: Ipv4Addr, now_ns: i64) {
        if self.is_self(number, Some(ip)) {
            return;
        }
        self.device(number, name, now_ns).ip = Some(ip);
    }

    /// Record a beat; returns the RT commands it implies (a beat for the followed player,
    /// possibly preceded by a stop when following switched away from a stopped player).
    pub fn on_beat(&mut self, beat: &BeatPacket, now_ns: i64) -> Vec<RtCommand> {
        let bpm = beat.effective_bpm();
        let dev = self.device(beat.number, &beat.name, now_ns);
        dev.bpm = Some(bpm);
        dev.pitch_pct = Some(pitch_percent(beat.pitch_raw));
        dev.beat_in_bar = Some(beat.beat_in_bar);
        dev.last_beat_ns = Some(now_ns);

        let mut out = self.reselect(now_ns);
        if self.followed == Some(beat.number) {
            out.push(RtCommand::CdjBeat {
                timestamp_ns: now_ns,
                bpm,
                beat_in_bar: beat.beat_in_bar,
            });
        }
        out
    }

    /// Record a CDJ status packet; returns a stop command if following ended.
    pub fn on_cdj_status(&mut self, st: &CdjStatusPacket, now_ns: i64) -> Vec<RtCommand> {
        let dev = self.device(st.number, &st.name, now_ns);
        dev.status_playing = st.playing;
        dev.master = st.master;
        dev.on_air = st.on_air;
        dev.last_status_ns = Some(now_ns);
        if let Some(bpm) = st.effective_bpm() {
            dev.bpm = Some(bpm);
            dev.pitch_pct = Some(pitch_percent(st.pitch_raw));
        }
        if let Some(bb) = st.beat_in_bar {
            dev.beat_in_bar = Some(bb);
        }
        self.reselect(now_ns)
    }

    /// Record a mixer status packet.
    pub fn on_mixer_status(&mut self, number: u8, name: &str, master: bool, now_ns: i64) {
        let dev = self.device(number, name, now_ns);
        // A mixer always runs its beat clock; it is "playing" whenever it sends beats.
        dev.master = master;
        dev.last_status_ns = Some(now_ns);
        dev.status_playing = master;
    }

    /// Periodic housekeeping: expire silent devices and detect stops without status packets.
    pub fn tick(&mut self, now_ns: i64) -> Vec<RtCommand> {
        self.devices
            .retain(|_, dev| now_ns.saturating_sub(dev.last_seen_ns) <= DEVICE_EXPIRY_NS);
        self.reselect(now_ns)
    }

    fn select(&self, now_ns: i64) -> Option<u8> {
        if self.follow_player != 0 {
            return Some(self.follow_player);
        }
        let playing = |n: &u8| self.devices.get(n).is_some_and(|d| d.is_playing(now_ns));
        // 1. The tempo master, while it is playing.
        if let Some((&n, _)) = self
            .devices
            .iter()
            .find(|(n, d)| d.is_master(now_ns) && playing(n))
        {
            return Some(n);
        }
        // 2. Keep following the current player while it plays (avoids flapping).
        if let Some(n) = self.followed.filter(|n| playing(n)) {
            return Some(n);
        }
        // 3. Any playing player, lowest number first; the mixer only as a last resort.
        self.devices
            .keys()
            .copied()
            .filter(|n| *n != MIXER_DEVICE_NUMBER)
            .find(|n| playing(n))
            .or(self.followed)
    }

    fn reselect(&mut self, now_ns: i64) -> Vec<RtCommand> {
        let next = self.select(now_ns);
        let next_playing =
            next.is_some_and(|n| self.devices.get(&n).is_some_and(|d| d.is_playing(now_ns)));
        let mut out = Vec::new();
        if self.followed_playing && !next_playing {
            out.push(RtCommand::CdjStopped {
                timestamp_ns: now_ns,
            });
        }
        self.followed = next;
        self.followed_playing = next_playing;
        out
    }

    /// Snapshot of all devices for the UI.
    #[must_use]
    pub fn players(&self, now_ns: i64) -> Vec<CdjPlayerInfo> {
        self.devices
            .iter()
            .map(|(&number, dev)| CdjPlayerInfo {
                number,
                name: dev.name.clone(),
                ip: dev.ip.map(|ip| ip.to_string()),
                bpm: dev.bpm.map(|b| (b * 100.0).round() / 100.0),
                pitch_pct: dev.pitch_pct.map(|p| (p * 100.0).round() / 100.0),
                beat_in_bar: dev.beat_in_bar,
                playing: dev.is_playing(now_ns),
                master: dev.is_master(now_ns),
                on_air: dev.has_fresh_status(now_ns) && dev.on_air,
                has_status: dev.has_fresh_status(now_ns),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::packet::{fixtures, parse_beat, parse_status, Packet};
    use super::*;

    const MS: i64 = 1_000_000;

    fn beat(number: u8, bpm_x100: u16, bb: u8) -> BeatPacket {
        match parse_beat(&fixtures::beat(number, bpm_x100, 0x0010_0000, bb)) {
            Some(Packet::Beat(b)) => b,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn status(number: u8, playing: bool, master: bool) -> CdjStatusPacket {
        match parse_status(&fixtures::status(number, playing, master, 12_800, 1)) {
            Some(Packet::CdjStatus(s)) => s,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn beats_of(cmds: &[RtCommand]) -> Vec<u8> {
        cmds.iter()
            .filter_map(|c| match c {
                RtCommand::CdjBeat { beat_in_bar, .. } => Some(*beat_in_bar),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn passive_mode_follows_the_only_playing_player_and_stops_on_silence() {
        let mut t = Tracker::new(0);
        let out = t.on_beat(&beat(2, 12_800, 1), 1_000 * MS);
        assert_eq!(t.followed(), Some(2));
        assert_eq!(beats_of(&out), vec![1]);

        assert!(t.tick(2_000 * MS).is_empty());
        let out = t.tick(3_000 * MS);
        assert!(
            matches!(out.as_slice(), [RtCommand::CdjStopped { .. }]),
            "{out:?}"
        );
        assert!(t.tick(3_500 * MS).is_empty(), "stop is reported once");
    }

    #[test]
    fn follows_the_tempo_master_and_ignores_other_decks() {
        let mut t = Tracker::new(0);
        let now = 1_000 * MS;
        t.on_cdj_status(&status(1, true, false), now);
        t.on_cdj_status(&status(2, true, true), now);
        assert_eq!(t.followed(), Some(2));
        assert!(beats_of(&t.on_beat(&beat(1, 12_800, 1), now + 10 * MS)).is_empty());
        assert_eq!(
            beats_of(&t.on_beat(&beat(2, 12_800, 3), now + 20 * MS)),
            vec![3]
        );

        // Master moves to deck 1: following switches without a stop.
        let out = t.on_cdj_status(&status(2, true, false), now + 200 * MS);
        let out2 = t.on_cdj_status(&status(1, true, true), now + 210 * MS);
        assert!(out.is_empty() && out2.is_empty(), "{out:?} {out2:?}");
        assert_eq!(t.followed(), Some(1));
    }

    #[test]
    fn stopping_the_master_falls_back_to_a_playing_deck_then_stops() {
        let mut t = Tracker::new(0);
        let now = 1_000 * MS;
        t.on_cdj_status(&status(1, true, false), now);
        t.on_cdj_status(&status(2, true, true), now);
        assert_eq!(t.followed(), Some(2));

        // The DJ stops deck 2 (still master): deck 1 keeps the clock running.
        let out = t.on_cdj_status(&status(2, false, true), now + 200 * MS);
        assert!(out.is_empty(), "{out:?}");
        assert_eq!(t.followed(), Some(1));

        // Deck 1 stops too: one stop.
        let out = t.on_cdj_status(&status(1, false, false), now + 400 * MS);
        assert!(
            matches!(out.as_slice(), [RtCommand::CdjStopped { .. }]),
            "{out:?}"
        );
    }

    #[test]
    fn fixed_follow_player_and_self_echo() {
        let mut t = Tracker::new(1);
        t.set_own_identity(
            Some(7),
            &[Ipv4Addr::new(192, 168, 2, 2), Ipv4Addr::new(169, 254, 0, 7)],
        );
        t.on_keep_alive(7, "tactus", Ipv4Addr::new(169, 254, 0, 7), 0);
        t.on_keep_alive(7, "tactus", Ipv4Addr::new(192, 168, 2, 2), 0);
        assert_eq!(
            t.device_count(),
            0,
            "our own keep-alive is ignored from any of our addresses"
        );

        t.on_keep_alive(2, "CDJ-900NXS", Ipv4Addr::new(169, 254, 0, 2), 0);
        t.on_cdj_status(&status(2, true, true), 10 * MS);
        assert!(beats_of(&t.on_beat(&beat(2, 12_800, 1), 20 * MS)).is_empty());
        assert_eq!(beats_of(&t.on_beat(&beat(1, 12_800, 2), 30 * MS)), vec![2]);

        // Another device announcing our number from a different IP is a conflict.
        t.on_keep_alive(7, "rekordbox", Ipv4Addr::new(169, 254, 0, 9), 40 * MS);
        assert_eq!(t.number_conflict(7).as_deref(), Some("rekordbox"));
        assert_eq!(
            t.peer_ips().collect::<Vec<_>>(),
            vec![Ipv4Addr::new(169, 254, 0, 2), Ipv4Addr::new(169, 254, 0, 9)]
        );
    }

    #[test]
    fn players_snapshot_and_expiry() {
        let mut t = Tracker::new(0);
        t.on_keep_alive(1, "CDJ-900NXS", Ipv4Addr::new(169, 254, 0, 1), 0);
        t.on_cdj_status(&status(1, true, true), 0);
        let players = t.players(100 * MS);
        assert_eq!(players.len(), 1);
        let p = &players[0];
        assert_eq!(p.number, 1);
        assert_eq!(p.ip.as_deref(), Some("169.254.0.1"));
        assert_eq!(p.bpm, Some(128.0));
        assert!(p.playing && p.master && p.has_status);

        t.tick(6_000 * MS);
        assert!(t.players(6_000 * MS).is_empty());
    }
}
