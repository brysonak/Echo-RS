// Contains code modified from nevr-server-rs (Apache-2.0). See NOTICE.

//! Per-peer UDP transport: packet crypto, the reliable and mailbox channels,
//! acknowledgement, retransmission and fragmentation.
//!
//! Wire layout of one datagram:
//! `[MAC][seq u64][AES-256-CBC([header u64][body])]`. The IV is never sent:
//! both ends draw it from a Keccak PRNG seeded with the session's random key,
//! one IV per sequence number (including numbers the sender skipped).
//!
//! The primitives (packet crypto, header bits, message codec) are in
//! `crate::wire`.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::time::{Duration, Instant};

use crate::wire::codec::{DecodedMessage, MessageDecoder, MessageEncoder};
use crate::wire::crypto::{self, IvGenerator, SessionKeys, WireConfig};
use crate::wire::header::{PacketHeader, checksum};

/// Frame numbers wrap on a 1023-entry ring (0x3ff is "none").
pub const FRAME_RING: u16 = 1023;
/// Unacked reliable frames allowed in flight.
const WINDOW: u16 = 511;
/// A mailbox frame this little behind the last one taken is a late or
/// repeated one and is dropped; any other frame is taken, however far ahead.
const MB_STALE: u16 = 64;
/// A mailbox frame up to this many frames ahead of the one expected is
/// held for the missing ones (`Transport::mb_held`)...
const MB_HOLD_AHEAD: u16 = 2;
/// ...this long at most: packets reordered on the way come within a
/// millisecond or two of each other; a client frame is 8-14 ms.
const MB_HOLD: Duration = Duration::from_millis(6);
/// Client receive buffer is 1264 bytes; leave room for MAC(32), seq, padding,
/// header and the fragment index words.
pub const MAX_CHUNK: usize = 1264 - 32 - 8 - 16 - 8 - 4;
/// Our broadcaster id in outbound headers.
const OUR_SRCID: u8 = 0xef;
/// Reliable dst word.
pub const RELIABLE_DST: u64 = u64::MAX;
/// A reliable packet unacked this long means the peer is gone.
const RTT_SAMPLES: usize = 32;
const ACK_TIMEOUT: Duration = Duration::from_secs(15);
/// Inbound IVs remembered for reordered packets.
const IV_MEMORY: usize = 512;
/// Fragmented frames being put together at once, per peer.
const MAX_PARTIAL_FRAMES: usize = 64;
/// Largest forward sequence jump accepted (bounds PRNG work per packet).
const MAX_SEQ_JUMP: u64 = 8192;

pub struct SessionCrypto {
    pub out_flags: u64,
    pub out_aes: [u8; 32],
    pub out_mac: [u8; 32],
    pub out_rnd: [u8; 32],
    pub out_seq: u64,
    pub in_flags: u64,
    pub in_aes: [u8; 32],
    pub in_mac: [u8; 32],
    pub in_rnd: [u8; 32],
    pub in_seq: u64,
}

struct Outbound {
    wire: WireConfig,
    keys: SessionKeys,
    prng: IvGenerator,
    seq: u64,
}

struct Inbound {
    wire: WireConfig,
    keys: SessionKeys,
    prng: IvGenerator,
    init_seq: u64,
    /// PRNG index of the next IV to draw.
    drawn: u64,
    ivs: VecDeque<(u64, [u8; 16])>,
}

impl Inbound {
    fn iv_for(&mut self, seq: u64) -> Option<[u8; 16]> {
        let idx = seq.wrapping_sub(self.init_seq);
        if idx >= self.drawn {
            if idx - self.drawn > MAX_SEQ_JUMP {
                return None;
            }
            while self.drawn <= idx {
                let iv = self.prng.next_iv();
                self.ivs.push_back((self.drawn, iv));
                if self.ivs.len() > IV_MEMORY {
                    self.ivs.pop_front();
                }
                self.drawn += 1;
            }
        }
        self.ivs.iter().rev().find(|(i, _)| *i == idx).map(|(_, iv)| *iv)
    }
}

/// Check whether `packet` was MACed with these inbound keys (peer claim).
pub fn mac_matches(flags: u64, mac: &[u8; 32], packet: &[u8]) -> bool {
    let wire = WireConfig::from_flags(flags);
    let keys = SessionKeys::new([0; 32], *mac);
    crypto::authenticate(&wire, &keys, packet).is_some()
}

struct Retained {
    frame: u16,
    plain: Vec<u8>,
    sent: Instant,
    first: Instant,
}

#[derive(Default)]
pub struct Received {
    /// Messages from the reliable channel, in order.
    pub reliable: Vec<DecodedMessage>,
    /// Messages from the mailbox channel.
    pub mailbox: Vec<DecodedMessage>,
}

pub struct Transport {
    out: Outbound,
    inb: Inbound,
    rel_enc: MessageEncoder,
    mb_enc: MessageEncoder,
    rel_encoded: bool,
    mb_encoded: bool,
    rel_ece_pending: bool,
    mb_ece_pending: bool,
    rel_dec: MessageDecoder,
    mb_dec: MessageDecoder,
    /// Next outbound frame per channel.
    rel_next: u16,
    mb_next: u16,
    /// Next expected inbound frame per channel (= our reliack / mailack).
    rel_expect: u16,
    mb_expect: u16,
    /// Peer's ack of our reliable frames (next frame it expects).
    rel_acked: u16,
    retained: VecDeque<Retained>,
    /// When each outbound mailbox frame left, for round-trip timing.
    mb_sent: Vec<Option<Instant>>,
    /// Peer's last mailack (next mailbox frame it expects from us).
    last_mailack: u16,
    /// Round trips (µs): our mailbox frame out, the peer's mailack of it back.
    rtt_samples: VecDeque<u32>,
    rtt_fresh: bool,
    /// Gaps (µs) between the peer's mailbox frames: its send cadence.
    mb_gaps: VecDeque<u32>,
    last_mb_in: Option<Instant>,
    /// A mailbox frame that came ahead of the one expected, waiting
    /// `MB_HOLD` for it: (frame, body, when it came).
    mb_held: Option<(u16, Vec<u8>, Instant)>,
    parked: BTreeMap<u16, Vec<u8>>,
    fragments: HashMap<(bool, u16), (u16, Vec<Option<Vec<u8>>>)>,
    dstid: u8,
    pub queued_reliable: Vec<(u64, Vec<u8>)>,
    pub queued_mailbox: Vec<(u64, u64, Vec<u8>)>,
    /// Join trace: every message type queued to this peer (type, mailbox, len) -> count.
    pub trace: bool,
    pub sent_types: HashMap<(u64, bool, usize), u32>,
    ack_owed: bool,
    /// Smoothed reliable RTT for the resend timer.
    srtt: Duration,
    pub packets_out: u64,
    pub packets_in: u64,
    /// Mailbox (state) packets sent.
    pub mb_packets_out: u64,
    /// When the oldest relayed record now waiting in the mailbox queue was
    /// queued (`queue_relay`); `None` while none waits.
    relay_queued: Option<Instant>,
    /// How long relayed records waited before going out (µs), since the
    /// last `window`: the relay latency the drive mode decides.
    relay_waits: Vec<u32>,
    /// Counters at the last `window`, and when it was.
    window_from: (Instant, u64, u64),
    /// Link quality, for the logs: the peer's mailbox frames taken, the
    /// ones that never arrived (skipped over), late or repeated ones
    /// dropped, and our reliable frames sent again (lost on the way out or
    /// their ack lost on the way back).
    pub stats: LinkStats,
    /// `stats` at the last `link_window`.
    link_from: LinkStats,
}

/// Relay wait samples kept per window (the rest are not recorded).
const MAX_RELAY_SAMPLES: usize = 16_384;

/// One peer's traffic since the last `Transport::window`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct LinkWindow {
    pub secs: f32,
    /// Packets per second to this peer, all of them and mailbox (state) ones.
    pub packets_per_s: f32,
    pub mb_packets_per_s: f32,
    /// How long relayed records waited before going out (µs).
    pub relay_samples: usize,
    pub relay_p50_us: u32,
    pub relay_p95_us: u32,
    pub relay_max_us: u32,
}

/// Counters for one peer's link since it joined.
#[derive(Clone, Copy, Default, Debug)]
pub struct LinkStats {
    pub mb_in: u64,
    pub mb_lost: u64,
    pub mb_late: u64,
    pub resends: u64,
    /// The peer's packets by their sequence number, which every packet
    /// carries one more of: ones that got here and checked out, and the
    /// highest number seen. A number skipped never reached this machine.
    pub pkts_ok: u64,
    pub seq_first: Option<u64>,
    pub seq_hi: u64,
    /// Packets from the peer's address thrown away here: MAC wrong, no IV
    /// for their number (too far behind or ahead), or not decrypting.
    pub bad_mac: u64,
    pub bad_iv: u64,
    pub bad_decrypt: u64,
    /// Mailbox frames that came `STALL_GAP` or more after the one before,
    /// and those gaps' total length (ms): the peer's states arriving in
    /// clumps, which the others see as freezes and jumps, even with no
    /// packet lost.
    pub mb_stalls: u64,
    pub mb_stall_ms: u64,
    /// The peer's records that could not be decoded: deltas on a payload
    /// this side never got (its frame lost or dropped as late).
    pub undecoded: u64,
    /// Messages sent telling the peer of them (`report_undecoded`).
    pub told: u64,
}

/// A gap between two of a peer's mailbox frames this long or longer is a
/// stall (`LinkStats::mb_stalls`); a frame normally follows in 8-14 ms.
const STALL_GAP: Duration = Duration::from_millis(50);

impl LinkStats {
    /// The peer's mailbox frames that never arrived, in percent.
    pub fn loss_pct(&self) -> f32 {
        let total = self.mb_in + self.mb_lost;
        if total == 0 { 0.0 } else { self.mb_lost as f32 * 100.0 / total as f32 }
    }

    /// Packets the peer sent that never got here, in percent: sequence
    /// numbers skipped. (Game frames can also be skipped by the peer's own
    /// game, without a packet going missing: that's `loss_pct` only.)
    pub fn net_loss_pct(&self) -> f32 {
        let Some(first) = self.seq_first else { return 0.0 };
        let span = self.seq_hi.saturating_sub(first) + 1;
        if span == 0 { 0.0 } else { span.saturating_sub(self.pkts_ok) as f32 * 100.0 / span as f32 }
    }
}

/// One peer's link over a `Transport::link_window` (30 s in the logs).
#[derive(Clone, Copy, Debug, Default)]
pub struct LinkDelta {
    /// Their game frames that never came, in percent.
    pub frame_loss_pct: f32,
    /// Their packets that never reached this machine, in percent.
    pub net_loss_pct: f32,
    pub late: u64,
    pub dropped_here: u64,
    pub pkts: u64,
    /// Frames that came 50 ms or more after the one before, and the time
    /// those gaps added up to.
    pub stalls: u64,
    pub stall_ms: u64,
    pub undecoded: u64,
}

fn ring_add(f: u16, n: u16) -> u16 {
    ((u32::from(f) + u32::from(n)) % u32::from(FRAME_RING)) as u16
}

/// Distance from `from` forward to `to` on the frame ring.
fn ring_ahead(from: u16, to: u16) -> u16 {
    ((u32::from(to) + u32::from(FRAME_RING) - u32::from(from)) % u32::from(FRAME_RING)) as u16
}

impl Transport {
    pub fn new(c: &SessionCrypto) -> Self {
        let out = Outbound {
            wire: WireConfig::from_flags(c.out_flags),
            keys: SessionKeys::new(c.out_aes, c.out_mac),
            prng: IvGenerator::new(&c.out_rnd),
            seq: c.out_seq,
        };
        let inb = Inbound {
            wire: WireConfig::from_flags(c.in_flags),
            keys: SessionKeys::new(c.in_aes, c.in_mac),
            prng: IvGenerator::new(&c.in_rnd),
            init_seq: c.in_seq,
            drawn: 0,
            ivs: VecDeque::with_capacity(64),
        };
        Self {
            out,
            inb,
            rel_enc: MessageEncoder::new(false),
            mb_enc: MessageEncoder::new(true),
            rel_encoded: false,
            mb_encoded: false,
            rel_ece_pending: false,
            mb_ece_pending: false,
            rel_dec: MessageDecoder::new(false),
            mb_dec: MessageDecoder::new(true),
            rel_next: 0,
            mb_next: 0,
            mb_sent: vec![None; usize::from(FRAME_RING)],
            last_mailack: u16::MAX,
            rtt_samples: VecDeque::with_capacity(RTT_SAMPLES),
            rtt_fresh: false,
            mb_gaps: VecDeque::with_capacity(RTT_SAMPLES),
            last_mb_in: None,
            mb_held: None,
            rel_expect: 0,
            mb_expect: 0,
            rel_acked: 0,
            retained: VecDeque::new(),
            parked: BTreeMap::new(),
            fragments: HashMap::new(),
            dstid: 0xff,
            queued_reliable: Vec::new(),
            queued_mailbox: Vec::new(),
            trace: false,
            sent_types: HashMap::new(),
            ack_owed: false,
            srtt: Duration::from_millis(30),
            packets_out: 0,
            packets_in: 0,
            mb_packets_out: 0,
            relay_queued: None,
            relay_waits: Vec::new(),
            window_from: (Instant::now(), 0, 0),
            stats: LinkStats::default(),
            link_from: LinkStats::default(),
        }
    }

    /// Decrypt and process one datagram. Returns the decoded messages, or
    /// `None` if the packet is not ours.
    pub fn receive(&mut self, packet: &[u8]) -> Option<Received> {
        let Some(auth) = crypto::authenticate(&self.inb.wire, &self.inb.keys, packet) else {
            self.stats.bad_mac += 1;
            return None;
        };
        let seq = auth.sequence();
        let Some(iv) = self.inb.iv_for(seq) else {
            self.stats.bad_iv += 1;
            return None;
        };
        let mut plain = Vec::with_capacity(packet.len());
        if crypto::decrypt(auth, &self.inb.keys, &iv, &mut plain).is_none() {
            self.stats.bad_decrypt += 1;
            return None;
        }
        self.stats.pkts_ok += 1;
        let first = *self.stats.seq_first.get_or_insert(seq);
        if seq >= first {
            self.stats.seq_hi = self.stats.seq_hi.max(seq);
        }
        if plain.len() < 8 {
            return None;
        }
        self.packets_in += 1;
        let hdr = PacketHeader::from_le_bytes(plain[..8].try_into().ok()?);
        if hdr.srcid() != 0xff {
            self.dstid = hdr.srcid();
        }
        self.on_ack(hdr.reliack() as u16);
        self.on_mailack(hdr.mailack() as u16);
        let mut out = Received::default();
        if plain.len() == 8 {
            return Some(out); // header-only ack
        }
        let reliable = hdr.reliable();
        let frame = hdr.frame() as u16;
        let body = if hdr.fragmented() {
            if plain.len() < 12 {
                return Some(out);
            }
            let idx = u16::from_le_bytes([plain[8], plain[9]]);
            let last = u16::from_le_bytes([plain[10], plain[11]]);
            if last > 64 || idx > last {
                return Some(out);
            }
            // Frames left half-sent are never finished: keep only a few in
            // progress, or a peer could make this grow without end.
            if self.fragments.len() >= MAX_PARTIAL_FRAMES && !self.fragments.contains_key(&(reliable, frame)) {
                self.fragments.clear();
            }
            let entry = self.fragments.entry((reliable, frame)).or_insert_with(|| (last, vec![None; usize::from(last) + 1]));
            if entry.0 != last {
                *entry = (last, vec![None; usize::from(last) + 1]);
            }
            entry.1[usize::from(idx)] = Some(plain[12..].to_vec());
            if entry.1.iter().any(Option::is_none) {
                if reliable {
                    self.ack_owed = true;
                }
                return Some(out);
            }
            let (_, parts) = self.fragments.remove(&(reliable, frame))?;
            let mut whole = plain[..8].to_vec();
            for p in parts.into_iter().flatten() {
                whole.extend_from_slice(&p);
            }
            whole
        } else {
            plain
        };
        if reliable {
            self.ack_owed = true;
            if frame == self.rel_expect {
                self.decode_into(true, &body, &mut out.reliable);
                self.rel_expect = ring_add(self.rel_expect, 1);
                while let Some(next) = self.parked.remove(&self.rel_expect) {
                    self.decode_into(true, &next, &mut out.reliable);
                    self.rel_expect = ring_add(self.rel_expect, 1);
                }
            } else if ring_ahead(self.rel_expect, frame) < WINDOW {
                if self.parked.len() < usize::from(WINDOW) {
                    self.parked.insert(frame, body);
                }
            } // else: a duplicate of a frame already delivered; the ack covers it
        } else {
            // Mailbox: latest-wins; never stall on a lost frame. Only a frame
            // a little behind is old: after a long stall (a lagging player)
            // the sender's counter can be any distance ahead, and treating
            // that as old dropped every frame until the ring came round again,
            // freezing the player's body for everyone.
            let behind = ring_ahead(frame, self.mb_expect);
            let skipped = ring_ahead(self.mb_expect, frame);
            if behind == 0 || behind > MB_STALE {
                // A frame or two ahead of the one expected: the missing one
                // may only be late (packets reordered on the way). Its
                // records are deltas on the frame before, so taking this one
                // first and dropping the late one would leave every delta
                // after it undecodable. Hold it a moment for the missing one.
                if behind != 0 && (1..=MB_HOLD_AHEAD).contains(&skipped) && self.last_mb_in.is_some() {
                    match self.mb_held.take() {
                        None => {
                            self.mb_held = Some((frame, body, Instant::now()));
                            return Some(out);
                        }
                        // A second frame ahead: take both in order.
                        Some((hf, hb, _)) => {
                            if ring_ahead(hf, frame) <= MB_STALE {
                                self.accept_mailbox(hf, &hb, &mut out.mailbox);
                                self.accept_mailbox(frame, &body, &mut out.mailbox);
                            } else {
                                self.accept_mailbox(frame, &body, &mut out.mailbox);
                                self.accept_mailbox(hf, &hb, &mut out.mailbox);
                            }
                            return Some(out);
                        }
                    }
                }
                self.accept_mailbox(frame, &body, &mut out.mailbox);
                // The frame held for this one comes next.
                if let Some((hf, hb, _)) = self.mb_held.take() {
                    if ring_ahead(self.mb_expect, hf) <= MB_STALE {
                        self.accept_mailbox(hf, &hb, &mut out.mailbox);
                    } else {
                        self.stats.mb_late += 1;
                    }
                }
            } else {
                self.stats.mb_late += 1;
            }
        }
        Some(out)
    }

    /// Takes one mailbox frame as the newest: frames skipped over count
    /// as lost (unless the jump is a stall), its messages are decoded.
    fn accept_mailbox(&mut self, frame: u16, body: &[u8], out: &mut Vec<DecodedMessage>) {
        if self.last_mb_in.is_some() {
            let skipped = ring_ahead(self.mb_expect, frame);
            if skipped <= MB_STALE {
                self.stats.mb_lost += u64::from(skipped);
            }
        }
        self.stats.mb_in += 1;
        self.decode_into(false, body, out);
        self.mb_expect = ring_add(frame, 1);
        let now = Instant::now();
        if let Some(prev) = self.last_mb_in.replace(now) {
            let gap = now.duration_since(prev);
            if gap >= STALL_GAP {
                self.stats.mb_stalls += 1;
                self.stats.mb_stall_ms += gap.as_millis() as u64;
            }
            if self.mb_gaps.len() >= RTT_SAMPLES {
                self.mb_gaps.pop_front();
            }
            self.mb_gaps.push_back(gap.as_micros() as u32);
        }
    }

    /// A mailbox frame held for a missing one before it (`MB_HOLD`): once
    /// held that long, the missing one counts as lost and this one's
    /// messages come out. Called every server frame.
    pub fn release_held(&mut self) -> Vec<DecodedMessage> {
        let mut out = Vec::new();
        if self.mb_held.as_ref().is_some_and(|h| h.2.elapsed() >= MB_HOLD)
            && let Some((f, b, _)) = self.mb_held.take()
        {
            self.accept_mailbox(f, &b, &mut out);
        }
        out
    }

    fn decode_into(&mut self, reliable: bool, frame: &[u8], out: &mut Vec<DecodedMessage>) {
        let hdr = PacketHeader::from_le_bytes(frame[..8].try_into().unwrap_or([0; 8]));
        let dec = if reliable { &mut self.rel_dec } else { &mut self.mb_dec };
        if hdr.encoded() {
            dec.encoded = true;
        }
        let mut scratch = Vec::new();
        let before = dec.undecoded;
        dec.decode(&frame[8..], &mut scratch);
        let undecoded = dec.undecoded - before;
        self.stats.undecoded += undecoded;
        for m in scratch {
            if reliable && m.type_ == crate::engine::msg::RELIABLE_BATCH {
                unpack_batch(&m.data, out);
            } else {
                out.push(m);
            }
        }
    }

    /// A mailack that moved times the frame just before it: a real network
    /// round trip (plus at most one client frame), with nothing added.
    fn on_mailack(&mut self, ack: u16) {
        if ack >= FRAME_RING || ack == self.last_mailack {
            return;
        }
        self.last_mailack = ack;
        let f = usize::from((ack + FRAME_RING - 1) % FRAME_RING);
        if let Some(sent) = self.mb_sent[f].take() {
            let rtt = sent.elapsed();
            if rtt < Duration::from_secs(2) {
                if self.rtt_samples.len() >= RTT_SAMPLES {
                    self.rtt_samples.pop_front();
                }
                self.rtt_samples.push_back(rtt.as_micros() as u32);
                self.rtt_fresh = true;
            }
        }
    }

    /// Network round trip in µs: the minimum of recent samples, which strips
    /// the peer's send-alignment jitter.
    ///
    /// A client only acks on its next outgoing frame, so every sample also
    /// holds up to one of the client's own frames (13.9 ms at 72 Hz). That
    /// hold is the client's render cadence, not network distance, so one send
    /// interval (the median gap between its mailbox frames) is taken off.
    #[cfg(test)]
    pub fn set_rtt_for_test(&mut self, us: u32) {
        self.rtt_samples.clear();
        self.rtt_samples.push_back(us);
    }

    pub fn rtt_us(&self) -> Option<u32> {
        let min = self.rtt_samples.iter().copied().min()?;
        Some(min.saturating_sub(self.client_frame_us()))
    }

    /// The ping players see (scoreboard, status, logs, replays): the
    /// fastest measured round trip less half a client frame, the average
    /// wait for the client's next frame (it acks once a frame). A whole
    /// frame off (`rtt_us`, the lag-compensation floor) read ~0 for players
    /// a few ms away; none off read up to a frame high.
    pub fn ping_us(&self) -> Option<u32> {
        let min = self.raw_rtt_us()?;
        Some(min.saturating_sub(self.client_frame_us() / 2))
    }

    /// The peer's send interval (µs): median gap between its mailbox frames.
    /// Tests: the peer's frames came this many µs apart.
    #[cfg(test)]
    pub fn set_frame_gap_for_test(&mut self, us: u32) {
        self.mb_gaps = std::iter::repeat_n(us, 16).collect();
    }

    pub fn client_frame_us(&self) -> u32 {
        if self.mb_gaps.len() < 8 {
            return 0;
        }
        let mut g: Vec<u32> = self.mb_gaps.iter().copied().collect();
        g.sort_unstable();
        g[g.len() / 2]
    }

    /// Arrival jitter (µs): how much later than usual the peer's slower
    /// frames come (90th percentile gap minus the median gap).
    pub fn jitter_us(&self) -> u32 {
        if self.mb_gaps.len() < 8 {
            return 0;
        }
        let mut g: Vec<u32> = self.mb_gaps.iter().copied().collect();
        g.sort_unstable();
        g[g.len() * 9 / 10].saturating_sub(g[g.len() / 2])
    }

    pub fn raw_rtt_us(&self) -> Option<u32> {
        self.rtt_samples.iter().copied().min()
    }

    pub fn rtt_sample_count(&self) -> usize {
        self.rtt_samples.len()
    }

    /// True once per new round-trip sample.
    pub fn take_rtt_fresh(&mut self) -> bool {
        std::mem::take(&mut self.rtt_fresh)
    }

    fn on_ack(&mut self, ack: u16) {
        if ack >= FRAME_RING {
            return;
        }
        // `ack` is the next frame the peer expects; everything before it is in.
        let outstanding = ring_ahead(self.rel_acked, self.rel_next);
        let advance = ring_ahead(self.rel_acked, ack);
        if advance == 0 || advance > outstanding {
            return;
        }
        let now = Instant::now();
        while let Some(r) = self.retained.front() {
            if ring_ahead(self.rel_acked, r.frame) < advance {
                let r = self.retained.pop_front().expect("front exists");
                if r.sent == r.first {
                    let sample = now.duration_since(r.sent);
                    self.srtt = (self.srtt * 7 + sample) / 8;
                }
            } else {
                break;
            }
        }
        self.rel_acked = ack;
    }

    pub fn queue_reliable(&mut self, ty: u64, data: &[u8]) {
        if self.trace {
            *self.sent_types.entry((ty, false, data.len())).or_default() += 1;
        }
        self.queued_reliable.push((ty, data.to_vec()));
    }

    pub fn queue_mailbox(&mut self, ty: u64, key: u64, data: &[u8]) {
        if self.trace {
            *self.sent_types.entry((ty, true, data.len())).or_default() += 1;
        }
        self.queued_mailbox.push((ty, key, data.to_vec()));
    }

    /// A record another player sent, relayed to this one: queued like any
    /// mailbox record, and timed from now until it goes out.
    pub fn queue_relay(&mut self, ty: u64, key: u64, data: &[u8]) {
        self.relay_queued.get_or_insert_with(Instant::now);
        self.queue_mailbox(ty, key, data);
    }

    /// Whether a relayed record is waiting to go out.
    pub fn relay_waiting(&self) -> bool {
        self.relay_queued.is_some()
    }

    /// Event drive's early send: the queued mailbox records (relayed player
    /// state) in a frame of their own now, ahead of the next server frame.
    /// Its header carries the acks.
    pub fn flush_relayed(&mut self, out: &mut Vec<Vec<u8>>) {
        if self.queued_mailbox.is_empty() {
            self.relay_queued = None;
            return;
        }
        self.flush_mailbox(Instant::now(), out);
        self.ack_owed = false;
    }

    /// This peer's traffic and relay waits since the last call.
    pub fn window(&mut self) -> LinkWindow {
        let now = Instant::now();
        let (from, out0, mb0) = std::mem::replace(&mut self.window_from, (now, self.packets_out, self.mb_packets_out));
        let secs = now.duration_since(from).as_secs_f32().max(1e-3);
        let mut w = std::mem::take(&mut self.relay_waits);
        w.sort_unstable();
        let at = |q: usize| w.get((w.len().saturating_sub(1)) * q / 100).copied().unwrap_or(0);
        LinkWindow {
            secs,
            packets_per_s: (self.packets_out - out0) as f32 / secs,
            mb_packets_per_s: (self.mb_packets_out - mb0) as f32 / secs,
            relay_samples: w.len(),
            relay_p50_us: at(50),
            relay_p95_us: at(95),
            relay_max_us: w.last().copied().unwrap_or(0),
        }
    }

    /// The link since the last call: what the peer's frames and packets lost
    /// on the way here, and what was thrown away here.
    pub fn link_window(&mut self) -> LinkDelta {
        let (a, b) = (self.link_from, self.stats);
        self.link_from = b;
        let frames = (b.mb_in - a.mb_in) + (b.mb_lost - a.mb_lost);
        let pkts = b.pkts_ok - a.pkts_ok;
        // Sequence numbers covered this window: from the last one seen before.
        let span = match a.seq_first {
            Some(_) => b.seq_hi.saturating_sub(a.seq_hi),
            None => b.seq_first.map_or(0, |f| b.seq_hi.saturating_sub(f) + 1),
        };
        LinkDelta {
            frame_loss_pct: if frames == 0 { 0.0 } else { (b.mb_lost - a.mb_lost) as f32 * 100.0 / frames as f32 },
            net_loss_pct: if span == 0 { 0.0 } else { span.saturating_sub(pkts) as f32 * 100.0 / span as f32 },
            late: b.mb_late - a.mb_late,
            dropped_here: (b.bad_mac - a.bad_mac) + (b.bad_iv - a.bad_iv) + (b.bad_decrypt - a.bad_decrypt),
            pkts,
            stalls: b.mb_stalls - a.mb_stalls,
            undecoded: b.undecoded - a.undecoded,
            stall_ms: b.mb_stall_ms - a.mb_stall_ms,
        }
    }

    /// Seconds the oldest unacked reliable frame has been waiting.
    pub fn stalled(&self) -> bool {
        self.retained.front().is_some_and(|r| r.first.elapsed() > ACK_TIMEOUT)
    }

    /// The reliable resend timeout: 1.5 round trips plus 10 ms, within
    /// 40..500 ms. The round trip is the larger of the reliable channel's own
    /// (only never-resent frames are timed) and the mailbox acks'. A 60 ms
    /// ceiling here resent every frame two or three times to anyone with a
    /// ping over 60 ms, which was most players.
    fn rto(&self) -> Duration {
        let measured = self.rtt_samples.iter().copied().min().map_or(Duration::ZERO, |us| Duration::from_micros(u64::from(us)));
        let rtt = self.srtt.max(measured);
        (rtt * 3 / 2 + Duration::from_millis(10)).clamp(Duration::from_millis(40), Duration::from_millis(500))
    }

    /// When the next reliable resend is due, if anything waits for an ack.
    pub fn next_resend_at(&self) -> Option<Instant> {
        let oldest = self.retained.iter().map(|r| r.sent).min()?;
        Some(oldest + self.rto())
    }

    fn header(&self, reliable: bool, fragmented: bool, frame: u16, encoded: bool) -> PacketHeader {
        PacketHeader::new()
            .with_reliable(reliable)
            .with_fragmented(fragmented)
            .with_frame(u32::from(frame))
            .with_reliack(u32::from(self.rel_expect))
            .with_mailack(u32::from(self.mb_expect))
            .with_srcid(OUR_SRCID)
            .with_dstid(self.dstid)
            .with_encoded(encoded)
    }

    fn stamp(plain: &mut [u8], hdr: PacketHeader) {
        let cs = checksum(hdr, &plain[8..]);
        plain[..8].copy_from_slice(&hdr.with_checksum(cs).to_le_bytes());
    }

    fn seal(&mut self, plain: &[u8], out: &mut Vec<Vec<u8>>) {
        let iv = self.out.prng.next_iv();
        let seq = self.out.seq;
        self.out.seq = self.out.seq.wrapping_add(1);
        out.push(crypto::seal(&self.out.wire, &self.out.keys, &iv, seq, plain));
        self.packets_out += 1;
    }

    /// Build every datagram owed right now: resends, the queued reliable and
    /// mailbox frames, and a bare ack if nothing else carries it.
    pub fn flush(&mut self, out: &mut Vec<Vec<u8>>) {
        self.flush_some(out, true);
    }

    /// Between server frames: resends and reliable frames only. Mailbox
    /// state and bare acks wait for the next frame, so each peer gets about
    /// one packet per frame (as native does) rather than one per packet any
    /// other player sent: with 12 players that was ~1,300 packets a second
    /// to every client, and everyone stuttered.
    pub fn flush_reliable(&mut self, out: &mut Vec<Vec<u8>>) {
        self.flush_some(out, false);
    }

    fn flush_some(&mut self, out: &mut Vec<Vec<u8>>, frame: bool) {
        let start = out.len();
        let now = Instant::now();
        // Resends first, restamped with current acks.
        let rto = self.rto();
        let mut resend = Vec::new();
        for (i, r) in self.retained.iter().enumerate() {
            if now.duration_since(r.sent) >= rto {
                resend.push(i);
            }
        }
        for i in resend {
            let mut plain = std::mem::take(&mut self.retained[i].plain);
            let old = PacketHeader::from_le_bytes(plain[..8].try_into().expect("8 bytes"));
            let hdr = old
                .with_checksum(0)
                .with_reliack(u32::from(self.rel_expect))
                .with_mailack(u32::from(self.mb_expect))
                .with_dstid(self.dstid);
            Self::stamp(&mut plain, hdr);
            self.seal(&plain, out);
            let r = &mut self.retained[i];
            r.plain = plain;
            r.sent = now;
            self.stats.resends += 1;
        }

        // Reliable: one frame per call, up to 256 messages.
        while !self.queued_reliable.is_empty() && ring_ahead(self.rel_acked, self.rel_next) < WINDOW {
            if self.rel_ece_pending {
                self.rel_encoded = true;
                self.rel_ece_pending = false;
            }
            self.rel_enc.begin_frame();
            let mut ece = false;
            let take = self.queued_reliable.len().min(256);
            for (ty, data) in self.queued_reliable.drain(..take) {
                ece |= ty == crate::engine::msg::ENABLE_COMPRESSION;
                self.rel_enc.encode(ty, RELIABLE_DST, &data);
            }
            let body = self.rel_enc.end_frame();
            let frame = self.rel_next;
            self.rel_next = ring_add(self.rel_next, 1);
            let encoded = self.rel_encoded;
            for plain in self.packetize(true, frame, encoded, &body) {
                self.seal(&plain, out);
                self.retained.push_back(Retained { frame, plain, sent: now, first: now });
            }
            if ece {
                // The frame announcing compression goes raw; the next is encoded.
                self.rel_enc.enable_ece();
                self.mb_enc.enable_ece();
                self.rel_ece_pending = true;
                self.mb_ece_pending = true;
            }
        }

        if frame {
            self.report_undecoded();
            self.flush_mailbox(now, out);
        }

        if out.len() > start {
            self.ack_owed = false;
        } else if self.ack_owed && frame {
            self.ack_owed = false;
            let mut plain = vec![0u8; 8];
            let hdr = self.header(false, false, self.mb_next, self.mb_encoded);
            Self::stamp(&mut plain, hdr);
            self.seal(&plain, out);
        }
    }

    /// Tells the peer which of its records could not be decoded, as native
    /// does (ids as u64s, under the message's own type as key). The game then
    /// sends those updates whole. Untold, it goes on sending changes on
    /// something this side never got: after a stall every one of a player's
    /// body and hand records was useless for 15 s and more, and they stood
    /// frozen for everyone while the disc in their hand moved on (2026-12-15).
    /// Lost on the way, the next use of the same id fails and is told again.
    fn report_undecoded(&mut self) {
        if self.mb_dec.failed.is_empty() {
            return;
        }
        let ids: Vec<u8> = std::mem::take(&mut self.mb_dec.failed).iter().flat_map(|id| id.to_le_bytes()).collect();
        let ty = crate::engine::msg::ENCODING_FAIL;
        self.stats.told += 1;
        self.queue_mailbox(ty, ty, &ids);
    }

    /// One mailbox message in a frame of its own, sent now instead of with
    /// the next server frame (the disc in flight: everything else queued
    /// keeps its place and its timing).
    pub fn mailbox_now(&mut self, ty: u64, key: u64, data: &[u8], out: &mut Vec<Vec<u8>>) {
        let held = std::mem::replace(&mut self.queued_mailbox, vec![(ty, key, data.to_vec())]);
        // The held records keep waiting: their wait is not over.
        let relay = self.relay_queued.take();
        self.flush_mailbox(Instant::now(), out);
        self.relay_queued = relay;
        self.queued_mailbox = held;
        // Its header carries the acks.
        self.ack_owed = false;
    }

    /// Mailbox: unreliable, latest state wins on the receiver.
    fn flush_mailbox(&mut self, now: Instant, out: &mut Vec<Vec<u8>>) {
        if let Some(t) = self.relay_queued.take()
            && self.relay_waits.len() < MAX_RELAY_SAMPLES
        {
            self.relay_waits.push(now.saturating_duration_since(t).as_micros().min(u128::from(u32::MAX)) as u32);
        }
        let before = out.len();
        self.flush_mailbox_frames(now, out);
        self.mb_packets_out += (out.len() - before) as u64;
    }

    fn flush_mailbox_frames(&mut self, now: Instant, out: &mut Vec<Vec<u8>>) {
        while !self.queued_mailbox.is_empty() {
            if self.mb_ece_pending {
                self.mb_encoded = true;
                self.mb_ece_pending = false;
            }
            self.mb_enc.begin_frame();
            // Whole messages up to one datagram's worth: a fragmented
            // mailbox frame is lost whole if any piece is.
            let mut size = 0;
            let take = self
                .queued_mailbox
                .iter()
                .take(256)
                .take_while(|(_, _, d)| {
                    size += d.len() + 24;
                    size <= MAX_CHUNK
                })
                .count()
                .max(1);
            for (ty, key, data) in self.queued_mailbox.drain(..take) {
                self.mb_enc.encode(ty, key, &data);
            }
            let body = self.mb_enc.end_frame();
            let frame = self.mb_next;
            self.mb_next = ring_add(self.mb_next, 1);
            self.mb_sent[usize::from(frame)] = Some(now);
            let encoded = self.mb_encoded;
            for plain in self.packetize(false, frame, encoded, &body) {
                self.seal(&plain, out);
            }
        }
    }

    fn packetize(&self, reliable: bool, frame: u16, encoded: bool, body: &[u8]) -> Vec<Vec<u8>> {
        if body.len() <= MAX_CHUNK {
            let mut plain = Vec::with_capacity(8 + body.len());
            plain.extend_from_slice(&[0; 8]);
            plain.extend_from_slice(body);
            let hdr = self.header(reliable, false, frame, encoded);
            Self::stamp(&mut plain, hdr);
            return vec![plain];
        }
        let chunks: Vec<&[u8]> = body.chunks(MAX_CHUNK).collect();
        let last = (chunks.len() - 1) as u16;
        chunks
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let mut plain = Vec::with_capacity(12 + c.len());
                plain.extend_from_slice(&[0; 8]);
                plain.extend_from_slice(&(i as u16).to_le_bytes());
                plain.extend_from_slice(&last.to_le_bytes());
                plain.extend_from_slice(c);
                let hdr = self.header(reliable, true, frame, encoded);
                Self::stamp(&mut plain, hdr);
                plain
            })
            .collect()
    }
}

/// `SBroadcasterReliableBatchEvent`: a marker byte, then
/// `[type u64][len u32][data]` entries.
pub fn reliable_batch(entries: &[(u64, &[u8])]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + entries.iter().map(|(_, d)| 12 + d.len()).sum::<usize>());
    out.push(0xcc);
    for (ty, data) in entries {
        out.extend_from_slice(&ty.to_le_bytes());
        out.extend_from_slice(&(data.len() as u32).to_le_bytes());
        out.extend_from_slice(data);
    }
    out
}

fn unpack_batch(data: &[u8], out: &mut Vec<DecodedMessage>) {
    let mut i = 1;
    while i + 12 <= data.len() {
        let ty = u64::from_le_bytes(data[i..i + 8].try_into().expect("8 bytes"));
        let len = u32::from_le_bytes(data[i + 8..i + 12].try_into().expect("4 bytes")) as usize;
        i += 12;
        if i + len > data.len() {
            break;
        }
        out.push(DecodedMessage { size_bytes: len as u32, type_: ty, mailbox: RELIABLE_DST, data: data[i..i + len].to_vec() });
        i += len;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair() -> (Transport, Transport) {
        let c = SessionCrypto {
            out_flags: 0,
            out_aes: [0; 32],
            out_mac: [0; 32],
            out_rnd: [0; 32],
            out_seq: 0,
            in_flags: 0,
            in_aes: [0; 32],
            in_mac: [0; 32],
            in_rnd: [0; 32],
            in_seq: 0,
        };
        (Transport::new(&c), Transport::new(&c))
    }

    #[test]
    fn the_shown_ping_has_half_a_frame_taken_off() {
        // A player ~10 ms away on a 72 Hz headset: acks wait 0-13.9 ms for
        // its next frame, so samples run 10-24 ms.
        let (mut t, _) = pair();
        t.rtt_samples = (0..32u32).map(|i| 10_000 + i * 13_900 / 31).collect();
        t.mb_gaps = std::iter::repeat_n(13_900u32, 16).collect();
        assert_eq!(t.rtt_us(), Some(0), "the lag-compensation floor");
        assert_eq!(t.ping_us(), Some(10_000 - 6_950), "the shown ping: half a frame off");
    }

    fn send(tx: &mut Transport, rx: &mut Transport, b: u8) -> usize {
        let mut out = Vec::new();
        tx.mailbox_now(0x1234, 7, &[b; 16], &mut out);
        out.iter().filter_map(|p| rx.receive(p)).map(|r| r.mailbox.len()).sum()
    }

    /// An update whose base was lost: the peer is told its id once per
    /// server frame it fails in, and again if it fails again.
    #[test]
    fn the_peer_is_told_what_could_not_be_decoded() {
        use crate::engine::msg::ENCODING_FAIL;
        use crate::wire::codec::tests::one_record;
        let (mut player, mut server) = pair();
        server.mb_dec.encoded = true;
        let told = |server: &mut Transport, player: &mut Transport| -> Vec<(u64, u64, Vec<u8>)> {
            let mut out = Vec::new();
            server.flush(&mut out);
            out.iter().filter_map(|p| player.receive(p)).flat_map(|r| r.mailbox).map(|m| (m.type_, m.mailbox, m.data)).collect()
        };
        let feed = |server: &mut Transport, body: &[u8]| {
            let mut out = Vec::new();
            server.mb_dec.decode(body, &mut out);
            out.len()
        };
        assert_eq!(feed(&mut server, &one_record(true, 1, false, &[10])), 1);
        assert!(told(&mut server, &mut player).is_empty(), "nothing failed");
        // Frame 2 lost: 3 and 4 are changes on something never received.
        assert_eq!(feed(&mut server, &one_record(false, 3, true, &[1])), 0);
        assert_eq!(feed(&mut server, &one_record(false, 4, true, &[1])), 0);
        let one = vec![(ENCODING_FAIL, ENCODING_FAIL, 1u64.to_le_bytes().to_vec())];
        assert_eq!(told(&mut server, &mut player), one, "its id, once");
        assert!(told(&mut server, &mut player).is_empty(), "not again by itself");
        assert_eq!(feed(&mut server, &one_record(false, 5, true, &[1])), 0);
        assert_eq!(told(&mut server, &mut player), one, "still failing: told again");
        assert_eq!(feed(&mut server, &one_record(false, 6, false, &[60])), 1, "sent whole: back");
        assert!(told(&mut server, &mut player).is_empty());
    }

    /// Mailbox frames that come out of order are put back in order: the
    /// one ahead waits for the missing one, and nothing is dropped as late.
    #[test]
    fn reordered_mailbox_frames_are_taken_in_order() {
        let (mut tx, mut rx) = pair();
        let packet = |tx: &mut Transport, b: u8| {
            let mut out = Vec::new();
            tx.mailbox_now(0x1234, 7, &[b; 16], &mut out);
            out.pop().unwrap()
        };
        let first = |r: Option<Received>| r.unwrap().mailbox.iter().map(|m| m.data[0]).collect::<Vec<_>>();
        let (p1, p2, p3) = (packet(&mut tx, 1), packet(&mut tx, 2), packet(&mut tx, 3));
        assert_eq!(first(rx.receive(&p1)), vec![1]);
        assert_eq!(first(rx.receive(&p3)), Vec::<u8>::new(), "held for frame 2");
        assert_eq!(first(rx.receive(&p2)), vec![2, 3]);
        let d = rx.link_window();
        assert_eq!((d.late, d.frame_loss_pct), (0, 0.0));
    }

    /// A frame held for one that never comes is let out after `MB_HOLD`,
    /// the missing one counted as lost.
    #[test]
    fn a_held_frame_is_let_out_when_the_missing_one_never_comes() {
        let (mut tx, mut rx) = pair();
        let packet = |tx: &mut Transport, b: u8| {
            let mut out = Vec::new();
            tx.mailbox_now(0x1234, 7, &[b; 16], &mut out);
            out.pop().unwrap()
        };
        let (p1, _lost, p3) = (packet(&mut tx, 1), packet(&mut tx, 2), packet(&mut tx, 3));
        rx.receive(&p1);
        rx.receive(&p3);
        assert!(rx.release_held().is_empty(), "not yet");
        rx.mb_held.as_mut().unwrap().2 -= MB_HOLD;
        assert_eq!(rx.release_held().iter().map(|m| m.data[0]).collect::<Vec<_>>(), vec![3]);
        assert_eq!(rx.stats.mb_lost, 1);
    }

    /// A mailbox frame that comes 50 ms or more after the one before is a
    /// stall, counted with its length; frames close together are not.
    #[test]
    fn late_arriving_frames_count_as_stalls() {
        let (mut tx, mut rx) = pair();
        send(&mut tx, &mut rx, 1);
        send(&mut tx, &mut rx, 2);
        rx.last_mb_in = Some(Instant::now() - Duration::from_millis(120));
        send(&mut tx, &mut rx, 3);
        let d = rx.link_window();
        assert_eq!(d.stalls, 1);
        assert!((120..200).contains(&d.stall_ms), "stalled {} ms", d.stall_ms);
    }

    /// Packets lost on the way show as network loss; frames a game skips
    /// without losing a packet show as frame loss only; a mangled packet
    /// is counted as thrown away here.
    #[test]
    fn link_window_tells_network_loss_from_skipped_frames() {
        let (mut tx, mut rx) = pair();
        let packet = |tx: &mut Transport| {
            let mut out = Vec::new();
            tx.mailbox_now(0x1234, 7, &[1; 16], &mut out);
            assert_eq!(out.len(), 1);
            out.pop().unwrap()
        };
        // 100 packets, every 10th lost on the way.
        for i in 0..100 {
            let p = packet(&mut tx);
            if i % 10 != 5 {
                rx.receive(&p);
            }
        }
        let d = rx.link_window();
        assert_eq!(d.pkts, 90);
        assert!((d.net_loss_pct - 10.0).abs() < 1.5, "net {}", d.net_loss_pct);
        assert!((d.frame_loss_pct - 10.0).abs() < 1.5, "frames {}", d.frame_loss_pct);
        // Next window: every packet arrives, but the game skips frame numbers.
        for _ in 0..50 {
            tx.mb_next = ring_add(tx.mb_next, 1);
            let p = packet(&mut tx);
            rx.receive(&p);
        }
        let d = rx.link_window();
        assert_eq!(d.net_loss_pct, 0.0);
        assert!(d.frame_loss_pct > 40.0, "frames {}", d.frame_loss_pct);
        // A packet damaged on the way is thrown away here, not lost.
        let mut p = packet(&mut tx);
        let n = p.len();
        p[n - 1] ^= 0xff;
        rx.receive(&p);
        let ok = packet(&mut tx);
        rx.receive(&ok);
        let d = rx.link_window();
        assert_eq!(d.dropped_here + d.pkts, 2, "{d:?}");
        assert!(rx.stats.net_loss_pct() < 10.0);
    }

    /// A lagging player's frame counter far ahead (a long stall): his body
    /// must still update, not freeze until the ring comes round.
    #[test]
    fn mailbox_takes_a_frame_far_ahead() {
        let (mut tx, mut rx) = pair();
        assert_eq!(send(&mut tx, &mut rx, 1), 1);
        tx.mb_next = 700;
        assert_eq!(send(&mut tx, &mut rx, 2), 1, "after a jump");
        assert_eq!(send(&mut tx, &mut rx, 3), 1);
        // A late frame from before is dropped.
        tx.mb_next = 690;
        assert_eq!(send(&mut tx, &mut rx, 4), 0, "late");
        tx.mb_next = 701;
        assert_eq!(send(&mut tx, &mut rx, 5), 0, "repeated");
        assert_eq!(send(&mut tx, &mut rx, 6), 1);
    }

    /// Event drive: a reliable frame waiting for its ack sets a resend
    /// deadline one RTO out; once acked there is none.
    #[test]
    fn resend_deadline_follows_the_unacked_frame() {
        let (mut tx, mut rx) = pair();
        assert!(tx.next_resend_at().is_none());
        tx.queue_reliable(0x55, &[1; 8]);
        let before = Instant::now();
        let mut out = Vec::new();
        tx.flush_reliable(&mut out);
        assert!(!out.is_empty());
        let at = tx.next_resend_at().expect("waits for an ack");
        assert!(at >= before + tx.rto(), "one RTO after it went out");
        for p in &out {
            rx.receive(p);
        }
        let mut back = Vec::new();
        rx.flush(&mut back);
        for p in &back {
            tx.receive(p);
        }
        assert!(tx.next_resend_at().is_none(), "acked");
    }

    /// Phase 0 metrics: relayed records' waits and the packet rates.
    #[test]
    fn window_counts_relay_waits_and_packets() {
        let (mut tx, _) = pair();
        tx.queue_relay(0x1234, 7, &[2; 16]);
        tx.queue_relay(0x1234, 8, &[3; 16]);
        let mut out = Vec::new();
        tx.flush(&mut out);
        assert!(!out.is_empty());
        let w = tx.window();
        assert_eq!(w.relay_samples, 1, "one sample per flush, from the first queued");
        assert!(w.packets_per_s > 0.0 && w.mb_packets_per_s > 0.0);
        let w = tx.window();
        assert_eq!(w.relay_samples, 0, "the window starts over");
    }
}
