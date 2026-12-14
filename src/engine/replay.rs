//! Match replays as `.butter` files (Spark's ButterReplays v3), which the
//! Demo Viewer and Spark open as they are. Small: a 5 s keyframe chunk at a
//! time, gzipped, with only what changed between frames, positions as
//! half-float steps from what the reader already has (so the rounding never
//! adds up).
//!
//! What a frame holds, and where from (the meaning of each wire field is
//! EchoReplay's measured import facts, `src/import/import_facts.h`):
//! - head: the player's body physics record (`SR15NetPhysicsSimStateEvent`,
//!   object `8ec21d00`): its position is the API head position (H1: com =
//!   head + 0) and its rotation the full head rotation (H3).
//! - body: at the head (Spark's own replays: offset 0 in every sample), in
//!   the player state's `ori`, the upright body basis (H2).
//! - hands: head + the player state's hand offsets, in the hand rotations
//!   (H4).
//! - disc: the disc state the server last sent out (a holder's forwarded
//!   one, or its own).
//!
//! After the chunks, for the replay bot: the match summary (JSON). The
//! viewer reads only the chunks the header lists.

use std::io::Write;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use tracing::{info, warn};

// ── Wire decoding (EchoReplay `foundation/bitio`, the engine's CBitReader) ──

struct Bits<'a> {
    d: &'a [u8],
    at: usize,
}

impl<'a> Bits<'a> {
    fn new(d: &'a [u8], at: usize) -> Self {
        Self { d, at }
    }

    fn read(&mut self, n: usize) -> Option<u64> {
        if self.at + n > self.d.len() * 8 {
            return None;
        }
        let mut v = 0u64;
        for k in 0..n {
            let i = self.at + k;
            v |= u64::from((self.d[i >> 3] >> (i & 7)) & 1) << k;
        }
        self.at += n;
        Some(v)
    }

    fn skip(&mut self, n: usize) -> Option<()> {
        (self.at + n <= self.d.len() * 8).then(|| self.at += n)
    }

    /// `BitPackReal`: index n over ceil((max-min)/step) steps, value min + n*step.
    fn real(&mut self, min: f32, max: f32, step: f32) -> Option<f32> {
        let steps = ((max - min) / step).ceil() as u64;
        let bits = 64 - steps.leading_zeros() as usize;
        let n = self.read(bits)?;
        (n <= steps).then(|| (n as i64 as f32) * step + min)
    }

    fn vec(&mut self, min: f32, max: f32, step: f32) -> Option<[f32; 3]> {
        Some([self.real(min, max, step)?, self.real(min, max, step)?, self.real(min, max, step)?])
    }

    /// `BitPackQuat`: the largest component's index (2 bits), the other three
    /// in `bits` each over [-1/sqrt2, 1/sqrt2], the largest from the rest.
    fn quat(&mut self, bits: usize) -> Option<[f32; 4]> {
        let sel = self.read(2)? as usize;
        let mask = ((1u64 << bits) - 1) as f32;
        let mut x = [0f32; 3];
        for v in &mut x {
            let c = self.read(bits)? as f32;
            *v = ((c * (1.0 / mask)) * std::f32::consts::SQRT_2) - std::f32::consts::FRAC_1_SQRT_2;
        }
        let mut q = [0f32; 4];
        let mut n = 0;
        for (i, v) in q.iter_mut().enumerate() {
            if i != sel {
                *v = x[n];
                n += 1;
            }
        }
        q[sel] = (((1.0 - x[0] * x[0]) - x[1] * x[1]) - x[2] * x[2]).max(0.0).sqrt();
        Some(q)
    }
}

const POS: (f32, f32, f32) = (-250.0, 250.0, 0.001);
const VEL: (f32, f32, f32) = (-48.0, 48.0, 0.03125);
const HAND: (f32, f32, f32) = (-2.0, 2.0, 0.001);

/// A body physics record (`SR15NetPhysicsSimStateEvent`, 64 bytes): from bit
/// 192, 11 flag bits, the 64-bit component id, then com, ori, v.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Body {
    pub pos: [f32; 3],
    pub ori: [f32; 4],
    pub vel: [f32; 3],
}

pub fn decode_body(d: &[u8]) -> Option<Body> {
    if d.len() != 64 {
        return None;
    }
    let mut r = Bits::new(d, 192 + 11 + 64);
    let pos = r.vec(POS.0, POS.1, POS.2)?;
    let ori = r.quat(10)?;
    let vel = r.vec(VEL.0, VEL.1, VEL.2)?;
    Some(Body { pos, ori, vel })
}

/// A player state (`SR15NetPlayerStateMsg`, 64 bytes): from bit 128, the
/// body basis, both hand rotations, the reference velocity, 28 state bits,
/// what each hand holds, three pose reals, then both hand offsets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Pose {
    pub body_ori: [f32; 4],
    pub l_ori: [f32; 4],
    pub r_ori: [f32; 4],
    pub l_off: [f32; 3],
    pub r_off: [f32; 3],
}

pub fn decode_pose(d: &[u8]) -> Option<Pose> {
    if d.len() != 64 {
        return None;
    }
    let mut r = Bits::new(d, 128);
    let body_ori = r.quat(10)?;
    let l_ori = r.quat(10)?;
    let r_ori = r.quat(10)?;
    r.vec(VEL.0, VEL.1, VEL.2)?; // reference velocity
    r.skip(28 + 4 * 16)?; // state bits, what each hand holds
    let pi = std::f32::consts::PI;
    let deg = 1f32.to_radians();
    r.real(-pi, pi, deg)?; // back bend
    r.real(-pi, pi, deg)?; // forward bend
    r.real(0.0, 1.775, 0.005)?; // rest pose height
    let l_off = r.vec(HAND.0, HAND.1, HAND.2)?;
    let r_off = r.vec(HAND.0, HAND.1, HAND.2)?;
    Some(Pose { body_ori, l_ori, r_ori, l_off, r_off })
}

// ── A frame, as the replay keeps it ─────────────────────────────────────────

/// A position and rotation (`[x, y, z, w]`, the game's own: its forward is
/// the rotation of +z, its up of +y, as the Echo API reports them).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Xf {
    pub pos: [f32; 3],
    pub ori: [f32; 4],
}

impl Default for Xf {
    fn default() -> Self {
        Self { pos: [0.0; 3], ori: [0.0, 0.0, 0.0, 1.0] }
    }
}

/// A player's API stats, as the Echo API (and Spark) count them.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Stats {
    pub assists: u32,
    pub blocks: u32,
    pub catches: u32,
    pub goals: u32,
    pub interceptions: u32,
    pub passes: u32,
    pub points: u32,
    pub saves: u32,
    pub steals: u32,
    pub shots_taken: u32,
    pub possession_s: f32,
    pub stuns: u32,
}

#[derive(Clone, Debug, Default)]
pub struct PlayerFrame {
    pub slot: u16,
    /// 0 blue, 1 orange, else spectator.
    pub team: u8,
    /// The player's account number: who they are across frames.
    pub id: i64,
    pub name: String,
    pub number: u8,
    pub level: u8,
    pub head: Xf,
    pub body: Xf,
    pub lhand: Xf,
    pub rhand: Xf,
    pub vel: [f32; 3],
    pub possession: bool,
    pub stunned: bool,
    pub ping: u16,
    pub stats: Stats,
}

#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Disc {
    pub xf: Xf,
    pub vel: [f32; 3],
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LastScore {
    pub blue: bool,
    pub points: u8,
    /// `goal::*`
    pub goal_type: u8,
    pub scorer: String,
    pub assist: String,
    pub speed: f32,
    pub distance: f32,
}

#[derive(Clone, Debug, Default)]
pub struct Frame {
    /// `status::*`
    pub status: u8,
    pub clock: f32,
    pub blue: u8,
    pub orange: u8,
    pub paused: bool,
    pub unpausing: bool,
    pub disc: Option<Disc>,
    pub players: Vec<PlayerFrame>,
    /// The match's latest goal (it stays until the next).
    pub last_score: Option<LastScore>,
}

/// What the file says about the match before its frames.
#[derive(Clone, Debug, Default)]
pub struct Header {
    /// The lobby id (a UUID).
    pub session: String,
    pub private: bool,
    pub client: String,
    pub ip: [u8; 4],
}

/// Butter `game_status` codes (the Echo API's strings).
pub mod status {
    pub const PRE_MATCH: u8 = 2;
    pub const ROUND_START: u8 = 3;
    pub const PLAYING: u8 = 4;
    pub const SCORE: u8 = 5;
    pub const POST_MATCH: u8 = 7;
    pub const SUDDEN_DEATH: u8 = 9;
}

/// Butter goal types (Spark's `ButterFile.GoalType`).
pub mod goal {
    pub const BOUNCE_SHOT: u8 = 1;
    pub const INSIDE_SHOT: u8 = 2;
    pub const LONG_BOUNCE_SHOT: u8 = 3;
    pub const LONG_SHOT: u8 = 4;
    pub const SELF_GOAL: u8 = 5;
    pub const SLAM_DUNK: u8 = 6;
    pub const BUMPER_SHOT: u8 = 7;
    pub const HEADBUTT: u8 = 8;
}

/// A player's head, body and hands from their last body record and player
/// state (the module docs say which is which).
pub fn poses(body: &Body, pose: Option<&Pose>) -> (Xf, Xf, Xf, Xf) {
    let head = Xf { pos: body.pos, ori: body.ori };
    match pose {
        Some(p) => {
            let at = |o: [f32; 3]| [body.pos[0] + o[0], body.pos[1] + o[1], body.pos[2] + o[2]];
            (head, Xf { pos: body.pos, ori: p.body_ori }, Xf { pos: at(p.l_off), ori: p.l_ori }, Xf { pos: at(p.r_off), ori: p.r_ori })
        }
        None => (head, head, head, head),
    }
}

// ── Butter v3 (Spark's ButterReplays, as the Demo Viewer reads it) ──────────
//
// File: header, chunk count (u32), each chunk's size (u32), the chunks.
// A chunk is gzip (the viewer is built without zstd) of frames, the first a
// keyframe; other frames hold what changed, positions as half-float steps
// from the value the reader has, so rounding never adds up. All little-endian.

const KEYFRAME: u16 = 0xFEFC;
const DELTA: u16 = 0xFEFE;
const FORMAT_VERSION: u8 = 3;
const GZIP: u8 = 1;
/// Spark's map code for `mpl_arena_a`. The viewer lays a frame out as an
/// arena frame (points, what hands hold) only for that map, and frames here
/// are always laid out so: every arena level is written as it.
const MAP_ARENA: u8 = 2;
/// After the chunks, for the replay bot (the viewer reads only the chunks
/// the header lists): the summary JSON, its length (u32), then this.
pub const SUMMARY_MAGIC: &[u8; 4] = b"ERSS";

/// IEEE half from f32, rounded to nearest even (as `System.Half`).
pub fn f16_bits(v: f32) -> u16 {
    let x = v.to_bits();
    let sign = ((x >> 16) & 0x8000) as u16;
    let exp = ((x >> 23) & 0xff) as i32;
    let man = x & 0x7f_ffff;
    if exp == 0xff {
        return sign | 0x7c00 | if man != 0 { 0x200 } else { 0 };
    }
    let e = exp - 127 + 15;
    if e >= 0x1f {
        return sign | 0x7c00;
    }
    if e <= 0 {
        if e < -10 {
            return sign;
        }
        let m = man | 0x80_0000;
        let shift = (14 - e) as u32;
        let half = m >> shift;
        let rem = m & ((1 << shift) - 1);
        let mid = 1 << (shift - 1);
        let r = if rem > mid || (rem == mid && half & 1 == 1) { half + 1 } else { half };
        return sign | r as u16;
    }
    let half = ((e as u32) << 10) | (man >> 13);
    let rem = man & 0x1fff;
    let r = if rem > 0x1000 || (rem == 0x1000 && half & 1 == 1) { half + 1 } else { half };
    sign | r as u16
}

pub fn f16_value(h: u16) -> f32 {
    let sign = if h & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = i32::from((h >> 10) & 0x1f);
    let man = f32::from(h & 0x3ff);
    sign * match exp {
        0 => man * 2f32.powi(-24),
        0x1f => if man == 0.0 { f32::INFINITY } else { f32::NAN },
        _ => (1.0 + man / 1024.0) * 2f32.powi(exp - 15),
    }
}

/// Spark's `SmallestThree`: the largest component's index (2 bits), the
/// other three in 10 bits each over [-1/sqrt2, 1/sqrt2].
pub fn smallest_three(q: [f32; 4]) -> u32 {
    let n = q.iter().map(|c| c * c).sum::<f32>().sqrt();
    let q = if n > 1e-6 && n.is_finite() { q.map(|c| c / n) } else { [0.0, 0.0, 0.0, 1.0] };
    let mut max = 0.0f32;
    let (mut big, mut sign) = (0usize, 1.0f32);
    for (i, c) in q.iter().enumerate() {
        if c.abs() > max {
            max = c.abs();
            big = i;
            sign = if *c < 0.0 { -1.0 } else { 1.0 };
        }
    }
    let mut data = big as u32;
    let mut j = 0;
    for (i, c) in q.iter().enumerate() {
        if i != big {
            let v = ((f64::from(c * sign) + 0.707_106_78) / 1.414_213_56 * 1023.0).clamp(0.0, 1023.0) as u32;
            data |= v << (j * 10 + 2);
            j += 1;
        }
    }
    data
}

/// What the viewer makes of `smallest_three` (its `ReadSmallestThree`).
#[cfg(test)]
pub fn read_smallest_three(st: u32) -> [f32; 4] {
    let un = |v: u32| (f64::from(v) / 1023.0 * 1.414_213_56 - 0.707_106_78) as f32;
    let (f1, f2, f3) = (un((st >> 2) & 1023), un((st >> 12) & 1023), un((st >> 22) & 1023));
    let f4 = (1.0 - f1 * f1 - f2 * f2 - f3 * f3).max(0.0).sqrt();
    match st & 3 {
        0 => [f4, f1, f2, f3],
        1 => [f1, f4, f2, f3],
        2 => [f1, f2, f4, f3],
        _ => [f1, f2, f3, f4],
    }
}

/// Text as the viewer reads it: ASCII, ended by a 0.
fn put_ascii(out: &mut Vec<u8>, s: &str, max: usize) {
    out.extend(s.chars().take(max).map(|c| if c.is_ascii() && c != '\0' { c as u8 } else { b'?' }));
    out.push(0);
}

/// A UUID's 16 bytes as Spark stores them (its hex digits in order).
fn session_bytes(s: &str) -> [u8; 16] {
    let hex: Vec<u8> = s.bytes().filter(u8::is_ascii_hexdigit).collect();
    let mut b = [0u8; 16];
    if hex.len() == 32 {
        for (i, v) in b.iter_mut().enumerate() {
            let d = |c: u8| (c as char).to_digit(16).unwrap_or(0) as u8;
            *v = d(hex[2 * i]) << 4 | d(hex[2 * i + 1]);
        }
    }
    b
}

/// A player after the last frame: what the reader holds (steps go from
/// there) and what the game last gave (changes are judged by that).
#[derive(Clone, Default)]
struct Held {
    /// Reader: head, body, left hand, right hand.
    at: [[f32; 3]; 4],
    vel: [f32; 3],
    ping: i32,
    stats: Stats,
    /// Given.
    src_at: [[f32; 3]; 4],
    src_vel: [f32; 3],
    src_stats: Stats,
    rot: [u32; 4],
}

/// Writes frames as Butter v3 chunks.
pub struct Encoder {
    keyframe_interval: u16,
    index: u32,
    /// The file's players: (id, name, number, level), in order of arrival.
    pub players: Vec<(i64, String, u8, u8)>,
    chunk: Vec<u8>,
    /// Finished chunks, gzipped.
    pub chunks: Vec<Vec<u8>>,
    // After the last frame (reader's values, and the game's for judging changes).
    time_ms: i64,
    clock: f32,
    status: (u8, u8, u8),
    pause: u8,
    score: Option<LastScore>,
    disc_at: [f32; 3],
    disc_vel: [f32; 3],
    disc_src: ([f32; 3], u32, [f32; 3]),
    /// The players in the last frame (the reader looks only there).
    held: std::collections::HashMap<i64, Held>,
}

impl Encoder {
    pub fn new(keyframe_interval: u16) -> Self {
        Self {
            keyframe_interval: keyframe_interval.max(1),
            index: 0,
            players: Vec::new(),
            chunk: Vec::new(),
            chunks: Vec::new(),
            time_ms: 0,
            clock: 0.0,
            status: (0, 0, 0),
            pause: 0,
            score: None,
            disc_at: [0.0; 3],
            disc_vel: [0.0; 3],
            disc_src: ([0.0; 3], 0, [0.0; 3]),
            held: Default::default(),
        }
    }

    pub fn frames(&self) -> u32 {
        self.index
    }

    fn file_index(&mut self, p: &PlayerFrame) -> u8 {
        if let Some(i) = self.players.iter().position(|e| e.0 == p.id) {
            return (i + 1) as u8;
        }
        if self.players.len() >= 255 {
            return 0;
        }
        self.players.push((p.id, p.name.clone(), p.number, p.level));
        self.players.len() as u8
    }

    fn name_index(&self, name: &str) -> u8 {
        self.players.iter().position(|e| e.1 == name).map_or(0, |i| (i + 1) as u8)
    }

    /// Ends the chunk in progress.
    pub fn flush(&mut self) {
        if self.chunk.is_empty() {
            return;
        }
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::best());
        let _ = gz.write_all(&self.chunk);
        self.chunks.push(gz.finish().unwrap_or_default());
        self.chunk.clear();
    }

    /// Half-float steps from what the reader holds to `v`.
    fn step(out: &mut Vec<u8>, held: &mut [f32; 3], v: [f32; 3]) {
        for i in 0..3 {
            let h = f16_bits(if v[i].is_finite() { v[i] - held[i] } else { 0.0 });
            out.extend(h.to_le_bytes());
            held[i] += f16_value(h);
        }
    }

    pub fn frame(&mut self, f: &Frame, unix_ms: i64) {
        let key = self.index % u32::from(self.keyframe_interval) == 0;
        if key {
            self.flush();
            // The reader starts a keyframe from nothing.
            self.held.clear();
            self.disc_at = [0.0; 3];
            self.disc_vel = [0.0; 3];
        }
        let mut o = std::mem::take(&mut self.chunk);
        o.extend((if key { KEYFRAME } else { DELTA }).to_le_bytes());
        if key {
            o.extend(unix_ms.to_le_bytes());
            self.time_ms = unix_ms;
            o.extend(f.clock.to_le_bytes());
            self.clock = f.clock;
        } else {
            let d = (unix_ms - self.time_ms).clamp(0, 65_535) as u16;
            o.extend(d.to_le_bytes());
            self.time_ms += i64::from(d);
            let c = f.clock - self.clock;
            o.extend(c.to_le_bytes());
            self.clock += c;
        }
        // What is in this frame: 0 status and score, 1 pause, 2 last goal,
        // 3 last throw, 4 the spectator camera, 5 the disc. A keyframe needs
        // all but the goal (the reader has nothing to keep from).
        let status = (f.status, f.blue, f.orange);
        let pause = if f.paused { 1 } else if f.unpausing { 2 } else { 0 };
        let disc = f.disc.unwrap_or_default();
        let disc_src = (disc.xf.pos, smallest_three(disc.xf.ori), disc.vel);
        let mut inc = 0u8;
        if key || status != self.status {
            inc |= 1;
        }
        if key || pause != self.pause {
            inc |= 2;
        }
        if f.last_score.is_some() && (key || f.last_score != self.score) {
            inc |= 4;
        }
        if key {
            inc |= 8 | 16;
        }
        if key || disc_src != self.disc_src {
            inc |= 32;
        }
        o.push(inc);
        if inc & 1 != 0 {
            o.extend([f.status, f.blue, f.orange, 0]);
            self.status = status;
        }
        if inc & 2 != 0 {
            // No restart requests; no team asked for or ended the pause.
            o.extend([0b11_1100, pause, 0, 0, 0, 0]);
            self.pause = pause;
        }
        if inc & 4 != 0 {
            let s = f.last_score.clone().unwrap_or_default();
            o.push(u8::from(!s.blue) | if s.points >= 3 { 4 } else { 0 } | (s.goal_type.min(31) << 3));
            o.push(self.name_index(&s.scorer));
            o.push(self.name_index(&s.assist));
            o.extend(f16_bits(s.speed).to_le_bytes());
            o.extend(f16_bits(s.distance).to_le_bytes());
            self.score = Some(s);
        }
        if inc & 8 != 0 {
            o.extend([0u8; 26]); // the last throw's details: not known to the server
        }
        if inc & 16 != 0 {
            o.extend([0u8; 6]); // the spectator camera: at the origin
            o.extend(smallest_three([0.0, 0.0, 0.0, 1.0]).to_le_bytes());
        }
        if inc & 32 != 0 {
            Self::step(&mut o, &mut self.disc_at, disc.xf.pos);
            o.extend(disc_src.1.to_le_bytes());
            Self::step(&mut o, &mut self.disc_vel, disc.vel);
            self.disc_src = disc_src;
        }
        // Teams: who has the disc (no team stats), then their players.
        let poss = |t: u8| f.players.iter().any(|p| p.team == t && p.possession);
        o.push(u8::from(poss(0)) | u8::from(poss(1)) << 1);
        let mut now = std::collections::HashMap::new();
        for team in 0..3u8 {
            let mut list: Vec<&PlayerFrame> = f.players.iter().filter(|p| p.team.min(2) == team).collect();
            // One entry an id: the reader finds players by id.
            list.retain(|p| !now.contains_key(&p.id));
            list.truncate(255);
            o.push(list.len() as u8);
            for p in list {
                let idx = self.file_index(p);
                o.push(idx);
                o.push(p.slot.min(255) as u8);
                // Not in the last frame: the reader starts them from nothing.
                let old = self.held.get(&p.id).cloned();
                let new = old.is_none();
                let mut h = old.unwrap_or_default();
                let rot = [smallest_three(p.head.ori), smallest_three(p.body.ori), smallest_three(p.lhand.ori), smallest_three(p.rhand.ori)];
                let mut state = u8::from(p.possession) | u8::from(p.stunned) << 2;
                if new || p.stats != h.src_stats {
                    state |= 32;
                }
                if new || i32::from(p.ping) != h.ping {
                    state |= 64;
                }
                if new || p.vel != h.src_vel {
                    state |= 128;
                }
                o.push(state);
                if state & 32 != 0 {
                    let (s, w) = (&p.stats, &mut h.stats);
                    let d = |a: u32, b: &mut u32| {
                        let v = a.saturating_sub(*b).min(255);
                        *b += v;
                        v as u8
                    };
                    let bytes = [
                        d(s.assists, &mut w.assists), d(s.blocks, &mut w.blocks), d(s.catches, &mut w.catches), d(s.goals, &mut w.goals),
                        d(s.interceptions, &mut w.interceptions), d(s.passes, &mut w.passes), d(s.points, &mut w.points),
                        d(s.saves, &mut w.saves), d(s.steals, &mut w.steals), d(s.shots_taken, &mut w.shots_taken),
                    ];
                    o.extend(bytes);
                    let hp = f16_bits(s.possession_s - w.possession_s);
                    o.extend(hp.to_le_bytes());
                    w.possession_s += f16_value(hp);
                    let st = s.stuns.saturating_sub(w.stuns).min(65_535);
                    o.extend((st as u16).to_le_bytes());
                    w.stuns += st;
                    h.src_stats = p.stats;
                }
                if state & 64 != 0 {
                    let dp = (i32::from(p.ping) - h.ping).clamp(-32_768, 32_767) as i16;
                    o.extend(dp.to_le_bytes());
                    o.extend([0u8; 2]); // packet loss: not known
                    o.extend([255u8, 255]); // what each hand holds: not known
                    h.ping += i32::from(dp);
                }
                if state & 128 != 0 {
                    Self::step(&mut o, &mut h.vel, p.vel);
                    h.src_vel = p.vel;
                }
                let parts = [p.head.pos, p.body.pos, p.lhand.pos, p.rhand.pos];
                let mut pose = 0u8;
                for i in 0..4 {
                    if new || parts[i] != h.src_at[i] {
                        pose |= 1 << (2 * i);
                    }
                    if new || rot[i] != h.rot[i] {
                        pose |= 2 << (2 * i);
                    }
                }
                o.push(pose);
                for i in 0..4 {
                    if pose & (1 << (2 * i)) != 0 {
                        Self::step(&mut o, &mut h.at[i], parts[i]);
                        h.src_at[i] = parts[i];
                    }
                    if pose & (2 << (2 * i)) != 0 {
                        o.extend(rot[i].to_le_bytes());
                        h.rot[i] = rot[i];
                    }
                }
                now.insert(p.id, h);
            }
        }
        self.held = now;
        o.push(0); // no bones
        self.chunk = o;
        self.index += 1;
    }

    /// The whole file: header, chunk sizes, chunks.
    pub fn finish(mut self, h: &Header) -> Vec<u8> {
        self.flush();
        let mut o = Vec::new();
        o.push(FORMAT_VERSION);
        o.extend(self.keyframe_interval.to_le_bytes());
        o.push(GZIP);
        put_ascii(&mut o, &h.client, 64);
        o.extend(session_bytes(&h.session));
        o.extend(h.ip);
        o.push(self.players.len() as u8);
        for (_, name, _, _) in &self.players {
            put_ascii(&mut o, name, 64);
        }
        for (id, ..) in &self.players {
            o.extend(id.to_le_bytes());
        }
        o.extend(self.players.iter().map(|p| p.2));
        o.extend(self.players.iter().map(|p| p.3));
        o.push(0); // rounds
        o.push(0); // round scores
        o.push(u8::from(h.private) | MAP_ARENA << 1);
        o.extend((self.chunks.len() as u32).to_le_bytes());
        for c in &self.chunks {
            o.extend((c.len() as u32).to_le_bytes());
        }
        for c in &self.chunks {
            o.extend(c);
        }
        o
    }
}

// ── Settings ────────────────────────────────────────────────────────────────

/// Which matches are recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    All,
    Public,
    Private,
}

pub fn parse_which(s: &str) -> Result<Which, String> {
    match s.to_ascii_lowercase().as_str() {
        "all" => Ok(Which::All),
        "public" => Ok(Which::Public),
        "private" => Ok(Which::Private),
        _ => Err(format!("{s}: expected all, public or private")),
    }
}

/// Where finished replays go: the replay bot's upload endpoint, with the
/// key the bot gave this hoster. The bot's own token never leaves the bot.
#[derive(Clone)]
pub struct Upload {
    /// `https://...` (plain `http` only to this machine).
    pub url: String,
    /// The key's public half: names the hoster to the bot.
    pub key_id: String,
    /// The secret half: signs each upload, never sent.
    pub secret: String,
}

/// A hoster key as the bot hands it out: `erk_<id>.<secret>`.
pub fn parse_key(k: &str) -> Result<(String, String), String> {
    let k = k.trim();
    let rest = k.strip_prefix("erk_").ok_or("a replay key starts with erk_")?;
    let (id, secret) = rest.split_once('.').ok_or("a replay key is erk_<id>.<secret>")?;
    let ok = |s: &str, n: usize| s.len() >= n && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !ok(id, 8) || !ok(secret, 32) {
        return Err("malformed replay key".into());
    }
    Ok((id.to_string(), secret.to_string()))
}

/// The bot's address, as given (`https://host` or `https://host/replays`,
/// as the bot itself prints it): the upload endpoint, `.../replays`.
pub fn check_url(u: &str) -> Result<String, String> {
    let u = u.trim().trim_end_matches('/');
    let u = u.strip_suffix("/replays").unwrap_or(u);
    let local = ["http://127.0.0.1", "http://localhost", "http://[::1]"].iter().any(|p| u.starts_with(p));
    if u.starts_with("https://") || local {
        Ok(u.to_string())
    } else {
        Err("the replay bot's URL must be https:// (http only to this machine)".into())
    }
}

pub struct Settings {
    pub dir: PathBuf,
    pub hz: u32,
    pub which: Which,
    /// Matches shorter than this are not kept (everyone left at once).
    pub min_secs: u32,
    /// Replays older than this many days are deleted (0: kept for good).
    pub keep_days: u32,
    pub upload: Option<Upload>,
}

static SETTINGS: OnceLock<Settings> = OnceLock::new();

/// Turns recording on (once, at start).
pub fn configure(mut s: Settings) {
    s.hz = s.hz.clamp(1, 240);
    let _ = SETTINGS.set(s);
}

/// Frames a second, when recording is on.
pub fn rate() -> Option<u32> {
    SETTINGS.get().map(|s| s.hz)
}

/// Whether a match of this kind is recorded.
pub fn records(private: bool) -> bool {
    SETTINGS.get().is_some_and(|s| match s.which {
        Which::All => true,
        Which::Public => !private,
        Which::Private => private,
    })
}

// ── The match summary (the Discord post) ────────────────────────────────────

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct PlayerLine {
    pub slot: u16,
    pub team: u8,
    pub name: String,
    /// `stats::Stat` order: points, assists, saves, stuns, possession (s),
    /// steals, shots on goal, interceptions, goals, blocks, catches, passes.
    pub stats: [u32; 12],
    /// Gone before the match ended (their last stats kept), and when (s
    /// into the recording).
    pub left: bool,
    pub left_at_s: f32,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct GoalLine {
    /// Seconds into the match (the replay's own time).
    pub at_s: f32,
    pub clock: f32,
    pub blue: bool,
    pub kind: &'static str,
    pub points: u32,
    pub scorer: String,
    pub assist: String,
    pub speed: f32,
    pub distance: f32,
}

#[derive(Clone, Debug, serde::Serialize)]
pub struct FlagLine {
    pub at_s: f32,
    pub clock: f32,
    pub slot: Option<u16>,
    pub name: String,
    pub check: &'static str,
    pub detail: String,
}

#[derive(Clone, Debug, Default, serde::Serialize)]
pub struct Summary {
    /// The server that recorded it (`echo-rust-server <version>`).
    pub recorder: String,
    pub lobby: String,
    pub map: String,
    pub private: bool,
    pub blue: u32,
    pub orange: u32,
    /// How it ended: "time up", "mercy rule", "players left", ...
    pub ended: String,
    pub players: Vec<PlayerLine>,
    pub goals: Vec<GoalLine>,
    pub flags: Vec<FlagLine>,
}

// ── Recording ───────────────────────────────────────────────────────────────

/// Replays bigger than this are kept but not uploaded.
const UPLOAD_MAX_FILE: u64 = 24 * 1024 * 1024;

enum Msg {
    Frame(Box<Frame>, i64),
    End(Option<Box<Summary>>, u32),
}

/// One match's file. Frames are encoded on a thread of its own; the file is
/// written whole when the match ends (its player list comes first).
pub struct Recorder {
    tx: Option<mpsc::Sender<Msg>>,
    started: Instant,
    pub frames: u32,
    pub path: PathBuf,
    summary: Option<Box<Summary>>,
}

impl Recorder {
    /// Starts a match's replay, `<dir>/<utc time>_<lobby>.butter` when done.
    pub fn start(header: Header, lobby: &str) -> Option<Recorder> {
        let s = SETTINGS.get()?;
        if let Err(e) = std::fs::create_dir_all(&s.dir) {
            warn!(dir = %s.dir.display(), error = %e, "replay: no folder");
            return None;
        }
        prune(&s.dir, s.keep_days);
        let path = s.dir.join(format!("{}_{lobby}.butter", chrono_like_stamp()));
        let (tx, rx) = mpsc::channel::<Msg>();
        let p = path.clone();
        // Spark's keyframe spacing at 60 Hz: a 5 s chunk.
        let interval = (s.hz * 5).clamp(1, u32::from(u16::MAX)) as u16;
        std::thread::Builder::new().name("replay".into()).spawn(move || write_thread(header, interval, rx, p)).ok()?;
        Some(Recorder { tx: Some(tx), started: Instant::now(), frames: 0, path, summary: None })
    }

    pub fn elapsed_ms(&self) -> u32 {
        self.started.elapsed().as_millis().min(u128::from(u32::MAX)) as u32
    }

    pub fn elapsed_s(&self) -> f32 {
        self.started.elapsed().as_secs_f32()
    }

    pub fn frame(&mut self, f: Frame) {
        self.frames += 1;
        if let Some(tx) = &self.tx {
            let _ = tx.send(Msg::Frame(Box::new(f), unix_ms()));
        }
    }

    /// What the post says about the match, when the file is done.
    pub fn set_summary(&mut self, s: Summary) {
        self.summary = Some(Box::new(s));
    }
}

impl Drop for Recorder {
    /// The thread finishes the file (and sends it to the bot).
    fn drop(&mut self) {
        let ms = self.elapsed_ms();
        if let Some(tx) = self.tx.take() {
            let _ = tx.send(Msg::End(self.summary.take(), ms));
        }
        info!(path = %self.path.display(), frames = self.frames, secs = ms / 1000, "replay: match recorded");
    }
}

fn unix_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as i64).unwrap_or(0)
}

fn write_thread(header: Header, interval: u16, rx: mpsc::Receiver<Msg>, path: PathBuf) {
    let mut enc = Encoder::new(interval);
    let mut end = None;
    for m in rx.iter() {
        match m {
            Msg::Frame(f, at) => enc.frame(&f, at),
            Msg::End(s, ms) => {
                end = Some((s, ms));
                break;
            }
        }
    }
    let Some(s) = SETTINGS.get() else { return };
    let (summary, ms) = end.unwrap_or((None, 0));
    if ms < s.min_secs.saturating_mul(1000) || enc.frames() == 0 {
        info!(path = %path.display(), secs = ms / 1000, min = s.min_secs, "replay: match too short, not kept");
        return;
    }
    let frames = enc.frames();
    let mut bytes = enc.finish(&header);
    if let Some(sum) = summary.and_then(|s| serde_json::to_vec(&s).ok()) {
        bytes.extend(&sum);
        bytes.extend((sum.len() as u32).to_le_bytes());
        bytes.extend(SUMMARY_MAGIC);
    }
    // Whole or not at all: a half-written file never has the name.
    let part = path.with_extension("butter.part");
    if let Err(e) = std::fs::write(&part, &bytes).and_then(|_| std::fs::rename(&part, &path)) {
        warn!(path = %path.display(), error = %e, "replay: writing failed");
        let _ = std::fs::remove_file(&part);
        return;
    }
    info!(path = %path.display(), bytes = bytes.len(), frames, "replay: file written");
    if let Some(u) = &s.upload {
        if bytes.len() as u64 > UPLOAD_MAX_FILE {
            warn!(path = %path.display(), bytes = bytes.len(), "replay: too big to upload, kept here");
            return;
        }
        match upload(u, &path) {
            Ok(()) => info!(path = %path.display(), "replay: uploaded to the replay bot"),
            Err(e) => warn!(path = %path.display(), error = %e, "replay: upload failed (kept here)"),
        }
    }
}

fn file_name(p: &std::path::Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// Deletes replays older than `days` (0: none).
fn prune(dir: &std::path::Path, days: u32) {
    if days == 0 {
        return;
    }
    let max = Duration::from_secs(u64::from(days) * 86_400);
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x == "butter")
            && let Ok(m) = e.metadata()
            && m.modified().ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age > max)
        {
            match std::fs::remove_file(&p) {
                Ok(()) => info!(path = %p.display(), days, "replay: old replay deleted"),
                Err(e) => warn!(path = %p.display(), error = %e, "replay: old replay not deleted"),
            }
        }
    }
}

// ── Upload to the replay bot ────────────────────────────────────────────────

/// What the bot checks an upload by: HMAC-SHA256 with the key's secret over
/// `"echo-replay-v1\n{key id}\n{unix seconds}\n{sha256 of the body, hex}"`,
/// lowercase hex. The bot refuses an old timestamp (5 min) or a body it has
/// already seen, so a captured upload can't be sent again.
pub fn signature(secret: &str, key_id: &str, unix: u64, body: &[u8]) -> String {
    use hmac::{Hmac, Mac};
    use sha2::{Digest, Sha256};
    let digest = hex_lower(&Sha256::digest(body));
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(secret.as_bytes()).expect("hmac takes any key");
    mac.update(format!("echo-replay-v1\n{key_id}\n{unix}\n{digest}").as_bytes());
    hex_lower(&mac.finalize().into_bytes())
}

fn hex_lower(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Sends the finished file (only the file: the bot reads everything it
/// posts from it). Three tries, a minute apart.
fn upload(u: &Upload, path: &std::path::Path) -> anyhow::Result<()> {
    let body = std::fs::read(path)?;
    let name = file_name(path);
    let mut last = String::new();
    for attempt in 0..3 {
        if attempt > 0 {
            std::thread::sleep(Duration::from_secs(60));
        }
        let unix = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
        let r = ureq::post(&format!("{}/replays", u.url))
            .set("Content-Type", "application/octet-stream")
            .set("X-Echo-Key", &u.key_id)
            .set("X-Echo-Time", &unix.to_string())
            .set("X-Echo-Signature", &signature(&u.secret, &u.key_id, unix, &body))
            .set("X-Echo-File", &name)
            .timeout(Duration::from_secs(120))
            .send_bytes(&body);
        match r {
            Ok(_) => return Ok(()),
            // Refused for good: wrong key, revoked, not a valid replay.
            Err(ureq::Error::Status(code @ (400..=499), resp)) => {
                let text = resp.into_string().unwrap_or_default();
                anyhow::bail!("the replay bot refused it ({code}): {}", clip(text, 300));
            }
            Err(e) => {
                last = e.to_string();
                warn!(path = %path.display(), attempt = attempt + 1, error = %last, "replay: upload try failed");
            }
        }
    }
    anyhow::bail!("the replay bot unreachable: {last}")
}

fn clip(mut s: String, max: usize) -> String {
    if s.chars().count() > max {
        s = s.chars().take(max.saturating_sub(1)).collect::<String>() + "…";
    }
    s
}

/// `YYYY-MM-DD_HH-MM-SS` (UTC), without a date crate.
fn chrono_like_stamp() -> String {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = yoe + era * 400 + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}_{:02}-{:02}-{:02}", rem / 3600, rem % 3600 / 60, rem % 60)
}

/// Writes a body record's position, rotation and velocity (the engine's
/// packing; for tests that make records).
#[cfg(test)]
pub fn encode_body(d: &mut [u8], pos: [f32; 3], ori: [f32; 4], vel: [f32; 3]) {
    let mut at = 192 + 11 + 64;
    let mut put = |v: u64, n: usize| {
        for k in 0..n {
            let i = at + k;
            if (v >> k) & 1 == 1 {
                d[i >> 3] |= 1 << (i & 7);
            } else {
                d[i >> 3] &= !(1 << (i & 7));
            }
        }
        at += n;
    };
    let real = |put: &mut dyn FnMut(u64, usize), v: f32, (min, max, step): (f32, f32, f32)| {
        let steps = ((max - min) / step).ceil() as u64;
        put(((v.clamp(min, max) - min) / step).round() as u64, 64 - steps.leading_zeros() as usize);
    };
    for v in pos {
        real(&mut put, v, POS);
    }
    let big = (0..4).max_by(|&i, &j| ori[i].abs().total_cmp(&ori[j].abs())).unwrap_or(3);
    let sign = if ori[big] < 0.0 { -1.0 } else { 1.0 };
    put(big as u64, 2);
    for (i, c) in ori.iter().enumerate() {
        if i != big {
            let t = (c * sign + std::f32::consts::FRAC_1_SQRT_2) / std::f32::consts::SQRT_2;
            put((t.clamp(0.0, 1.0) * 1023.0).round() as u64, 10);
        }
    }
    for v in vel {
        real(&mut put, v, VEL);
    }
}

/// Recording into `dir`, everything kept, no Discord.
#[cfg(test)]
pub fn test_settings(dir: PathBuf) -> Settings {
    Settings { dir, hz: 60, which: Which::All, min_secs: 0, keep_days: 0, upload: None }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Packs fields the way the engine's CBitWriter does (LSB first), for
    /// checking the reader against known values.
    struct W {
        d: [u8; 64],
        at: usize,
    }
    impl W {
        fn put(&mut self, v: u64, n: usize) {
            for k in 0..n {
                if (v >> k) & 1 == 1 {
                    self.d[(self.at + k) >> 3] |= 1 << ((self.at + k) & 7);
                }
            }
            self.at += n;
        }
        fn real(&mut self, v: f32, (min, max, step): (f32, f32, f32)) {
            let steps = ((max - min) / step).ceil() as u64;
            self.put(((v - min) / step).round() as u64, 64 - steps.leading_zeros() as usize);
        }
    }

    /// A player state with these hand offsets (m from the head), the rest
    /// neutral: for tests elsewhere.
    pub fn pose_with_hands(l_off: [f32; 3], r_off: [f32; 3]) -> [u8; 64] {
        let mut w = W { d: [0; 64], at: 128 };
        let mid = (0.5 * 1023.0f32).round() as u64;
        for _ in 0..3 {
            w.put(3, 2);
            for _ in 0..3 {
                w.put(mid, 10);
            }
        }
        for _ in 0..3 {
            w.real(0.0, VEL);
        }
        for _ in 0..28 + 64 {
            w.put(0, 1);
        }
        let pi = std::f32::consts::PI;
        w.real(0.0, (-pi, pi, 1f32.to_radians()));
        w.real(0.0, (-pi, pi, 1f32.to_radians()));
        w.real(1.0, (0.0, 1.775, 0.005));
        for v in l_off.into_iter().chain(r_off) {
            w.real(v, HAND);
        }
        w.d
    }

    /// The disc reader's own layout (`msg::disc_transform`: 19-bit fields
    /// from bit 267, mm with a 250000 bias) decodes the same here.
    #[test]
    fn body_position_matches_the_disc_reader() {
        let mut w = W { d: [0; 64], at: 267 };
        for v in [1.234f32, -2.5, 36.0] {
            w.real(v, POS);
        }
        // Identity rotation: largest is w (index 3), the others 0.
        let mid = (0.5 * 1023.0f32).round() as u64;
        w.put(3, 2);
        for _ in 0..3 {
            w.put(mid, 10);
        }
        for v in [1.0f32, 0.0, -3.0] {
            w.real(v, VEL);
        }
        let b = decode_body(&w.d).unwrap();
        for (a, e) in b.pos.iter().zip([1.234f32, -2.5, 36.0]) {
            assert!((a - e).abs() < 0.0006, "{a} vs {e}");
        }
        assert!(b.ori[3] > 0.999, "{:?}", b.ori);
        assert_eq!(b.vel, [1.0, 0.0, -3.0]);
        let (_, x, y, z) = {
            let mut d = w.d;
            d[4..8].copy_from_slice(&super::super::msg::DISC_OBJECT_ID.to_le_bytes());
            super::super::msg::disc_transform(&d).unwrap()
        };
        assert_eq!((x, y, z), (1234, -2500, 36000));
    }

    #[test]
    fn hands_are_head_plus_offset() {
        let mut w = W { d: [0; 64], at: 128 };
        let mid = (0.5 * 1023.0f32).round() as u64;
        for _ in 0..3 {
            w.put(3, 2);
            for _ in 0..3 {
                w.put(mid, 10);
            }
        }
        for _ in 0..3 {
            w.real(0.0, VEL);
        }
        for _ in 0..28 + 64 {
            w.put(0, 1);
        }
        let pi = std::f32::consts::PI;
        w.real(0.0, (-pi, pi, 1f32.to_radians()));
        w.real(0.0, (-pi, pi, 1f32.to_radians()));
        w.real(1.0, (0.0, 1.775, 0.005));
        for v in [-0.2f32, -0.4, 0.1, 0.25, -0.4, 0.1] {
            w.real(v, HAND);
        }
        let p = decode_pose(&w.d).unwrap();
        assert!((p.l_off[0] + 0.2).abs() < 0.0006 && (p.r_off[0] - 0.25).abs() < 0.0006, "{p:?}");
        let body = Body { pos: [10.0, 2.0, -30.0], ori: [0.0, 0.0, 0.0, 1.0], vel: [0.0; 3] };
        let (head, body_xf, l, _) = poses(&body, Some(&p));
        assert!((l.pos[0] - 9.8).abs() < 0.001 && (l.pos[1] - 1.6).abs() < 0.001, "{l:?}");
        assert_eq!(body_xf.pos, head.pos, "body at the head, as Spark's");
    }

    #[test]
    fn keys_and_urls_are_checked() {
        let (id, secret) = parse_key("erk_host1234.0123456789abcdef0123456789abcdef").unwrap();
        assert_eq!((id.as_str(), secret.len()), ("host1234", 32));
        assert!(parse_key("host1234.0123456789abcdef0123456789abcdef").is_err(), "no prefix");
        assert!(parse_key("erk_host1234.short").is_err(), "secret too short");
        assert!(parse_key("erk_host 234.0123456789abcdef0123456789abcdef").is_err());
        assert!(check_url("https://bot.example/").is_ok());
        assert!(check_url("http://127.0.0.1:8080").is_ok());
        assert!(check_url("http://bot.example").is_err(), "plain http off this machine");
        // As the bot prints it, with or without the endpoint: the same base.
        assert_eq!(check_url("https://bot.example/replays").unwrap(), "https://bot.example");
        assert_eq!(check_url("https://bot.example/replays/").unwrap(), "https://bot.example");
    }

    /// The vector the bot checks against (any language's HMAC-SHA256 gives it).
    #[test]
    fn upload_signature_vector() {
        let sig = signature("0123456789abcdef0123456789abcdef", "host1234", 1_765_000_000, b"replay bytes");
        println!("signature vector: {sig}");
        assert_eq!(sig.len(), 64);
        assert_ne!(sig, signature("0123456789abcdef0123456789abcdef", "host1234", 1_765_000_001, b"replay bytes"), "the time is signed");
        assert_ne!(sig, signature("0123456789abcdef0123456789abcdef", "host1234", 1_765_000_000, b"replay byteZ"), "the body is signed");
    }

    /// The viewer's `DecompressorV3.FromBytes`, step for step: what it would
    /// make of a file (a frame's status, clock, score, disc and players).
    pub struct Read {
        pub players: Vec<String>,
        pub map: u8,
        pub frames: Vec<ReadFrame>,
        pub summary: Option<String>,
    }
    #[derive(Clone, Default)]
    pub struct ReadFrame {
        pub key: bool,
        pub time_ms: i64,
        pub clock: f32,
        pub status: u8,
        pub score: (u8, u8),
        pub disc: [f32; 3],
        pub disc_rot: [f32; 4],
        pub last_scorer: Option<String>,
        /// (team, name, id, head, head rotation, left hand, stats goals, saves, ping)
        pub players: Vec<(u8, String, i64, [f32; 3], [f32; 4], [f32; 3], u32, u32, i32)>,
    }

    pub fn read(b: &[u8]) -> Read {
        use std::io::Read as _;
        struct Cur<'a> {
            b: &'a [u8],
            at: usize,
        }
        impl<'a> Cur<'a> {
            fn take(&mut self, n: usize) -> &'a [u8] {
                let s = &self.b[self.at..self.at + n];
                self.at += n;
                s
            }
            fn ascii(&mut self) -> String {
                let mut s = String::new();
                loop {
                    let c = self.take(1)[0];
                    if c == 0 {
                        break s;
                    }
                    s.push(c as char);
                }
            }
            fn u32(&mut self) -> u32 {
                u32::from_le_bytes(self.take(4).try_into().unwrap())
            }
        }
        let mut c = Cur { b, at: 0 };
        assert_eq!(c.take(1)[0], 3, "format version");
        c.take(2);
        assert_eq!(c.take(1)[0], 1, "gzip");
        c.ascii();
        c.take(20);
        let n = usize::from(c.take(1)[0]);
        let players: Vec<String> = (0..n).map(|_| c.ascii()).collect();
        let ids: Vec<i64> = (0..n).map(|_| i64::from_le_bytes(c.take(8).try_into().unwrap())).collect();
        c.take(2 * n + 2);
        let map = c.take(1)[0];
        let chunks = c.u32() as usize;
        let sizes: Vec<usize> = (0..chunks).map(|_| c.u32() as usize).collect();
        let mut frames: Vec<ReadFrame> = Vec::new();
        for size in sizes {
            let mut raw = Vec::new();
            flate2::read::GzDecoder::new(c.take(size)).read_to_end(&mut raw).unwrap();
            let i = std::cell::Cell::new(0usize);
            let mut r = |n: usize| {
                let a = i.get();
                i.set(a + n);
                raw[a..a + n].to_vec()
            };
            let h = |v: Vec<u8>| f16_value(u16::from_le_bytes([v[0], v[1]]));
            let v3 = |r: &mut dyn FnMut(usize) -> Vec<u8>| [h(r(2)), h(r(2)), h(r(2))];
            let rot = |r: &mut dyn FnMut(usize) -> Vec<u8>| read_smallest_three(u32::from_le_bytes(r(4).try_into().unwrap()));
            while i.get() < raw.len() {
                let mark = u16::from_le_bytes(r(2).try_into().unwrap());
                assert!(mark == KEYFRAME || mark == DELTA, "frame marker");
                let key = mark == KEYFRAME;
                let last = if key { None } else { Some(frames.last().expect("a keyframe first").clone()) };
                let mut f = ReadFrame { key, ..Default::default() };
                f.time_ms = if key { i64::from_le_bytes(r(8).try_into().unwrap()) } else { last.as_ref().unwrap().time_ms + i64::from(u16::from_le_bytes(r(2).try_into().unwrap())) };
                f.clock = f32::from_le_bytes(r(4).try_into().unwrap()) + last.as_ref().map_or(0.0, |l| l.clock);
                let inc = r(1)[0];
                if inc & 1 != 0 {
                    let s = r(4);
                    f.status = s[0];
                    f.score = (s[1], s[2]);
                } else {
                    let l = last.as_ref().unwrap();
                    f.status = l.status;
                    f.score = l.score;
                }
                if inc & 2 != 0 {
                    r(6);
                }
                f.last_scorer = last.as_ref().and_then(|l| l.last_scorer.clone());
                if inc & 4 != 0 {
                    let s = r(7);
                    f.last_scorer = Some(if s[1] == 0 { "[INVALID]".into() } else { players[usize::from(s[1]) - 1].clone() });
                }
                if inc & 8 != 0 {
                    r(26);
                }
                if inc & 16 != 0 {
                    r(10);
                }
                if inc & 32 != 0 {
                    let p = v3(&mut r);
                    let base = last.as_ref().map_or([0.0; 3], |l| l.disc);
                    f.disc = [p[0] + base[0], p[1] + base[1], p[2] + base[2]];
                    f.disc_rot = rot(&mut r);
                    v3(&mut r);
                } else {
                    f.disc = last.as_ref().map_or([0.0; 3], |l| l.disc);
                    f.disc_rot = last.as_ref().map_or([0.0; 4], |l| l.disc_rot);
                }
                let team_bits = r(1)[0];
                for team in 0..3u8 {
                    assert_eq!(team_bits & (4 << team), 0, "no team stats");
                    let count = r(1)[0];
                    for _ in 0..count {
                        let idx = usize::from(r(1)[0]);
                        r(1);
                        let (name, id) = (players[idx - 1].clone(), ids[idx - 1]);
                        let old = last.as_ref().and_then(|l| l.players.iter().find(|p| p.2 == id).cloned());
                        let st = r(1)[0];
                        let (mut goals, mut saves) = old.as_ref().map_or((0, 0), |o| (o.6, o.7));
                        if st & 32 != 0 {
                            let s = r(14);
                            goals += u32::from(s[3]);
                            saves += u32::from(s[7]);
                        }
                        let mut ping = old.as_ref().map_or(0, |o| o.8);
                        if st & 64 != 0 {
                            let s = r(6);
                            ping += i32::from(i16::from_le_bytes([s[0], s[1]]));
                        } else {
                            assert!(old.is_some(), "the reader would fail: no ping and no last frame");
                        }
                        if st & 128 != 0 {
                            v3(&mut r);
                        }
                        let pose = r(1)[0];
                        let mut head = old.as_ref().map(|o| o.3);
                        let mut head_rot = old.as_ref().map(|o| o.4);
                        let mut lh = old.as_ref().map(|o| o.5);
                        for part in 0..4 {
                            if pose & (1 << (2 * part)) != 0 {
                                let d = v3(&mut r);
                                let base = match part {
                                    0 => head.unwrap_or([0.0; 3]),
                                    2 => lh.unwrap_or([0.0; 3]),
                                    _ => [0.0; 3],
                                };
                                let v = [d[0] + base[0], d[1] + base[1], d[2] + base[2]];
                                if part == 0 {
                                    head = Some(v);
                                } else if part == 2 {
                                    lh = Some(v);
                                }
                            } else if part == 0 {
                                assert!(old.is_some(), "the reader would fail: no head and no last frame");
                            }
                            if pose & (2 << (2 * part)) != 0 {
                                let q = rot(&mut r);
                                if part == 0 {
                                    head_rot = Some(q);
                                }
                            }
                        }
                        f.players.push((team, name, id, head.unwrap(), head_rot.unwrap_or([0.0, 0.0, 0.0, 1.0]), lh.unwrap_or([0.0; 3]), goals, saves, ping));
                    }
                }
                assert_eq!(r(1)[0] & 1, 0, "no bones");
                frames.push(f);
            }
        }
        let rest = &b[c.at..];
        let summary = (rest.len() >= 8 && &rest[rest.len() - 4..] == SUMMARY_MAGIC).then(|| {
            let n = u32::from_le_bytes(rest[rest.len() - 8..rest.len() - 4].try_into().unwrap()) as usize;
            String::from_utf8(rest[rest.len() - 8 - n..rest.len() - 8].to_vec()).unwrap()
        });
        Read { players, map, frames, summary }
    }

    #[test]
    fn halves_match_system_half() {
        for v in [0.0f32, 1.0, -2.5, 0.000_123, 65_504.0, 1e-7, 0.1, -36.25, 1.000_49] {
            let h = f16_bits(v);
            let back = f16_value(h);
            let tol = (v.abs() * 0.001).max(6e-8);
            assert!((back - v).abs() <= tol, "{v} -> {h:#06x} -> {back}");
        }
        assert_eq!(f16_bits(1.0), 0x3c00);
        assert_eq!(f16_bits(-2.0), 0xc000);
        assert_eq!(f16_bits(1e6), 0x7c00, "too big: infinity, as System.Half");
    }

    #[test]
    fn rotations_survive_smallest_three() {
        for q in [[0.0f32, 0.0, 0.0, 1.0], [0.0, 0.707_106_8, 0.0, 0.707_106_8], [0.1, -0.8, 0.3, -0.5], [-0.9, 0.1, 0.2, 0.37]] {
            let n = q.iter().map(|c| c * c).sum::<f32>().sqrt();
            let q = q.map(|c| c / n);
            let r = read_smallest_three(smallest_three(q));
            // The same rotation (q and -q are one).
            let dot: f32 = q.iter().zip(r).map(|(a, b)| a * b).sum();
            assert!(dot.abs() > 0.9995, "{q:?} -> {r:?}");
        }
    }

    fn moving(slot: u16, team: u8, t: f32) -> PlayerFrame {
        let a = t * 0.7 + f32::from(slot);
        let ori = [0.0, (a / 2.0).sin(), 0.0, (a / 2.0).cos()];
        let head = Xf { pos: [10.0 * a.sin(), 1.5 + 0.1 * a.cos(), -30.0 + t * 0.9], ori };
        let at = |d: f32| Xf { pos: [head.pos[0] + d, head.pos[1] - 0.4, head.pos[2]], ori };
        PlayerFrame {
            slot,
            team,
            id: 1000 + i64::from(slot),
            name: format!("Player{slot}"),
            number: slot as u8,
            level: 50,
            head,
            body: head,
            lhand: at(-0.25),
            rhand: at(0.25),
            vel: [1.0, 0.0, 0.9],
            possession: slot == 0 && t > 2.0,
            stunned: false,
            ping: 30 + slot,
            stats: Stats { goals: u32::from(t > 5.0 && slot == 0), saves: u32::from(t > 7.0 && slot == 2), ..Default::default() },
        }
    }

    /// Ten seconds at 60 Hz: a player who leaves and comes back, a goal,
    /// several chunks. What the viewer reads back is what went in, with
    /// no drift over the chunk.
    #[test]
    fn a_file_reads_back_as_the_viewer_reads_it() {
        let mut enc = Encoder::new(300);
        let mut sent = Vec::new();
        for i in 0..600u32 {
            let t = i as f32 / 60.0;
            let mut players: Vec<PlayerFrame> = (0..4).map(|s| moving(s, (s / 2) as u8, t)).collect();
            if (200..260).contains(&i) {
                players.remove(3); // left for a second
            }
            let f = Frame {
                status: if t < 5.0 { status::PLAYING } else { status::SCORE },
                clock: 300.0 - t,
                blue: u8::from(t >= 5.0) * 2,
                orange: 0,
                disc: Some(Disc { xf: Xf { pos: [0.0, 0.0, t * 7.0], ori: [0.0, 0.0, 0.0, 1.0] }, vel: [0.0, 0.0, 7.0] }),
                last_score: (t >= 5.0).then(|| LastScore { blue: true, points: 2, goal_type: goal::INSIDE_SHOT, scorer: "Player0".into(), assist: String::new(), speed: 7.0, distance: 20.0 }),
                players,
                ..Default::default()
            };
            enc.frame(&f, 1_765_000_000_000 + i64::from(i) * 1000 / 60);
            sent.push(f);
        }
        let mut bytes = enc.finish(&Header { session: "0123abcd-0000-1111-2222-333344445555".into(), client: "SERVER".into(), ..Default::default() });
        bytes.extend(b"{\"x\":1}");
        bytes.extend(7u32.to_le_bytes());
        bytes.extend(SUMMARY_MAGIC);
        let r = read(&bytes);
        assert_eq!(r.players, ["Player0", "Player1", "Player2", "Player3"]);
        assert_eq!(r.map, 2 << 1);
        assert_eq!(r.frames.len(), 600);
        assert_eq!(r.frames.iter().filter(|f| f.key).count(), 2);
        assert_eq!(r.summary.as_deref(), Some("{\"x\":1}"));
        let mut worst = 0f32;
        for (f, s) in r.frames.iter().zip(&sent) {
            assert_eq!(f.status, s.status);
            assert_eq!(f.score, (s.blue, s.orange));
            assert!((f.clock - s.clock).abs() < 1e-3, "{} {}", f.clock, s.clock);
            assert!((f.disc[2] - s.disc.unwrap().xf.pos[2]).abs() < 0.02);
            assert_eq!(f.players.len(), s.players.len());
            for (p, q) in f.players.iter().zip(&s.players) {
                assert_eq!(p.1, q.name);
                assert_eq!((p.6, p.7, p.8), (q.stats.goals, q.stats.saves, i32::from(q.ping)));
                for k in 0..3 {
                    worst = worst.max((p.3[k] - q.head.pos[k]).abs()).max((p.5[k] - q.lhand.pos[k]).abs());
                }
                let dot: f32 = p.4.iter().zip(q.head.ori).map(|(a, b)| a * b).sum();
                assert!(dot.abs() > 0.999);
            }
            if s.last_score.is_some() {
                assert_eq!(f.last_scorer.as_deref(), Some("Player0"));
            }
        }
        // Half-float steps from the reader's own value: off by under 2 cm
        // at 40 m (a half's step there), not growing over the chunk.
        assert!(worst < 0.02, "worst position error {worst} m");
        println!("600 frames, 4 players: {} bytes", bytes.len());
    }
}
