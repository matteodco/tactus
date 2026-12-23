//! Pro DJ Link packet parsing and keep-alive construction.
//!
//! Layouts follow Deep Symmetry's "DJ Link Ecosystem Analysis"
//! (<https://djl-analysis.deepsymmetry.org/>). All multi-byte fields are big-endian. Every
//! packet starts with the 10-byte magic `"Qspt1WmJOL"` followed by a type byte at `0x0a`.
//! Packets on ports `50001`/`50002` carry the device name at `0x0b..0x1f` and the device number
//! at `0x21`; packets on port `50000` carry the name at `0x0c..0x20`.

use std::net::Ipv4Addr;

/// Packet magic shared by all Pro DJ Link packets.
pub const MAGIC: [u8; 10] = *b"Qspt1WmJOL";
/// Port 50000: device announcements, number claims and keep-alives.
pub const ANNOUNCE_PORT: u16 = 50_000;
/// Port 50001: beat packets (broadcast) and sync control.
pub const BEAT_PORT: u16 = 50_001;
/// Port 50002: status packets (unicast to devices that announced themselves).
pub const STATUS_PORT: u16 = 50_002;

/// Device number used by DJM mixers.
pub const MIXER_DEVICE_NUMBER: u8 = 0x21;

const TYPE_OFFSET: usize = 0x0a;
const KEEP_ALIVE_LEN: usize = 0x36;
const NAME_LEN: usize = 20;
/// Pitch field value meaning "0 %" (multiplier `1.0`).
const PITCH_NORMAL: f64 = 1_048_576.0; // 0x0010_0000

/// A decoded Pro DJ Link packet relevant to clock following.
#[derive(Debug, Clone, PartialEq)]
pub enum Packet {
    /// Port 50000 keep-alive (type `0x06`).
    KeepAlive {
        /// Device number.
        number: u8,
        /// Device name.
        name: String,
        /// Device MAC address.
        mac: [u8; 6],
        /// Device IPv4 address.
        ip: Ipv4Addr,
    },
    /// Port 50000 channel conflict (type `0x08`): another device defends our number.
    ChannelConflict,
    /// Port 50001 beat packet (type `0x28`).
    Beat(BeatPacket),
    /// Port 50002 CDJ status (type `0x0a`).
    CdjStatus(CdjStatusPacket),
    /// Port 50002 mixer status (type `0x29`).
    MixerStatus {
        /// Device number (normally `0x21`).
        number: u8,
        /// Device name.
        name: String,
        /// Whether the mixer is tempo master.
        master: bool,
    },
}

/// Port 50001 beat packet.
#[derive(Debug, Clone, PartialEq)]
pub struct BeatPacket {
    /// Sender device number.
    pub number: u8,
    /// Sender device name.
    pub name: String,
    /// Track BPM × 100 (at 0 % pitch).
    pub bpm_x100: u16,
    /// Raw pitch field (`0x0010_0000` = 0 %).
    pub pitch_raw: u32,
    /// Beat within the bar (`1..=4`).
    pub beat_in_bar: u8,
    /// Milliseconds until the next beat at 0 % pitch (`u32::MAX` = track ends first).
    pub next_beat_ms: u32,
}

impl BeatPacket {
    /// Effective playback tempo (track BPM × pitch multiplier).
    #[must_use]
    pub fn effective_bpm(&self) -> f64 {
        f64::from(self.bpm_x100) / 100.0 * pitch_multiplier(self.pitch_raw)
    }
}

/// Port 50002 CDJ status packet (fields used for clock following and display).
#[derive(Debug, Clone, PartialEq)]
pub struct CdjStatusPacket {
    /// Sender device number.
    pub number: u8,
    /// Sender device name.
    pub name: String,
    /// Whether the player is playing.
    pub playing: bool,
    /// Whether the player is tempo master.
    pub master: bool,
    /// Whether Sync is engaged.
    pub synced: bool,
    /// Whether the player's channel is on air (requires a DJM).
    pub on_air: bool,
    /// Track BPM × 100 at 0 % pitch, when a track with a beat grid is loaded.
    pub bpm_x100: Option<u16>,
    /// Effective pitch field (`0x0010_0000` = 0 %).
    pub pitch_raw: u32,
    /// Beat counter within the track, when reported (nexus players and newer).
    pub beat: Option<u32>,
    /// Beat within the bar (`1..=4`), when reported.
    pub beat_in_bar: Option<u8>,
}

impl CdjStatusPacket {
    /// Effective playback tempo, when the player reports a track BPM.
    #[must_use]
    pub fn effective_bpm(&self) -> Option<f64> {
        self.bpm_x100
            .map(|bpm| f64::from(bpm) / 100.0 * pitch_multiplier(self.pitch_raw))
    }
}

/// Convert a raw pitch field to a tempo multiplier (`0x0010_0000` → `1.0`).
#[must_use]
pub fn pitch_multiplier(raw: u32) -> f64 {
    f64::from(raw & 0x00ff_ffff) / PITCH_NORMAL
}

/// Convert a raw pitch field to a signed percentage.
#[must_use]
pub fn pitch_percent(raw: u32) -> f64 {
    (pitch_multiplier(raw) - 1.0) * 100.0
}

fn be_u16(buf: &[u8], off: usize) -> Option<u16> {
    buf.get(off..off + 2)
        .map(|b| u16::from_be_bytes([b[0], b[1]]))
}

fn be_u32(buf: &[u8], off: usize) -> Option<u32> {
    buf.get(off..off + 4)
        .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

fn name_at(buf: &[u8], off: usize) -> String {
    let raw = buf.get(off..off + NAME_LEN).unwrap_or_default();
    let end = raw.iter().position(|&b| b == 0).unwrap_or(raw.len());
    String::from_utf8_lossy(&raw[..end]).trim().to_string()
}

fn has_magic(buf: &[u8]) -> bool {
    buf.len() > TYPE_OFFSET && buf[..MAGIC.len()] == MAGIC
}

/// Parse a datagram received on port 50000.
#[must_use]
pub fn parse_announce(buf: &[u8]) -> Option<Packet> {
    if !has_magic(buf) {
        return None;
    }
    match buf[TYPE_OFFSET] {
        0x06 if buf.len() >= 0x30 => {
            let mut mac = [0u8; 6];
            mac.copy_from_slice(&buf[0x26..0x2c]);
            Some(Packet::KeepAlive {
                number: buf[0x24],
                name: name_at(buf, 0x0c),
                mac,
                ip: Ipv4Addr::new(buf[0x2c], buf[0x2d], buf[0x2e], buf[0x2f]),
            })
        }
        0x08 => Some(Packet::ChannelConflict),
        _ => None,
    }
}

/// Parse a datagram received on port 50001.
#[must_use]
pub fn parse_beat(buf: &[u8]) -> Option<Packet> {
    if !has_magic(buf) || buf[TYPE_OFFSET] != 0x28 || buf.len() < 0x60 {
        return None;
    }
    let beat_in_bar = buf[0x5c];
    if !(1..=4).contains(&beat_in_bar) {
        return None;
    }
    Some(Packet::Beat(BeatPacket {
        number: buf[0x21],
        name: name_at(buf, 0x0b),
        bpm_x100: be_u16(buf, 0x5a)?,
        pitch_raw: be_u32(buf, 0x54)?,
        beat_in_bar,
        next_beat_ms: be_u32(buf, 0x24)?,
    }))
}

/// Parse a datagram received on port 50002.
#[must_use]
pub fn parse_status(buf: &[u8]) -> Option<Packet> {
    if !has_magic(buf) {
        return None;
    }
    match buf[TYPE_OFFSET] {
        0x0a if buf.len() >= 0xd0 => {
            let flags = buf[0x89];
            let p1 = buf[0x7b];
            let p2 = buf[0x8b];
            // Nexus and newer players report play state in the flags byte; older players
            // always send `00` there and report it in P2 (`6a` playing, `6e` stopped).
            let playing = if flags != 0 {
                flags & 0x40 != 0
            } else {
                p2 == 0x6a || matches!(p1, 0x03 | 0x04)
            };
            let bpm = be_u16(buf, 0x92)?;
            let beat = be_u32(buf, 0xa0)?;
            let beat_in_bar = buf[0xa6];
            Some(Packet::CdjStatus(CdjStatusPacket {
                number: buf[0x21],
                name: name_at(buf, 0x0b),
                playing,
                master: flags & 0x20 != 0,
                synced: flags & 0x10 != 0,
                on_air: flags & 0x08 != 0,
                bpm_x100: (bpm != 0xffff && bpm != 0).then_some(bpm),
                pitch_raw: be_u32(buf, 0x8c)?,
                beat: (beat != u32::MAX).then_some(beat),
                beat_in_bar: (1..=4).contains(&beat_in_bar).then_some(beat_in_bar),
            }))
        }
        0x29 if buf.len() >= 0x28 => Some(Packet::MixerStatus {
            number: buf[0x21],
            name: name_at(buf, 0x0b),
            master: buf[0x27] & 0x20 != 0,
        }),
        _ => None,
    }
}

/// Build a CDJ-style keep-alive announcing `name`/`number` at `mac`/`ip` (port 50000).
///
/// `peers` is the number of devices on the network including this one.
#[must_use]
pub fn build_keep_alive(
    name: &str,
    number: u8,
    mac: [u8; 6],
    ip: Ipv4Addr,
    peers: u8,
) -> [u8; KEEP_ALIVE_LEN] {
    let mut pkt = [0u8; KEEP_ALIVE_LEN];
    pkt[..MAGIC.len()].copy_from_slice(&MAGIC);
    pkt[TYPE_OFFSET] = 0x06;
    let name_bytes = name.as_bytes();
    let n = name_bytes.len().min(NAME_LEN);
    pkt[0x0c..0x0c + n].copy_from_slice(&name_bytes[..n]);
    pkt[0x20] = 0x01;
    pkt[0x21] = 0x02;
    pkt[0x22..0x24].copy_from_slice(&(KEEP_ALIVE_LEN as u16).to_be_bytes());
    pkt[0x24] = number;
    pkt[0x25] = 0x01;
    pkt[0x26..0x2c].copy_from_slice(&mac);
    pkt[0x2c..0x30].copy_from_slice(&ip.octets());
    pkt[0x30] = peers.max(1);
    pkt[0x34] = 0x01; // device type: CDJ
    pkt[0x35] = 0x00; // standard (non CDJ-3000) variant
    pkt
}

#[cfg(test)]
pub mod fixtures {
    //! Synthetic packets matching the documented layouts (shared with the tracker tests).

    use super::MAGIC;

    fn header(buf: &mut [u8], kind: u8, name: &str, number: u8) {
        buf[..MAGIC.len()].copy_from_slice(&MAGIC);
        buf[0x0a] = kind;
        buf[0x0b..0x0b + name.len()].copy_from_slice(name.as_bytes());
        buf[0x1f] = 0x01;
        buf[0x21] = number;
    }

    /// Beat packet from `number` at `bpm_x100`, `pitch_raw`, `beat_in_bar`.
    pub fn beat(number: u8, bpm_x100: u16, pitch_raw: u32, beat_in_bar: u8) -> Vec<u8> {
        let mut buf = vec![0u8; 0x60];
        header(&mut buf, 0x28, "CDJ-900NXS", number);
        buf[0x22..0x24].copy_from_slice(&0x003cu16.to_be_bytes());
        buf[0x24..0x28].copy_from_slice(&468u32.to_be_bytes());
        buf[0x3c..0x54].fill(0xff);
        buf[0x54..0x58].copy_from_slice(&pitch_raw.to_be_bytes());
        buf[0x5a..0x5c].copy_from_slice(&bpm_x100.to_be_bytes());
        buf[0x5c] = beat_in_bar;
        buf[0x5f] = number;
        buf
    }

    /// Nexus-length (`0xd4`) CDJ status packet.
    pub fn status(number: u8, playing: bool, master: bool, bpm_x100: u16, beat: u32) -> Vec<u8> {
        let mut buf = vec![0u8; 0xd4];
        header(&mut buf, 0x0a, "CDJ-900NXS", number);
        buf[0x20] = 0x03;
        buf[0x22..0x24].copy_from_slice(&0x00b0u16.to_be_bytes());
        buf[0x24] = number;
        buf[0x7b] = if playing { 0x03 } else { 0x05 };
        let mut flags = 0x84u8;
        if playing {
            flags |= 0x40;
        }
        if master {
            flags |= 0x20;
        }
        buf[0x89] = flags;
        buf[0x8b] = if playing { 0x7a } else { 0x7e };
        buf[0x8c..0x90].copy_from_slice(&0x0010_0000u32.to_be_bytes());
        buf[0x90..0x92].copy_from_slice(&0x8000u16.to_be_bytes());
        buf[0x92..0x94].copy_from_slice(&bpm_x100.to_be_bytes());
        buf[0xa0..0xa4].copy_from_slice(&beat.to_be_bytes());
        buf[0xa6] = ((beat.saturating_sub(1)) % 4 + 1) as u8;
        buf[0xcc] = 0x0f;
        buf
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_beat_packet_and_effective_bpm() {
        // +2.5 % pitch: 0x100000 * 1.025 = 0x106666.
        let buf = fixtures::beat(2, 12_800, 0x0010_6666, 3);
        let Some(Packet::Beat(beat)) = parse_beat(&buf) else {
            panic!("beat packet not parsed");
        };
        assert_eq!(beat.number, 2);
        assert_eq!(beat.name, "CDJ-900NXS");
        assert_eq!(beat.beat_in_bar, 3);
        assert_eq!(beat.next_beat_ms, 468);
        assert!((beat.effective_bpm() - 131.2).abs() < 0.001);
        assert!((pitch_percent(beat.pitch_raw) - 2.5).abs() < 0.001);
    }

    #[test]
    fn rejects_malformed_packets() {
        let mut buf = fixtures::beat(1, 12_000, 0x0010_0000, 1);
        assert!(parse_beat(&buf[..0x50]).is_none(), "short packet");
        buf[0x5c] = 7;
        assert!(parse_beat(&buf).is_none(), "beat in bar out of range");
        buf[0] = b'X';
        assert!(parse_beat(&buf).is_none(), "bad magic");
        assert!(parse_status(&[]).is_none());
        assert!(parse_announce(b"Qspt1WmJOL").is_none());
    }

    #[test]
    fn parses_cdj_status_flags() {
        let buf = fixtures::status(1, true, true, 12_400, 17);
        let Some(Packet::CdjStatus(st)) = parse_status(&buf) else {
            panic!("status not parsed");
        };
        assert_eq!(st.number, 1);
        assert!(st.playing && st.master && !st.on_air && !st.synced);
        assert_eq!(st.effective_bpm(), Some(124.0));
        assert_eq!(st.beat, Some(17));
        assert_eq!(st.beat_in_bar, Some(1));

        let stopped = fixtures::status(2, false, false, 0xffff, u32::MAX);
        let Some(Packet::CdjStatus(st)) = parse_status(&stopped) else {
            panic!("status not parsed");
        };
        assert!(!st.playing && !st.master);
        assert_eq!(st.effective_bpm(), None);
        assert_eq!(st.beat, None);
    }

    #[test]
    fn keep_alive_round_trips() {
        let mac = [0xb8, 0x27, 0xeb, 0x01, 0x02, 0x03];
        let ip = Ipv4Addr::new(169, 254, 10, 2);
        let pkt = build_keep_alive("tactus", 7, mac, ip, 3);
        assert_eq!(pkt.len(), 0x36);
        assert_eq!(&pkt[..10], b"Qspt1WmJOL");
        assert_eq!(pkt[0x0a], 0x06);
        assert_eq!(&pkt[0x22..0x24], &[0x00, 0x36]);
        assert_eq!(
            parse_announce(&pkt),
            Some(Packet::KeepAlive {
                number: 7,
                name: "tactus".to_string(),
                mac,
                ip,
            })
        );
    }
}
