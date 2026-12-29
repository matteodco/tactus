//! Pro DJ Link (CDJ) clock source: async UDP listener and optional virtual CDJ.
//!
//! Runs on the `tokio` control plane, never on `rt-sync`. It listens on UDP `50000`
//! (announcements/keep-alives), `50001` (broadcast beat packets) and `50002` (status packets),
//! tracks the devices on the network, picks the player to follow (tempo master by default), and
//! forwards that player's beats as strictly `Copy` [`RtCommand::CdjBeat`] /
//! [`RtCommand::CdjStopped`] values, timestamped on receipt in the engine clock domain.
//!
//! In `cdj_to_link` with `virtual_cdj = true`, it also broadcasts a CDJ keep-alive every 1.5 s
//! (device number from `[cdj] device_number`, default 7) so players send it their status
//! packets (play state, tempo master). It never claims a deck number, sends status, or changes
//! anything on the players. A channel conflict or another device using the same number stops
//! the announcements.

pub mod packet;
pub mod tracker;

use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::time::Duration;

use tactus_protocol::{AppState, CdjConfig, CdjStatus, Direction, RtCommand};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{self, MissedTickBehavior};

use crate::log::{log_info, log_warn};
use packet::{Packet, ANNOUNCE_PORT, BEAT_PORT, STATUS_PORT};
use tracker::Tracker;

/// Name announced by the virtual CDJ.
const VIRTUAL_CDJ_NAME: &str = "tactus";
const KEEP_ALIVE_INTERVAL: Duration = Duration::from_millis(1_500);
const HOUSEKEEPING_INTERVAL: Duration = Duration::from_millis(250);
const BIND_RETRY_INTERVAL: Duration = Duration::from_secs(5);

/// Updates sent from the Pro DJ Link task to the control-plane `StateHub`.
#[derive(Debug, Clone)]
pub enum CdjUpdate {
    /// Beat or stop of the followed player, to forward to `rt-sync`.
    Rt(RtCommand),
    /// Refreshed UI state.
    Status(CdjStatus),
}

/// Spawn the Pro DJ Link task when `[cdj] enabled = true`.
pub fn spawn_prolink(
    config: CdjConfig,
    state_rx: watch::Receiver<AppState>,
    tx: mpsc::Sender<CdjUpdate>,
    shutdown_rx: watch::Receiver<bool>,
) -> Option<JoinHandle<()>> {
    if !config.enabled {
        log_info!("Pro DJ Link listener disabled ([cdj] enabled = false)");
        return None;
    }
    Some(tokio::spawn(run(config, state_rx, tx, shutdown_rx)))
}

/// Current time in the `SyncEngine` clock domain (matches `abl_link`'s clock).
fn engine_now_ns() -> i64 {
    #[cfg(target_os = "linux")]
    {
        crate::clock::now_raw_ns()
    }
    #[cfg(not(target_os = "linux"))]
    {
        #[cfg(target_os = "macos")]
        let clock = libc::CLOCK_UPTIME_RAW;
        #[cfg(not(target_os = "macos"))]
        let clock = libc::CLOCK_MONOTONIC;
        let mut ts = libc::timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        // SAFETY: `ts` is a valid, writable `timespec`.
        unsafe { libc::clock_gettime(clock, &mut ts) };
        #[allow(clippy::unnecessary_cast)]
        let (sec, nsec) = (ts.tv_sec as i64, ts.tv_nsec as i64);
        sec.saturating_mul(1_000_000_000).saturating_add(nsec)
    }
}

/// IPv4 address, broadcast address and MAC of a network interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct IfaceInfo {
    ip: Ipv4Addr,
    broadcast: Ipv4Addr,
    mac: [u8; 6],
}

/// An interface IPv4 `(address, netmask)` pair.
type AddrMask = (Ipv4Addr, Ipv4Addr);

/// Pick the address to announce from the interface's IPv4 `(address, netmask)` pairs: the
/// first one sharing a subnet with a device we hear (a board with both a DHCP and a
/// 169.254.x.x address must speak on the CDJs' subnet), otherwise the first one.
fn pick_address(addrs: &[AddrMask], peers: &[Ipv4Addr]) -> Option<AddrMask> {
    let same_subnet = |(ip, mask): &AddrMask| {
        let (ip, mask) = (u32::from(*ip), u32::from(*mask));
        peers
            .iter()
            .any(|&peer| u32::from(peer) & mask == ip & mask)
    };
    addrs
        .iter()
        .find(|a| same_subnet(a))
        .or_else(|| addrs.first())
        .copied()
}

/// Look up `name` with `getifaddrs(3)`: its IPv4 `(address, netmask)` pairs and its MAC.
fn interface_addrs(name: &str) -> Option<(Vec<AddrMask>, [u8; 6])> {
    let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
    // SAFETY: `getifaddrs` fills `ifap` with a list we free with `freeifaddrs` below.
    if unsafe { libc::getifaddrs(&mut ifap) } != 0 {
        return None;
    }
    let mut addrs: Vec<AddrMask> = Vec::new();
    let mut mac = [0u8; 6];
    let mut cur = ifap;
    while !cur.is_null() {
        // SAFETY: `cur` is a non-null node of the list returned by `getifaddrs`.
        let ifa = unsafe { &*cur };
        cur = ifa.ifa_next;
        if ifa.ifa_name.is_null() || ifa.ifa_addr.is_null() {
            continue;
        }
        // SAFETY: `ifa_name` is a NUL-terminated C string owned by the list.
        let ifname = unsafe { std::ffi::CStr::from_ptr(ifa.ifa_name) };
        if ifname.to_bytes() != name.as_bytes() {
            continue;
        }
        // SAFETY: `ifa_addr` is non-null and points to a `sockaddr` of `sa_family`.
        let family = i32::from(unsafe { (*ifa.ifa_addr).sa_family });
        if family == libc::AF_INET {
            // SAFETY: AF_INET addresses are `sockaddr_in`; netmask has the same family.
            let addr = unsafe { &*ifa.ifa_addr.cast::<libc::sockaddr_in>() };
            let ip = Ipv4Addr::from(u32::from_be(addr.sin_addr.s_addr));
            let mask = if ifa.ifa_netmask.is_null() {
                Ipv4Addr::new(255, 255, 0, 0)
            } else {
                // SAFETY: as above.
                let m = unsafe { &*ifa.ifa_netmask.cast::<libc::sockaddr_in>() };
                Ipv4Addr::from(u32::from_be(m.sin_addr.s_addr))
            };
            addrs.push((ip, mask));
        }
        #[cfg(target_os = "linux")]
        if family == libc::AF_PACKET {
            // SAFETY: AF_PACKET addresses are `sockaddr_ll`.
            let ll = unsafe { &*ifa.ifa_addr.cast::<libc::sockaddr_ll>() };
            if ll.sll_halen as usize >= 6 {
                mac.copy_from_slice(&ll.sll_addr[..6]);
            }
        }
        #[cfg(target_os = "macos")]
        if family == libc::AF_LINK {
            // SAFETY: AF_LINK addresses are `sockaddr_dl`; the link-layer address follows the
            // interface name inside `sdl_data`.
            let dl = unsafe { &*ifa.ifa_addr.cast::<libc::sockaddr_dl>() };
            let start = dl.sdl_nlen as usize;
            if dl.sdl_alen as usize >= 6 && start + 6 <= dl.sdl_data.len() {
                for (i, b) in mac.iter_mut().enumerate() {
                    *b = dl.sdl_data[start + i] as u8;
                }
            }
        }
    }
    // SAFETY: `ifap` came from a successful `getifaddrs`.
    unsafe { libc::freeifaddrs(ifap) };
    (!addrs.is_empty()).then_some((addrs, mac))
}

struct Sockets {
    announce: UdpSocket,
    beat: UdpSocket,
    status: UdpSocket,
}

async fn bind_all() -> io::Result<Sockets> {
    let bind = |port: u16| UdpSocket::bind(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port));
    let announce = bind(ANNOUNCE_PORT).await?;
    announce.set_broadcast(true)?;
    let beat = bind(BEAT_PORT).await?;
    let status = bind(STATUS_PORT).await?;
    Ok(Sockets {
        announce,
        beat,
        status,
    })
}

struct Task {
    config: CdjConfig,
    tracker: Tracker,
    tx: mpsc::Sender<CdjUpdate>,
    direction: Direction,
    iface: Option<IfaceInfo>,
    announcing: bool,
    conflict: Option<String>,
    listening: bool,
    bind_error: Option<String>,
    last_published: Option<CdjStatus>,
}

impl Task {
    fn forward(&self, cmds: Vec<RtCommand>) {
        if self.direction != Direction::CdjToLink {
            return;
        }
        for cmd in cmds {
            if self.tx.try_send(CdjUpdate::Rt(cmd)).is_err() {
                log_warn!("Pro DJ Link: control channel full; dropping {cmd:?}");
            }
        }
    }

    fn apply_state(&mut self, direction: Direction, follow_player: u8) {
        if direction != self.direction {
            self.direction = direction;
            if direction != Direction::CdjToLink {
                // Leaving CDJ mode: a later return starts fresh after a channel conflict.
                self.conflict = None;
            }
        }
        if follow_player != self.config.follow_player {
            self.config.follow_player = follow_player;
            self.tracker.set_follow_player(follow_player);
        }
    }

    fn handle_announce(&mut self, buf: &[u8], src: SocketAddr, now_ns: i64) {
        match packet::parse_announce(buf) {
            Some(Packet::KeepAlive {
                number, name, ip, ..
            }) => self.tracker.on_keep_alive(number, &name, ip, now_ns),
            Some(Packet::ChannelConflict) if self.announcing => {
                let msg = format!(
                    "device number {} is defended by {}; virtual CDJ stopped",
                    self.config.device_number,
                    src.ip()
                );
                log_warn!("Pro DJ Link: {msg}");
                self.conflict = Some(msg);
            }
            _ => {}
        }
    }

    fn handle_beat(&mut self, buf: &[u8], now_ns: i64) {
        if let Some(Packet::Beat(beat)) = packet::parse_beat(buf) {
            let cmds = self.tracker.on_beat(&beat, now_ns);
            self.forward(cmds);
        }
    }

    fn handle_status(&mut self, buf: &[u8], now_ns: i64) {
        match packet::parse_status(buf) {
            Some(Packet::CdjStatus(st)) => {
                let cmds = self.tracker.on_cdj_status(&st, now_ns);
                self.forward(cmds);
            }
            Some(Packet::MixerStatus {
                number,
                name,
                master,
            }) => self.tracker.on_mixer_status(number, &name, master, now_ns),
            _ => {}
        }
    }

    async fn keep_alive(&mut self, sockets: Option<&Sockets>) {
        let number = self.config.device_number;
        let found = interface_addrs(&self.config.interface);
        let own_ips: Vec<Ipv4Addr> = found
            .as_ref()
            .map(|(addrs, _)| addrs.iter().map(|&(ip, _)| ip).collect())
            .unwrap_or_default();
        self.tracker.set_own_identity(Some(number), &own_ips);
        let peers: Vec<Ipv4Addr> = self.tracker.peer_ips().collect();
        self.iface = found.and_then(|(addrs, mac)| {
            let (ip, mask) = pick_address(&addrs, &peers)?;
            Some(IfaceInfo {
                ip,
                broadcast: Ipv4Addr::from(u32::from(ip) | !u32::from(mask)),
                mac,
            })
        });

        if let Some(owner) = self.tracker.number_conflict(number) {
            if self.conflict.is_none() {
                let msg = format!(
                    "device number {number} is already used by {owner}; virtual CDJ stopped"
                );
                log_warn!("Pro DJ Link: {msg}");
                self.conflict = Some(msg);
            }
        }

        let want = self.direction == Direction::CdjToLink
            && self.config.virtual_cdj
            && self.conflict.is_none();
        let (Some(sockets), Some(iface), true) = (sockets, self.iface, want) else {
            if self.announcing {
                log_info!("Pro DJ Link: virtual CDJ announcements stopped");
            }
            self.announcing = false;
            return;
        };
        let peers = u8::try_from(self.tracker.device_count() + 1).unwrap_or(u8::MAX);
        let pkt = packet::build_keep_alive(VIRTUAL_CDJ_NAME, number, iface.mac, iface.ip, peers);
        let dest = SocketAddrV4::new(iface.broadcast, ANNOUNCE_PORT);
        match sockets.announce.send_to(&pkt, dest).await {
            Ok(_) => {
                if !self.announcing {
                    log_info!(
                        "Pro DJ Link: announcing virtual CDJ {number} on {} ({})",
                        self.config.interface,
                        iface.ip
                    );
                }
                self.announcing = true;
            }
            Err(err) => {
                log_warn!("Pro DJ Link: keep-alive to {dest} failed: {err}");
                self.announcing = false;
            }
        }
    }

    fn publish(&mut self, now_ns: i64) {
        let error = self
            .bind_error
            .clone()
            .or_else(|| self.conflict.clone())
            .or_else(|| {
                (self.iface.is_none() && self.direction == Direction::CdjToLink).then(|| {
                    format!(
                        "interface {} has no IPv4 address; connect it to the CDJ network",
                        self.config.interface
                    )
                })
            });
        let status = CdjStatus {
            enabled: true,
            listening: self.listening,
            interface: self.config.interface.clone(),
            interface_ip: self.iface.map(|i| i.ip.to_string()),
            virtual_cdj_active: self.announcing,
            device_number: self.config.device_number,
            follow_player: self.config.follow_player,
            followed: self.tracker.followed(),
            players: self.tracker.players(now_ns),
            error,
        };
        if self.last_published.as_ref() != Some(&status)
            && self.tx.try_send(CdjUpdate::Status(status.clone())).is_ok()
        {
            self.last_published = Some(status);
        }
    }
}

fn settings(state: &AppState) -> (Direction, u8) {
    (state.telemetry.direction, state.cdj.follow_player)
}

async fn recv_opt(sock: Option<&UdpSocket>, buf: &mut [u8]) -> io::Result<(usize, SocketAddr)> {
    match sock {
        Some(s) => s.recv_from(buf).await,
        None => std::future::pending().await,
    }
}

async fn run(
    config: CdjConfig,
    mut state_rx: watch::Receiver<AppState>,
    tx: mpsc::Sender<CdjUpdate>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut task = Task {
        tracker: Tracker::new(config.follow_player),
        config,
        tx,
        direction: Direction::LinkToMidi,
        iface: None,
        announcing: false,
        conflict: None,
        listening: false,
        bind_error: None,
        last_published: None,
    };
    let (direction, follow) = settings(&state_rx.borrow_and_update());
    task.apply_state(direction, follow);

    let mut sockets: Option<Sockets> = None;
    let mut bind_retry = time::interval(BIND_RETRY_INTERVAL);
    let mut keep_alive = time::interval(KEEP_ALIVE_INTERVAL);
    keep_alive.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut housekeeping = time::interval(HOUSEKEEPING_INTERVAL);
    housekeeping.set_missed_tick_behavior(MissedTickBehavior::Skip);

    let mut announce_buf = [0u8; 1_500];
    let mut beat_buf = [0u8; 1_500];
    let mut status_buf = [0u8; 1_500];

    loop {
        tokio::select! {
            res = shutdown_rx.changed() => {
                if res.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            _ = bind_retry.tick(), if sockets.is_none() => {
                match bind_all().await {
                    Ok(s) => {
                        log_info!(
                            "Pro DJ Link: listening on UDP {ANNOUNCE_PORT}-{STATUS_PORT} (interface {})",
                            task.config.interface
                        );
                        sockets = Some(s);
                        task.listening = true;
                        task.bind_error = None;
                    }
                    Err(err) => {
                        let msg = format!("cannot bind Pro DJ Link ports: {err}");
                        if task.bind_error.as_deref() != Some(msg.as_str()) {
                            log_warn!("Pro DJ Link: {msg}");
                        }
                        task.bind_error = Some(msg);
                    }
                }
            }
            res = recv_opt(sockets.as_ref().map(|s| &s.beat), &mut beat_buf) => {
                let now = engine_now_ns();
                if let Ok((n, _)) = res {
                    task.handle_beat(&beat_buf[..n], now);
                }
            }
            res = recv_opt(sockets.as_ref().map(|s| &s.status), &mut status_buf) => {
                let now = engine_now_ns();
                if let Ok((n, _)) = res {
                    task.handle_status(&status_buf[..n], now);
                }
            }
            res = recv_opt(sockets.as_ref().map(|s| &s.announce), &mut announce_buf) => {
                let now = engine_now_ns();
                if let Ok((n, src)) = res {
                    task.handle_announce(&announce_buf[..n], src, now);
                }
            }
            _ = keep_alive.tick() => {
                task.keep_alive(sockets.as_ref()).await;
            }
            _ = housekeeping.tick() => {
                let now = engine_now_ns();
                let cmds = task.tracker.tick(now);
                task.forward(cmds);
                task.publish(now);
            }
            res = state_rx.changed() => {
                if res.is_err() {
                    break;
                }
                let (direction, follow) = settings(&state_rx.borrow_and_update());
                task.apply_state(direction, follow);
            }
        }
    }
    log_info!("Pro DJ Link task stopped");
}

#[cfg(test)]
mod tests {
    use super::pick_address;
    use std::net::Ipv4Addr;

    #[test]
    fn announces_on_the_cdjs_subnet() {
        let dhcp = (
            Ipv4Addr::new(192, 168, 2, 2),
            Ipv4Addr::new(255, 255, 255, 0),
        );
        let ll = (
            Ipv4Addr::new(169, 254, 116, 238),
            Ipv4Addr::new(255, 255, 0, 0),
        );
        let addrs = [dhcp, ll];
        let cdj_ll = [Ipv4Addr::new(169, 254, 133, 153)];
        let cdj_dhcp = [Ipv4Addr::new(192, 168, 2, 3)];
        assert_eq!(pick_address(&addrs, &cdj_ll), Some(ll));
        assert_eq!(pick_address(&addrs, &cdj_dhcp), Some(dhcp));
        assert_eq!(pick_address(&addrs, &[]), Some(dhcp), "no peers: first");
        assert_eq!(pick_address(&[], &cdj_ll), None);
    }
}
