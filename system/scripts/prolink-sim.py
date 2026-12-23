#!/usr/bin/env python3
"""Simulate Pro DJ Link CDJs on a LAN, for testing tac•tus `cdj_to_link` without decks.

Sends, from the given local IPv4 address:
  * keep-alives for each player every 2 s (broadcast, UDP 50000);
  * beat packets for each playing player on every beat (broadcast, UDP 50001);
  * CDJ status packets every 200 ms (unicast, UDP 50002) to every other device that announced
    itself with a keep-alive, such as a tac•tus virtual CDJ.

Packet layouts follow Deep Symmetry's "DJ Link Ecosystem Analysis" (nexus-generation players).
Only for testing on your own network: never run it on a network with real DJ equipment in use.

Example (Mac sharing its Ethernet with the Pi on 192.168.2.0/24):
    python3 system/scripts/prolink-sim.py --ip 192.168.2.1

Commands (stdin):  play N | stop N | bpm N 126.5 | pitch N 2.5 | master N | cue N
                   (cue N jumps deck N to beat 1 mid-bar) | status | quit
"""

import argparse
import ipaddress
import socket
import struct
import sys
import threading
import time

MAGIC = b"Qspt1WmJOL"
ANNOUNCE_PORT, BEAT_PORT, STATUS_PORT = 50000, 50001, 50002
PITCH_NORMAL = 0x100000


class Player:
    def __init__(self, number, bpm):
        self.number = number
        self.name = "CDJ-900NXS"
        self.track_bpm = bpm
        self.pitch_pct = 0.0
        self.playing = False
        self.master = number == 1
        self.beat = 1
        self.next_beat_at = 0.0

    @property
    def pitch_raw(self):
        return int(round(PITCH_NORMAL * (1 + self.pitch_pct / 100.0)))

    @property
    def effective_bpm(self):
        return self.track_bpm * (1 + self.pitch_pct / 100.0)

    @property
    def beat_in_bar(self):
        return (self.beat - 1) % 4 + 1


def header(kind, name, number, length, name_at=0x0B):
    buf = bytearray(length)
    buf[0:10] = MAGIC
    buf[0x0A] = kind
    raw = name.encode()[:20]
    buf[name_at:name_at + len(raw)] = raw
    if name_at == 0x0B:
        buf[0x1F] = 0x01
        buf[0x21] = number
    return buf


def keep_alive(p, ip, mac, peers):
    buf = header(0x06, p.name, p.number, 0x36, name_at=0x0C)
    buf[0x20], buf[0x21] = 0x01, 0x02
    struct.pack_into(">H", buf, 0x22, 0x36)
    buf[0x24], buf[0x25] = p.number, 0x01
    buf[0x26:0x2C] = mac
    buf[0x2C:0x30] = ipaddress.IPv4Address(ip).packed
    buf[0x30] = peers
    buf[0x34] = 0x01
    return bytes(buf)


def beat_packet(p):
    buf = header(0x28, p.name, p.number, 0x60)
    struct.pack_into(">H", buf, 0x22, 0x3C)
    period_ms = int(60000 / p.track_bpm)
    for i, beats in enumerate((1, 2, 4 - p.beat_in_bar + 1, 4, 8 - p.beat_in_bar + 1, 8)):
        struct.pack_into(">I", buf, 0x24 + 4 * i, period_ms * beats)
    buf[0x3C:0x54] = b"\xff" * 0x18
    struct.pack_into(">I", buf, 0x54, p.pitch_raw)
    struct.pack_into(">H", buf, 0x5A, int(round(p.track_bpm * 100)))
    buf[0x5C] = p.beat_in_bar
    buf[0x5F] = p.number
    return bytes(buf)


def status_packet(p, counter):
    buf = header(0x0A, p.name, p.number, 0xD4)
    buf[0x20] = 0x03
    struct.pack_into(">H", buf, 0x22, 0xB0)
    buf[0x24] = p.number
    buf[0x27] = 0x01 if p.playing else 0x00
    buf[0x28], buf[0x29], buf[0x2A] = p.number, 0x03, 0x01  # own USB, rekordbox track
    buf[0x7B] = 0x03 if p.playing else 0x05
    buf[0x7C:0x80] = b"1.40"
    flags = 0x84 | (0x40 if p.playing else 0) | (0x20 if p.master else 0)
    buf[0x89] = flags
    buf[0x8B] = 0x7A if p.playing else 0x7E
    struct.pack_into(">I", buf, 0x8C, p.pitch_raw)
    struct.pack_into(">H", buf, 0x90, 0x8000)
    struct.pack_into(">H", buf, 0x92, int(round(p.track_bpm * 100)))
    struct.pack_into(">I", buf, 0x98, p.pitch_raw if p.playing else 0)
    buf[0x9D] = 0x0D if p.playing else 0x01
    buf[0x9E] = 0x01 if p.master else 0x00
    buf[0x9F] = 0xFF
    struct.pack_into(">I", buf, 0xA0, p.beat)
    struct.pack_into(">H", buf, 0xA4, 0x01FF)
    buf[0xA6] = p.beat_in_bar
    struct.pack_into(">I", buf, 0xC0, p.pitch_raw)
    struct.pack_into(">I", buf, 0xC8, counter)
    buf[0xCC] = 0x0F
    return bytes(buf)


class Sim:
    def __init__(self, ip, broadcast, players, bpm):
        self.ip = ip
        self.broadcast = broadcast
        self.players = {n: Player(n, bpm) for n in range(1, players + 1)}
        self.listeners = {}  # (number, ip) -> (name, last_seen)
        self.lock = threading.Lock()
        self.stop = threading.Event()
        self.counter = 0
        self.tx = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.tx.setsockopt(socket.SOL_SOCKET, socket.SO_BROADCAST, 1)
        self.tx.bind((ip, 0))
        self.rx = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.rx.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        self.rx.bind(("", ANNOUNCE_PORT))
        self.rx.settimeout(0.5)
        self.mac = bytes([0x02, 0x00, 0x00, 0x00, 0x00, 0x00])

    def send(self, data, addr):
        try:
            self.tx.sendto(data, addr)
        except OSError as err:
            print(f"send to {addr} failed: {err}", file=sys.stderr)

    def listen(self):
        while not self.stop.is_set():
            try:
                data, (src, _port) = self.rx.recvfrom(1500)
            except socket.timeout:
                continue
            if len(data) < 0x30 or data[:10] != MAGIC or data[0x0A] != 0x06:
                continue
            number = data[0x24]
            ip = str(ipaddress.IPv4Address(data[0x2C:0x30]))
            name = data[0x0C:0x20].split(b"\0")[0].decode(errors="replace")
            if ip == self.ip:
                continue
            with self.lock:
                if (number, ip) not in self.listeners:
                    print(f"\n[sim] device {number} '{name}' announced from {ip}; sending it status")
                self.listeners[(number, ip)] = (name, time.monotonic())

    def run(self):
        threading.Thread(target=self.listen, daemon=True).start()
        next_keep_alive = next_status = 0.0
        while not self.stop.is_set():
            now = time.monotonic()
            with self.lock:
                for p in self.players.values():
                    if p.playing and now >= p.next_beat_at:
                        self.send(beat_packet(p), (self.broadcast, BEAT_PORT))
                        p.beat += 1
                        p.next_beat_at += 60.0 / p.effective_bpm
                        if p.next_beat_at < now:
                            p.next_beat_at = now + 60.0 / p.effective_bpm
                if now >= next_keep_alive:
                    next_keep_alive = now + 2.0
                    peers = len(self.players) + len(self.listeners)
                    for p in self.players.values():
                        self.send(keep_alive(p, self.ip, self.mac[:5] + bytes([p.number]), peers),
                                  (self.broadcast, ANNOUNCE_PORT))
                    stale = [k for k, (_, seen) in self.listeners.items() if now - seen > 5.0]
                    for k in stale:
                        print(f"\n[sim] device {k[0]} at {k[1]} went away")
                        del self.listeners[k]
                if now >= next_status:
                    next_status = now + 0.2
                    for p in self.players.values():
                        self.counter += 1
                        pkt = status_packet(p, self.counter)
                        for (_, ip) in self.listeners:
                            self.send(pkt, (ip, STATUS_PORT))
            time.sleep(0.0005)

    def command(self, line):
        parts = line.split()
        if not parts:
            return True
        cmd, args = parts[0].lower(), parts[1:]
        if cmd in ("quit", "exit", "q"):
            return False
        with self.lock:
            if cmd == "status":
                for p in self.players.values():
                    print(f"  deck {p.number}: {'PLAY' if p.playing else 'stop'} "
                          f"{p.effective_bpm:.2f} BPM ({p.pitch_pct:+.2f}%) beat {p.beat} "
                          f"[{p.beat_in_bar}/4]{' MASTER' if p.master else ''}")
                for (n, ip), (name, _) in self.listeners.items():
                    print(f"  listener {n} '{name}' at {ip}")
                return True
            try:
                p = self.players[int(args[0])]
            except (IndexError, ValueError, KeyError):
                print("deck number required, e.g. 'play 1'")
                return True
            if cmd == "play":
                p.playing = True
                p.next_beat_at = time.monotonic()
            elif cmd == "stop":
                p.playing = False
            elif cmd == "bpm" and len(args) > 1:
                p.track_bpm = float(args[1])
            elif cmd == "pitch" and len(args) > 1:
                p.pitch_pct = float(args[1])
            elif cmd == "master":
                for other in self.players.values():
                    other.master = other is p
            elif cmd == "cue":
                # Jump to the start of a bar half-way between beats (like a hot cue).
                p.beat = ((p.beat - 1) // 4 + 1) * 4 + 1
                p.next_beat_at = time.monotonic() + 30.0 / p.effective_bpm
            else:
                print("unknown command")
        return True


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--ip", required=True, help="local IPv4 address on the test network")
    ap.add_argument("--broadcast", help="broadcast address (default: the /24 of --ip)")
    ap.add_argument("--players", type=int, default=2, choices=range(1, 5))
    ap.add_argument("--bpm", type=float, default=128.0)
    args = ap.parse_args()
    broadcast = args.broadcast or str(ipaddress.IPv4Network(f"{args.ip}/24", strict=False).broadcast_address)

    sim = Sim(args.ip, broadcast, args.players, args.bpm)
    threading.Thread(target=sim.run, daemon=True).start()
    print(f"[sim] {args.players} deck(s) at {args.bpm} BPM from {args.ip} (broadcast {broadcast}). "
          "Type 'play 1', 'status', 'quit'.")
    try:
        for line in sys.stdin:
            if not sim.command(line):
                break
    except KeyboardInterrupt:
        pass
    sim.stop.set()


if __name__ == "__main__":
    main()
