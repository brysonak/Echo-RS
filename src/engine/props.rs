//! The social lobby's loose objects: its three discs, the toys, the Fury.
//!
//! From a native recording (`captures/native-match-20261116`). A
//! `SR15NetPhysicsSimStateEvent` for one of the lobby's object sets is
//! `[owner u32][set id u32][time µs u64: the frame's][records * 80 u32][0 u32]`
//! then one 284-bit record per object, bit-packed, padded to 8 bytes:
//!
//! | bits | |
//! |---|---|
//! | 0..8 | touch generation (the grant's low nibble) |
//! | 8 | asleep |
//! | 9 | held in a hand |
//! | 10 | held exclusively |
//! | 11..18 | entry number (the touch request's entry id) |
//! | 75, 94, 113 | position, 19-bit millimetres + 250000 |
//!
//! The native server sends every object no client owns, 45 times a second
//! (owner `ffffffff`): 18 in set `b1c75c04`, 9 in `d33d44b7`. A client that
//! is granted an object sends its record itself from then on, and keeps
//! sending it after letting go.
//!
//! This server cannot simulate them, but it can say where they are: the
//! recorded resting places until somebody takes an object, then, once that
//! player has left, the last record they sent, put to sleep. Without it a
//! player who joined later saw every object where it started, and an object
//! whose owner had left was in a different place for everyone.
//!
//! More of the record (same recording):
//!
//! | bits | |
//! |---|---|
//! | 132..164 | rotation: 2-bit index of the largest of x, y, z, w (left out, positive), then the other three, 10 bits each over ±1/√2 |
//! | 164, 176, 188 | velocity, 12 bits each: `(raw - 1536) / 32` m/s |
//! | 200, 209, 218 | spin, 9 bits each: `raw - 144`, about rad/s, world axes |
//!
//! ## The Fury
//!
//! Entry 2 of `b1c75c04` is the toy ship, entry 3 its controller. The native
//! server flies the ship itself. While the controller's trigger is held
//! (the client sends ComponentEvent `88678f45e3fb8c0e`, then
//! `4879bc8a220df32f` on letting go) the ship thrusts along its own nose:
//! the recorded flight fits `a = 1.40 * nose - 1.31 * v` (top speed about
//! 1.07 m/s). That part is reproduced here.
//!
//! Steering is not native's. In the recording the ship tumbled at 40 to
//! 190 degrees a second and its heading followed neither the controller's
//! orientation nor its turning, so what turns it could not be worked out
//! from one flight. Here the ship turns to face the way the controller
//! faces. It bounces off the lobby's walls and knocks what it hits.
//!
//! ## Whose an object is
//!
//! A client that is granted an object simulates it from then on. Native's
//! server takes one back (`captures/netrec-native-xmas-20261220`) by moving
//! its touch generation on by one and going on from the client's last state,
//! with no message: the client stops within a frame or two. A server that
//! sends the client's own generation back is ignored by it, and the object
//! is then in two places at once.

use super::body::{self, Body, Shape, dot, len};
use super::walls::Walls;
use std::net::SocketAddr;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

const HEAD: usize = 24;
const RECORD_BITS: usize = 284;
const RECORD_BYTES: usize = RECORD_BITS.div_ceil(8);
/// The count word is 80 per record.
const COUNT_UNIT: u32 = 80;
const ASLEEP: usize = 8;
const HELD: usize = 9;
const EXCLUSIVE: usize = 10;
const ENTRY_BIT: usize = 11;
const ENTRY_BITS: usize = 7;

const POS_BIT: usize = 75;
const ROT_BIT: usize = 132;
const VEL_BIT: usize = 164;
const SPIN_BIT: usize = 200;

/// The Fury's set, its entry and its controller's.
pub const FURY_SET: u32 = 0xb1c7_5c04;
const FURY: u8 = 2;
const FURY_CONTROLLER: u8 = 3;
/// The combat area's loose props, the ones guns push.
const COMBAT_SET: u32 = 0xfc2b_4526;
/// How near a blast has to come: about a loose object's size (m).
const PROP_RADIUS: f32 = 0.1;
/// A bullet this near a prop's centre hits it (native: hits up to 0.15 m,
/// misses from 0.07 m on, by its shape).
const SHOT_RADIUS: f32 = 0.13;
/// Two objects keep this share of the speed they met at. Not measured: the
/// walls' share.
const KNOCK: f32 = body::RESTITUTION;
/// How much less a knock moves the Fury than a prop.
const FURY_GIVE: f32 = 0.25;
/// Moved further than this in one step, an object was put there: it hit
/// nothing on the way (m).
const JUMP: f32 = 1.5;
/// A Fury a player knocked (not in a hand) is the server's again after this:
/// its script's own `transfer_to_server_start_time` and limit.
const FURY_BACK: Duration = Duration::from_secs(1);
/// The fastest the wire's velocity goes (m/s, each axis), less a little.
const PROP_SPEED_MAX: f32 = 78.0;
/// A bullet that has hit nothing is gone after this long.
const BULLET_LIFE: Duration = Duration::from_secs(2);

/// Something fired in the combat area, for the props there.
///
/// Native's server moves them (`captures/netrec-native-srv-1201`: nine hits
/// on the four props): each bullet adds its damage in m/s along its flight
/// (11.0 for a gun of 11; two in a row 22.0), when it gets there, with no
/// spin and no gravity; the prop then drifts and bounces off the level. The
/// recording has no blast on a prop: one pushes away from its centre by the
/// damage it does there, the same rule, not measured.
#[derive(Clone, Copy, Debug)]
pub enum Shot {
    Bullet { at: [f32; 3], velocity: [f32; 3], damage: f32 },
    Blast { at: [f32; 3], radius: f32, damage: f32 },
}

/// A bullet on its way: where, velocity, damage, last stepped, gone at.
type Bullet = ([f32; 3], [f32; 3], f32, Instant, Instant);

/// The controller's trigger, pressed and let go (ComponentEvent symbols).
pub const FURY_ENGINE_ON: u64 = 0x0e8c_fbe3_458f_6788;
pub const FURY_ENGINE_OFF: u64 = 0x2ff3_0d22_8abc_7948;
/// `a = THRUST * nose - DRAG * v` while the trigger is held, fitted to the
/// recorded flight.
const FURY_THRUST: f64 = 1.40;
const FURY_DRAG: f64 = 1.31;
/// Engine off it coasts: native's velocity stays constant for seconds after
/// the release and is still 0.07 m/s fifteen seconds on (1/s).
const FURY_COAST_DRAG: f64 = 0.12;
/// How fast the ship turns to the held controller's facing (1/s). Not native's.
const FURY_TURN: f64 = 4.0;
/// Let go, it keeps turning the way it was, slowing (1/s).
const FURY_SPIN_DRAG: f64 = 0.4;
const FURY_STOPPED: f64 = 0.02;
const FURY_SPIN_STOPPED: f64 = 0.05;

/// The lobby's replicated vars native's server changes (all on the lobby's
/// object, `d09afd15b1c75c04`). The Fury's engine: 1 from the trigger's
/// press to its release; the clients play the engine sound and flames from it.
pub const VAR_FURY_ENGINE: u64 = 0xbec4_d8ed_f6ac_f8f3;
/// The same var in the christmas lobby. Its id is a CSymbol64 of a name
/// holding the controller's net handle: stock's (0x1e) with christmas' (0xf4)
/// in it, by `tools/gen_combat_vars.py`'s `barrier_var`, which gives all 240
/// of the gear stations' vars from one.
pub const VAR_FURY_ENGINE_XMAS: u64 = 0x3be3_b39d_2caf_d9ad;
/// Set when a lobby disc is first grabbed: (set, entry, vars).
const GRAB_VARS: [(u32, u32, &[(u64, u64)]); 3] = [
    // The main disc.
    (0xb1c7_5c04, 0, &[(0x3261_fa72_2679_4279, 1)]),
    // The quarter-court disc (its holder var, `VAR_QC_HOLDER`, is set on every grant).
    (0xd33d_44b7, 0, &[(0xa22d_90ef_70f6_fa83, 1)]),
    // The mini-arena disc.
    (0xd33d_44b7, 1, &[(0xd279_7da9_9ab3_17a5, 1)]),
];

/// The lobby combat room's level scripts, as native's server runs them
/// (`captures/netrec-native-srv-1201`, 2026-11-18): a client's server-only
/// event (sym, net handle) sets a var's low word (the high one stays the
/// baseline's, see [`lo32_var`]). The ability station on 0xc6 (used 0,
/// ready 1). The gear stations' are [`STATION_VARS`].
const LOBBY_REFLEXES: [(u64, u16, u64, u32); 2] = [
    (0xea7a_6e23_ed5c_ace2, 0xc6, 0x01d5_d534_863e_cb0e, 0),
    (0x8a4a_9239_b3d3_06ac, 0xc6, 0x01d5_d534_863e_cb0e, 1),
];

/// The lobby's gear stations (8 sets of 15, one per player slot; SetBits
/// index `set * 15 + slot`), each on net handle `STATION_HANDLE + index`
/// with two vars, 1.0 while its gun is on the stand. Native's server
/// (`captures/netrec-20261208_043130_7844`, every gun taken and put back by
/// two players): taking one, the client sends `STATION_TAKEN_B` then
/// `STATION_TAKEN_A` on the station's handle and both vars go to 0; when
/// its bit is cleared again (another gun taken, or the player gone) both go
/// back to 1.0 with no event from anyone. Without them only PULSAR showed:
/// the others' stands and hands kept the default gun. (The 2026-11-18
/// recording's "area" triggers on 0xa8 and 0xb7 were slot 0's last two.)
const STATION_HANDLE: u16 = 0x4e;
const STATION_TAKEN_A: u64 = 0xfbc0_427a_c211_919e;
const STATION_BACK_A: u64 = 0xfbc0_427a_c211_919f;
const STATION_TAKEN_B: u64 = 0x635d_09de_ff71_64c0;
const STATION_BACK_B: u64 = 0x635d_09de_ff71_64c1;
include!("data/lobby_station_vars.rs");
const ON_STAND: u32 = 0x3f80_0000;

/// A lobby var whose high word is a per-level version: only its low word
/// is ours (the ability station's and the gear stations').
pub fn lo32_var(h: u64) -> bool {
    h == 0x01d5_d534_863e_cb0e || STATION_VARS.iter().any(|&(a, b)| a == h || b == h)
}
/// The lobby combat room's barriers (net handle, var): the var is 0 while the
/// barrier is down, 1 once it respawns. 64/65/66 were seen breaking in the same
/// capture; the rest follow from them by `tools/gen_combat_vars.py`'s
/// `barrier_var` (the handle in decimal), and all 11 are native's baseline vars at 1.
pub const LOBBY_BARRIER_VARS: [(u16, u64); 11] = [
    (58, 0x707e_2294_ceb4_9f36),
    (59, 0x379e_4d91_6ec6_4c78),
    (60, 0x29e6_4cf2_bb83_bb90),
    (61, 0x46a6_d317_a29d_3db0),
    (62, 0x58de_d274_77d8_ca58),
    (63, 0x1f3e_bd71_d7aa_1916),
    (64, 0x7452_cb20_8066_2e3a),
    (65, 0x6a2a_ca43_5523_d9d2),
    (66, 0x2dca_a546_f551_0a9c),
    (67, 0x33b2_a425_2014_fd74),
    (68, 0x5cf2_3bc0_390a_7b54),
];

/// An object whose owner has sent no record of it for this long is the
/// server's again. A client stops sending what it threw once it comes to
/// rest (native's server simulates it from there); still counted as that
/// client's, nobody sent it at all, and a player who joined later saw it
/// where it started.
const SILENCE: Duration = Duration::from_secs(2);

/// An object nobody has touched for this long goes back where it started,
/// as native's lobby does every 5 minutes.
const RESPAWN_UNTOUCHED: Duration = Duration::from_secs(5 * 60);

// -- The quarter court's goal ------------------------------------------------
//
// The goal is `mpl_arena_goal_di_i705` (lobby.fbx): a ring of radius 1.555 m
// at (-53.540, 1.482, -30.910), turned 60 degrees about +Y, so its axis is
// `QC_NORMAL`. Native's server (`captures/netrec-info-20261118`, the session
// of the 14:40:19 "EmitOnFlagBaseScore team(1), point value(2) ... INSIDE
// SHOT" log) took a goal for each pass of the disc (set `d33d44b7`, entry 0)
// through the ring from the front (+normal) to the back: all six goals were
// such passes, 0.09 to 1.02 m from the centre; every other front-to-back pass
// was 1.42 m out or more, and a back-to-front one at 0.34 m did nothing. The
// disc's owner keeps simulating it through the goal (no stop, no reset).
//
// On a goal native:
// - sets `VAR_GAME_STATE` to `LOBBY_ST_GOAL` for 3 s, then back to playing,
//   with `EV_ENABLE_SCORING` on the lobby's scoring module (`OnRoundStartCB`);
// - sent everyone `SR15NetReliablePostScoreUpdate`: team 1, 2 points, goal
//   type 2 (INSIDE SHOT), the owner's handle, no assist, speed (m/s),
//   release-to-goal distance (m), the lobby's clock (s). For three of the six
//   it did not (released from 6.4 to 11.1 m out, 5.6 to 10.9 m to the side;
//   the scoring ones 7.0 to 8.0 m out, 0.8 to 6.1 m to the side): the rule is
//   not known, so here every goal scores.

/// The quarter-court disc: set and entry.
pub const QC_SET: u32 = 0xd33d_44b7;
const QC_ENTRY: u8 = 0;
/// The disc's current simulator, `gen << 16 | slot` (`ffffffff`: the server).
pub const VAR_QC_HOLDER: u64 = 0x1b10_bdc9_62b4_7fcc;
/// The ring's centre, its front (unit, horizontal) and the radius a goal
/// passes within (m; the ring itself is 1.555).
pub const QC_GOAL: [f64; 3] = [-53.540, 1.482, -30.910];
const QC_NORMAL: [f64; 3] = [0.866_025, 0.0, 0.5];
const QC_RADIUS: f64 = 1.2;
/// How long the lobby stays in its goal state.
pub const QC_GOAL_HOLD: Duration = Duration::from_secs(3);
/// The lobby's game state during a goal (native; `ST_PLAYING` otherwise).
pub const LOBBY_ST_GOAL: u64 = 0xb059_068e_f815_8682;

/// The 3-point bubble, `mpl_arena_barrier_3pt_bubble_blue_i4364` (lobby.fbx,
/// material `mpl_score_volume_blue`): a sphere cap of radius 7.97 m (its 2726
/// vertices within 0.2 m) centred 0.7 m behind the ring. A shot let go
/// outside it is a 3-pointer (LONG SHOT), inside a 2-pointer (INSIDE SHOT).
/// Where it was let go is the disc's first free-flight position. Native's
/// six recorded goals were all 2-pointers, let go 6.2 to 8.2 m from the
/// centre (the 8.2 m one at about 15 samples a second), hence the slack.
pub const QC_BUBBLE: [f64; 3] = [-54.106, 1.466, -31.237];
const QC_BUBBLE_RADIUS: f64 = 7.97;
const QC_BUBBLE_SLACK: f64 = 0.3;

/// Points and goal type (`stats::GOAL_*`) for a shot let go at `release`.
fn qc_points(release: Option<[f64; 3]>) -> (u16, u16) {
    let out = release.is_some_and(|a| (0..3).map(|k| (a[k] - QC_BUBBLE[k]).powi(2)).sum::<f64>().sqrt() > QC_BUBBLE_RADIUS + QC_BUBBLE_SLACK);
    if out { (3, super::stats::GOAL_LONG_SHOT) } else { (2, super::stats::GOAL_INSIDE_SHOT) }
}

/// A disc through the quarter court's ring.
#[derive(Clone, Debug, PartialEq)]
pub struct QcGoal {
    /// The client simulating the disc (the shooter).
    pub by: SocketAddr,
    /// 2 or 3 (the bubble).
    pub points: u16,
    pub goal_type: u16,
    pub speed: f32,
    /// From where it was let go to the ring (m), 0 when not seen.
    pub distance: f32,
}

#[derive(Default)]
struct QuarterCourt {
    /// The disc's last reported position.
    last: Option<[f64; 3]>,
    /// Held in the last report.
    held: bool,
    /// Where it was let go: its first free position after a hand.
    release: Option<[f64; 3]>,
    /// In the goal state until then.
    hold_until: Option<Instant>,
    goal: Option<QcGoal>,
    round_start: bool,
}

/// Whether the move a -> b goes through the ring from its front.
fn through_the_ring(a: [f64; 3], b: [f64; 3]) -> bool {
    let side = |p: [f64; 3]| (0..3).map(|k| (p[k] - QC_GOAL[k]) * QC_NORMAL[k]).sum::<f64>();
    let (sa, sb) = (side(a), side(b));
    if !(sa > 0.0 && sb <= 0.0) {
        return false;
    }
    let u = sa / (sa - sb);
    (0..3).map(|k| (a[k] + u * (b[k] - a[k]) - QC_GOAL[k]).powi(2)).sum::<f64>() <= QC_RADIUS * QC_RADIUS
}

fn velocity(r: &Record) -> [f64; 3] {
    [0, 1, 2].map(|k| (f64::from(field(r, VEL_BIT + 12 * k, 12)) - 1536.0) / 32.0)
}

type Record = [u8; RECORD_BYTES];
/// Touch generations go 0..=14 (the session's grants too).
pub const GENERATIONS: u32 = 15;

fn field(r: &[u8], at: usize, n: usize) -> u32 {
    (0..n).fold(0, |v, k| v | u32::from(bit(r, at + k)) << k)
}

fn set_field(r: &mut [u8], at: usize, n: usize, v: u32) {
    for k in 0..n {
        set_bit(r, at + k, v >> k & 1 == 1);
    }
}

fn position(r: &Record) -> [f64; 3] {
    [0, 1, 2].map(|k| (f64::from(field(r, POS_BIT + 19 * k, 19)) - 250_000.0) / 1000.0)
}

fn set_position(r: &mut Record, p: [f64; 3]) {
    for (k, x) in p.iter().enumerate() {
        set_field(r, POS_BIT + 19 * k, 19, (x * 1000.0 + 250_000.0).round().clamp(0.0, 524_287.0) as u32);
    }
}

fn set_velocity(r: &mut Record, v: [f64; 3]) {
    for (k, x) in v.iter().enumerate() {
        set_field(r, VEL_BIT + 12 * k, 12, (x * 32.0 + 1536.0).round().clamp(0.0, 4095.0) as u32);
    }
}

/// World angular velocity (rad/s).
fn spin_of(r: &Record) -> [f64; 3] {
    [0, 1, 2].map(|k| f64::from(field(r, SPIN_BIT + 9 * k, 9)) - 144.0)
}

fn set_spin(r: &mut Record, w: [f64; 3]) {
    for (k, w) in w.iter().enumerate() {
        set_field(r, SPIN_BIT + 9 * k, 9, (w + 144.0).round().clamp(0.0, 511.0) as u32);
    }
}

/// Rotation as (x, y, z, w).
fn rotation(r: &Record) -> [f64; 4] {
    let raw = field(r, ROT_BIT, 32);
    let largest = (raw & 3) as usize;
    let mut rest = [0, 1, 2].map(|i| (f64::from(raw >> (2 + 10 * i) & 1023) / 1023.0 * 2.0 - 1.0) / std::f64::consts::SQRT_2).into_iter();
    let mut q = [0.0; 4];
    let mut sum = 0.0;
    for (i, c) in q.iter_mut().enumerate() {
        if i != largest {
            *c = rest.next().unwrap_or(0.0);
            sum += *c * *c;
        }
    }
    q[largest] = (1.0 - sum).max(0.0).sqrt();
    q
}

fn set_rotation(r: &mut Record, q: [f64; 4]) {
    let largest = (0..4).max_by(|a, b| q[*a].abs().total_cmp(&q[*b].abs())).unwrap_or(3);
    let sign = if q[largest] < 0.0 { -1.0 } else { 1.0 };
    let mut raw = largest as u32;
    for (i, c) in (0..4).filter(|i| *i != largest).enumerate() {
        let v = ((q[c] * sign * std::f64::consts::SQRT_2 + 1.0) / 2.0 * 1023.0).round().clamp(0.0, 1023.0) as u32;
        raw |= v << (2 + 10 * i);
    }
    set_field(r, ROT_BIT, 32, raw);
}

/// Where a rotation points the object's own +Z (its nose).
fn nose(q: [f64; 4]) -> [f64; 3] {
    let [x, y, z, w] = q;
    [2.0 * (x * z + y * w), 2.0 * (y * z - x * w), 1.0 - 2.0 * (x * x + y * y)]
}

fn mul(a: [f64; 4], b: [f64; 4]) -> [f64; 4] {
    let [ax, ay, az, aw] = a;
    let [bx, by, bz, bw] = b;
    [
        aw * bx + ax * bw + ay * bz - az * by,
        aw * by - ax * bz + ay * bw + az * bx,
        aw * bz + ax * by - ay * bx + az * bw,
        aw * bw - ax * bx - ay * by - az * bz,
    ]
}

/// World angular velocity (rad/s) that turns `a` into `b` in `dt`.
fn angular_velocity(a: [f64; 4], b: [f64; 4], dt: f64) -> [f64; 3] {
    if dt <= 0.0 {
        return [0.0; 3];
    }
    let mut d = mul(b, [-a[0], -a[1], -a[2], a[3]]);
    if d[3] < 0.0 {
        d = d.map(|x| -x);
    }
    let s = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
    if s < 1e-9 {
        return [0.0; 3];
    }
    let angle = 2.0 * s.atan2(d[3]);
    [0, 1, 2].map(|i| d[i] / s * angle / dt)
}

/// A step from `a` towards `b` (normalised lerp, the short way round).
fn turn(a: [f64; 4], b: [f64; 4], k: f64) -> [f64; 4] {
    let dot: f64 = a.iter().zip(&b).map(|(x, y)| x * y).sum();
    let s = if dot < 0.0 { -1.0 } else { 1.0 };
    let mut q = [0, 1, 2, 3].map(|i| a[i] + (b[i] * s - a[i]) * k);
    let n = q.iter().map(|x| x * x).sum::<f64>().sqrt();
    if n < 1e-9 {
        return a;
    }
    for c in &mut q {
        *c /= n;
    }
    q
}

/// The Fury while it is awake.
struct Flight {
    pos: [f64; 3],
    vel: [f64; 3],
    rot: [f64; 4],
    /// World angular velocity (rad/s).
    spin: [f64; 3],
    stepped: Instant,
}

fn bit(d: &[u8], i: usize) -> bool {
    d[i >> 3] >> (i & 7) & 1 == 1
}

fn set_bit(d: &mut [u8], i: usize, v: bool) {
    if v {
        d[i >> 3] |= 1 << (i & 7);
    } else {
        d[i >> 3] &= !(1 << (i & 7));
    }
}

fn entry_of(r: &Record) -> u8 {
    (0..ENTRY_BITS).fold(0, |v, k| v | u8::from(bit(r, ENTRY_BIT + k)) << k)
}

/// The records of one message (any owner), or none if it is not well formed.
fn records(d: &[u8]) -> Vec<Record> {
    if d.len() < HEAD {
        return Vec::new();
    }
    let n = (u32::from_le_bytes([d[16], d[17], d[18], d[19]]) / COUNT_UNIT) as usize;
    if n == 0 || n > 64 || HEAD * 8 + n * RECORD_BITS > d.len() * 8 {
        return Vec::new();
    }
    (0..n)
        .map(|i| {
            let mut r = [0u8; RECORD_BYTES];
            for k in 0..RECORD_BITS {
                set_bit(&mut r, k, bit(d, HEAD * 8 + i * RECORD_BITS + k));
            }
            r
        })
        .collect()
}

struct Entry {
    record: Record,
    /// The client sending this object's state, if any.
    owner: Option<SocketAddr>,
    /// When that client last sent it.
    heard: Option<Instant>,
    /// No client's, still moving: the server flies it (`body`), and when it
    /// last did.
    sim: Option<(Body, Instant)>,
    /// Where it starts (the native server's first record of it).
    home: Record,
    /// When a client last had it, or it last moved.
    touched: Instant,
    /// Its owner's, but out of their hand since then.
    loose: Option<Instant>,
    /// The generation of the client the server took it back from: what that
    /// client still sends for a frame or two is no longer the object's state.
    stale: Option<u32>,
    /// Where it was at the last step (`knock`).
    was: Option<[f32; 3]>,
}

impl Entry {
    fn new(record: Record, owner: Option<SocketAddr>) -> Self {
        let heard = owner.map(|_| Instant::now());
        Self { record, owner, heard, sim: None, home: record, touched: Instant::now(), loose: None, stale: None, was: None }
    }

    /// Back where it started, at rest. Its touch generation stays: clients
    /// count grants on from it.
    fn go_home(&mut self) {
        let generation = field(&self.record, 0, ASLEEP);
        self.record = self.home;
        set_field(&mut self.record, 0, ASLEEP, generation);
        set_bit(&mut self.record, ASLEEP, true);
        self.sim = None;
        self.touched = Instant::now();
    }

    /// No client's any more: where it was last reported, at rest, or still
    /// moving at its last velocity in the server's physics. Under a new
    /// touch generation, as native: see the module's notes.
    fn release(&mut self) {
        self.owner = None;
        self.loose = None;
        let generation = field(&self.record, 0, ASLEEP);
        self.stale = Some(generation);
        set_field(&mut self.record, 0, ASLEEP, (generation + 1) % GENERATIONS);
        set_bit(&mut self.record, HELD, false);
        set_bit(&mut self.record, EXCLUSIVE, false);
        let b = self.body();
        let moving = len(b.v) >= body::STILL || len(b.w) >= 1.0;
        self.sim = moving.then(|| (b, Instant::now()));
        if !moving {
            set_velocity(&mut self.record, [0.0; 3]);
            set_spin(&mut self.record, [0.0; 3]);
        }
        set_bit(&mut self.record, ASLEEP, !moving);
        self.touched = Instant::now();
    }

    /// Knocked: `dv` (m/s) on top of what it moves at.
    fn push(&mut self, dv: [f32; 3], now: Instant) {
        let (mut b, at) = self.sim.unwrap_or_else(|| (Body { v: [0.0; 3], w: [0.0; 3], ..self.body() }, now));
        b.v = std::array::from_fn(|k| (b.v[k] + dv[k]).clamp(-PROP_SPEED_MAX, PROP_SPEED_MAX));
        tracing::debug!(entry = entry_of(&self.record), at = ?b.p, velocity = ?b.v, "lobby prop shot");
        self.sim = Some((b, at));
        self.touched = now;
        self.write(&b);
    }

    /// The object as its record has it.
    fn body(&self) -> Body {
        Body { p: position(&self.record).map(|x| x as f32), v: velocity(&self.record).map(|x| x as f32), q: rotation(&self.record).map(|x| x as f32), w: spin_of(&self.record).map(|x| x as f32) }
    }

    fn write(&mut self, b: &Body) {
        set_position(&mut self.record, b.p.map(f64::from));
        set_velocity(&mut self.record, b.v.map(f64::from));
        set_rotation(&mut self.record, b.q.map(f64::from));
        set_spin(&mut self.record, b.w.map(f64::from));
        set_bit(&mut self.record, ASLEEP, !b.moving());
    }

    /// One step of a released object's flight: off the lobby's surfaces,
    /// then asleep where it stops.
    fn fly(&mut self, walls: Option<&Walls>, shape: &Shape, now: Instant) {
        let Some((mut b, at)) = self.sim else { return };
        b.fly(walls, shape, now.saturating_duration_since(at).as_secs_f32());
        // Out through a gap in the lobby's collision (a window, a doorway's
        // barrier the server has no shape for): it would fly on for ever.
        if walls.is_some_and(|w| !w.contains(b.p)) {
            tracing::debug!(entry = entry_of(&self.record), at = ?b.p, "lobby object left the lobby: back where it started");
            self.go_home();
            return;
        }
        self.touched = now;
        self.write(&b);
        self.sim = b.moving().then_some((b, now));
    }
}

struct Set {
    id: u32,
    key_base: u64,
    entries: Vec<Entry>,
}

pub struct Props {
    /// When `knock` last looked.
    knocked: Option<Instant>,
    sets: Vec<Set>,
    /// Who holds the Fury's trigger down.
    pilot: Option<SocketAddr>,
    flight: Option<Flight>,
    /// Lobby replicated vars set since the server started (sent on top of
    /// the captured full state), and whether one changed since last sent.
    vars: Vec<(u64, u64)>,
    vars_changed: bool,
    qc: QuarterCourt,
    /// Who the quarter-court disc was last granted to.
    qc_holder: Option<SocketAddr>,
    /// The Fury's ship and controller entries (stock 2 and 3, christmas 28 and 44).
    fury: u8,
    fury_ctl: u8,
    /// The christmas lobby's cube sat and timed script events (`xmas.rs`).
    xmas: Option<Xmas>,
    bullets: Vec<Bullet>,
    /// Objects the server took back since `take_back`: set, entry, their new
    /// generation.
    back: Vec<(u32, u32, u8)>,
}

/// The christmas lobby's server-side scripts.
struct Xmas {
    sat: super::xmas::CubeSat,
    /// The sat was a player's when last stepped.
    sat_taken: bool,
    timers: super::xmas::Timers,
    events: Vec<super::xmas::Event>,
}

fn unhex(t: &str) -> Vec<u8> {
    let t = t.trim();
    (0..t.len() / 2).map(|i| u8::from_str_radix(&t[2 * i..2 * i + 2], 16).unwrap_or(0)).collect()
}

/// The christmas lobby's (`xmas.rs`): its own `b1c75c04`, stock's others.
fn xmas_baselines() -> &'static [(u32, u64, Vec<u8>)] {
    static B: OnceLock<Vec<(u32, u64, Vec<u8>)>> = OnceLock::new();
    B.get_or_init(|| {
        baselines()
            .iter()
            .map(|(id, key, d)| if *id == FURY_SET { (*id, *key, unhex(include_str!("data/props_b1c75c04_xmas.hex"))) } else { (*id, *key, d.clone()) })
            .collect()
    })
}

/// The native server's first message for each set: every object at rest.
fn baselines() -> &'static [(u32, u64, Vec<u8>)] {
    static B: OnceLock<Vec<(u32, u64, Vec<u8>)>> = OnceLock::new();
    B.get_or_init(|| {
        vec![
            (0xb1c7_5c04, 0x2100, unhex(include_str!("data/props_b1c75c04.hex"))),
            (0xd33d_44b7, 0x324b, unhex(include_str!("data/props_d33d44b7.hex"))),
            // The combat area's objects (native lobby 2026-12-08: its own
            // 168-byte frame, where the props players shoot come to rest).
            (0xfc2b_4526, 0x4396, unhex(include_str!("data/props_26452bfc.hex"))),
        ]
    })
}

impl Default for Props {
    fn default() -> Self {
        Self::new()
    }
}

impl Props {
    pub fn new() -> Self {
        Self::season(false)
    }

    /// What of the lobby only the christmas players have: their own
    /// `b1c75c04` and the christmas scripts. The other sets, the quarter
    /// court and the stations stay with [`Props::new`]'s, shared by everyone.
    pub fn christmas() -> Self {
        let mut p = Self::season(true);
        p.sets.retain(|s| s.id == FURY_SET);
        p
    }

    /// The stock lobby's objects, or (`xmas`) the christmas lobby's.
    pub fn season(xmas: bool) -> Self {
        let sets = if xmas { xmas_baselines() } else { baselines() }
            .iter()
            .map(|(id, key_base, d)| Set { id: *id, key_base: *key_base, entries: records(d).into_iter().map(|record| Entry::new(record, None)).collect() })
            .collect();
        let now = Instant::now();
        let (fury, fury_ctl) = if xmas { (super::xmas::FURY, super::xmas::FURY_CONTROLLER) } else { (FURY, FURY_CONTROLLER) };
        let xmas = xmas.then(|| Xmas { sat: super::xmas::CubeSat::new(now), sat_taken: false, timers: super::xmas::Timers::new(now), events: Vec::new() });
        Self { sets, pilot: None, flight: None, vars: Vec::new(), vars_changed: false, qc: QuarterCourt::default(), qc_holder: None, fury, fury_ctl, xmas, bullets: Vec::new(), back: Vec::new(), knocked: None }
    }

    /// What these objects bounce off.
    fn walls(&self) -> Option<&'static Walls> {
        if self.xmas.is_some() { Some(super::walls::christmas()) } else { super::walls::solid(super::msg::LEVEL_SOCIAL) }
    }

    /// The objects the server took back since the last call (set, entry,
    /// new generation): the next grant counts on from there.
    pub fn take_back(&mut self) -> Vec<(u32, u32, u8)> {
        std::mem::take(&mut self.back)
    }

    /// Take back every object `which` says.
    fn release(&mut self, which: impl Fn(u32, &Entry) -> bool) {
        for s in &mut self.sets {
            for e in s.entries.iter_mut().filter(|e| e.owner.is_some()) {
                if which(s.id, e) {
                    e.release();
                    let n = entry_of(&e.record);
                    tracing::debug!(set = format_args!("{:08x}", s.id), entry = n, at = ?position(&e.record), velocity = ?velocity(&e.record), "lobby object: the server's again");
                    self.back.push((s.id, u32::from(n), field(&e.record, 0, ASLEEP) as u8));
                }
            }
        }
        if self.back.iter().any(|b| b.0 == QC_SET && b.1 == u32::from(QC_ENTRY)) && self.qc_holder.take().is_some() {
            self.set_var(VAR_QC_HOLDER, 0xffff_ffff);
        }
    }

    /// Objects that ran into each other since the last step: each one the
    /// server has is knocked away, by what a player has too (that one goes
    /// on as its player's game says).
    fn knock(&mut self, now: Instant) {
        struct Thing {
            set: usize,
            entry: usize,
            from: [f32; 3],
            to: Body,
            shape: &'static Shape,
            give: f32,
        }
        let dt = self.knocked.replace(now).map_or(0.0, |t| now.saturating_duration_since(t).as_secs_f32()).min(body::MAX_STEP);
        let christmas = self.xmas.is_some();
        let (fury, sat) = (self.fury, self.xmas.as_ref().map(|_| super::xmas::SAT));
        let mut things = Vec::new();
        for (set, s) in self.sets.iter_mut().enumerate() {
            for (entry, e) in s.entries.iter_mut().enumerate() {
                let n = entry_of(&e.record);
                let ship = s.id == FURY_SET && n == fury;
                let mut to = e.sim.map_or_else(|| e.body(), |s| s.0);
                if bit(&e.record, ASLEEP) {
                    (to.v, to.w) = ([0.0; 3], [0.0; 3]);
                }
                let was = e.was.replace(to.p).unwrap_or(to.p);
                let jumped = (0..3).map(|k| (to.p[k] - was[k]).powi(2)).sum::<f32>() > JUMP * JUMP;
                let give = match e.owner {
                    Some(_) => 0.0,
                    None if s.id == FURY_SET && Some(n) == sat => 0.0,
                    None if ship => FURY_GIVE,
                    None => 1.0,
                };
                things.push(Thing { set, entry, from: if jumped { to.p } else { was }, to, shape: body::shape(christmas, s.id, n), give });
            }
        }
        let mut hit = Vec::new();
        for i in 0..things.len() {
            for j in i + 1..things.len() {
                let (a, b) = (&things[i], &things[j]);
                let give = a.give + b.give;
                if give <= 0.0 || (a.from == a.to.p && b.from == b.to.p) {
                    continue;
                }
                // b as a sees it: did it come within reach on the way?
                let d0: [f32; 3] = std::array::from_fn(|k| b.from[k] - a.from[k]);
                let go: [f32; 3] = std::array::from_fn(|k| (b.to.p[k] - a.to.p[k]) - d0[k]);
                let (aa, bb) = (dot(go, go), dot(d0, go));
                // Not getting nearer: resting on each other, or parting.
                if aa <= 1e-12 || bb >= 0.0 || dot(d0, d0).sqrt() > 1.0 + aa.sqrt() {
                    continue;
                }
                // How far each reaches towards the other, turned as it is.
                let near = (-bb / aa).clamp(0.0, 1.0);
                let line: [f32; 3] = std::array::from_fn(|k| d0[k] + go[k] * near);
                let line = if len(line) > 0.02 { line } else { d0 };
                let l = len(line).max(1e-6);
                let line = line.map(|x| x / l);
                let reach = a.to.extent(a.shape, line) + b.to.extent(b.shape, line.map(|x| -x));
                let cc = dot(d0, d0) - reach * reach;
                let disc = bb * bb - aa * cc;
                if disc < 0.0 {
                    continue;
                }
                // Touching already and still closing (one pushed along by a hand): now.
                let t = if cc <= 0.0 { 0.0 } else { (-bb - disc.sqrt()) / aa };
                if t > 1.0 {
                    continue;
                }
                let n: [f32; 3] = std::array::from_fn(|k| d0[k] + go[k] * t);
                let apart = len(n);
                if apart < 1e-3 {
                    continue;
                }
                let n = n.map(|x| x / apart);
                // How a sees b move, against it.
                let v: [f32; 3] = std::array::from_fn(|k| b.to.v[k] - a.to.v[k]);
                let closing = -dot(v, n);
                if closing <= 0.0 {
                    continue;
                }
                let push = (1.0 + KNOCK) * closing / give;
                for (x, side) in [(i, -1.0f32), (j, 1.0)] {
                    let t0 = &mut things[x];
                    let give = t0.give;
                    if give <= 0.0 {
                        continue;
                    }
                    let (out, met) = (n.map(|x| x * side), v.map(|x| x * side));
                    let spin = t0.shape.tumble(met, t0.to.w, out, t0.to.extent(t0.shape, out.map(|x| -x)));
                    for k in 0..3 {
                        t0.to.v[k] = (t0.to.v[k] + out[k] * push * give).clamp(-PROP_SPEED_MAX, PROP_SPEED_MAX);
                        t0.to.w[k] += spin[k] * give;
                        // From where they met, not from inside each other.
                        t0.to.p[k] = t0.from[k] + (t0.to.p[k] - t0.from[k]) * t + t0.to.v[k] * dt * (1.0 - t);
                    }
                }
                hit.extend([i, j]);
            }
        }
        hit.sort_unstable();
        hit.dedup();
        let walls = self.walls();
        for b in hit.into_iter().map(|i| &things[i]).filter(|b| b.give > 0.0) {
            let s = &mut self.sets[b.set];
            let e = &mut s.entries[b.entry];
            let mut to = b.to;
            // Not through a wall behind it: the wall has its say next step.
            if walls.is_some_and(|w| w.blocked(b.from, to.p, 0.0)) {
                to.p = b.from;
            }
            tracing::debug!(set = format_args!("{:08x}", s.id), entry = entry_of(&e.record), at = ?to.p, velocity = ?to.v, "lobby object knocked");
            e.write(&to);
            e.was = Some(to.p);
            e.touched = now;
            if b.give < 1.0 {
                if let Some(f) = self.flight.as_mut() {
                    f.pos = to.p.map(f64::from);
                    f.vel = to.v.map(f64::from);
                    f.spin = to.w.map(f64::from);
                }
            } else {
                e.sim = Some((to, now));
            }
        }
    }

    /// The christmas scripts' events since the last call, for every peer.
    pub fn take_events(&mut self) -> Vec<super::xmas::Event> {
        self.xmas.as_mut().map(|x| std::mem::take(&mut x.events)).unwrap_or_default()
    }

    /// The christmas cube sat: the server flies it unless a player has it.
    fn sat_step(&mut self, now: Instant) {
        let Some(x) = self.xmas.as_mut() else { return };
        x.events.extend(x.timers.due(now));
        let Some(e) = self.sets.iter_mut().find(|s| s.id == FURY_SET).and_then(|s| s.entries.iter_mut().find(|e| entry_of(&e.record) == super::xmas::SAT)) else {
            return;
        };
        if e.owner.is_some() {
            x.sat_taken = true;
            return;
        }
        if std::mem::take(&mut x.sat_taken) {
            tracing::debug!(at = ?position(&e.record), "christmas cube sat: the server flies it again");
            x.sat.resume(position(&e.record), now);
        }
        x.sat.step(now);
        e.sim = None;
        e.touched = now;
        set_position(&mut e.record, x.sat.pos);
        set_velocity(&mut e.record, x.sat.vel);
        set_bit(&mut e.record, ASLEEP, false);
        set_bit(&mut e.record, HELD, false);
        set_bit(&mut e.record, EXCLUSIVE, false);
    }

    fn entry(&self, n: u8) -> Option<&Entry> {
        self.sets.iter().find(|s| s.id == FURY_SET)?.entries.iter().find(|e| entry_of(&e.record) == n)
    }

    fn entry_mut(&mut self, n: u8) -> Option<&mut Entry> {
        self.sets.iter_mut().find(|s| s.id == FURY_SET)?.entries.iter_mut().find(|e| entry_of(&e.record) == n)
    }

    /// A client's ComponentEvent: the Fury controller's trigger.
    pub fn on_event(&mut self, from: SocketAddr, sym: u64, handle: u16) {
        for (s, h, var, v) in LOBBY_REFLEXES {
            if s == sym && h == handle {
                self.set_var(var, u64::from(v));
            }
        }
        if let Some(&(a, b)) = handle.checked_sub(STATION_HANDLE).and_then(|i| STATION_VARS.get(usize::from(i))) {
            match sym {
                STATION_TAKEN_A => self.set_var(a, 0),
                STATION_BACK_A => self.set_var(a, u64::from(ON_STAND)),
                STATION_TAKEN_B => self.set_var(b, 0),
                STATION_BACK_B => self.set_var(b, u64::from(ON_STAND)),
                _ => {}
            }
        }
        self.fury_event(from, sym);
    }

    /// The Fury controller's trigger, pressed or let go.
    pub fn fury_event(&mut self, from: SocketAddr, sym: u64) {
        match sym {
            // Bumped, the ship is its player's: native's script gives it back.
            FURY_ENGINE_ON if self.entry(self.fury_ctl).is_some_and(|c| c.owner == Some(from)) => {
                tracing::debug!(%from, "Fury: engine on");
                self.pilot = Some(from);
                self.set_var(self.engine_var(), 1);
                let fury = self.fury;
                self.release(|set, e| set == FURY_SET && entry_of(&e.record) == fury && !bit(&e.record, HELD));
            }
            FURY_ENGINE_OFF if self.pilot == Some(from) => {
                tracing::debug!(%from, "Fury: engine off");
                self.engine_off();
            }
            _ => {}
        }
    }

    /// Gear station `index`'s bit cleared: its gun is on the stand again.
    pub fn station_freed(&mut self, index: u32) {
        if let Some(&(a, b)) = STATION_VARS.get(index as usize) {
            self.set_var(a, u64::from(ON_STAND));
            self.set_var(b, u64::from(ON_STAND));
        }
    }

    fn engine_off(&mut self) {
        self.pilot = None;
        self.set_var(self.engine_var(), 0);
    }

    fn engine_var(&self) -> u64 {
        if self.xmas.is_some() { VAR_FURY_ENGINE_XMAS } else { VAR_FURY_ENGINE }
    }

    fn set_var(&mut self, h: u64, v: u64) {
        match self.vars.iter_mut().find(|e| e.0 == h) {
            Some(e) if e.1 == v => return,
            Some(e) => e.1 = v,
            None => self.vars.push((h, v)),
        }
        self.vars_changed = true;
    }

    /// The combat room's barriers that are down now (net handles).
    pub fn set_barriers_down(&mut self, down: &[u16]) {
        for (h, var) in LOBBY_BARRIER_VARS {
            let up = !down.contains(&h);
            // Untouched barriers stay as the baseline has them (up).
            if up && !self.vars.iter().any(|e| e.0 == var) {
                continue;
            }
            self.set_var(var, u64::from(up));
        }
    }

    /// A touch grant in the lobby: native's scripts set a var the first
    /// time each disc is taken.
    pub fn on_grant(&mut self, to: SocketAddr, handle: u32, set: u32, entry: u32) {
        // Native: the quarter-court disc's holder var follows every grant
        // (`ffffffff` once the server has it again).
        if set == QC_SET && entry == u32::from(QC_ENTRY) {
            self.qc_holder = Some(to);
            self.set_var(VAR_QC_HOLDER, u64::from(handle));
        }
        for (s, e, vars) in GRAB_VARS {
            if s == set && e == entry {
                for &(h, v) in vars {
                    self.set_var(h, v);
                }
            }
        }
    }

    /// The lobby vars this server changed, and whether any changed since
    /// the last call.
    pub fn vars(&mut self) -> (&[(u64, u64)], bool) {
        let changed = std::mem::take(&mut self.vars_changed);
        (&self.vars, changed)
    }

    /// The Fury or a released object is moving: their state should go out
    /// every few frames.
    pub fn active(&self) -> bool {
        self.flight.is_some() || self.xmas.is_some() || self.sets.iter().flat_map(|s| &s.entries).any(|e| e.sim.is_some())
    }

    /// A shot in the combat area: a blast pushes at once, a bullet when it
    /// gets there (`step`).
    pub fn shoot(&mut self, shot: Shot, now: Instant) {
        match shot {
            Shot::Bullet { at, velocity, damage } => {
                let ok = at.iter().chain(&velocity).all(|x| x.is_finite()) && damage.is_finite() && damage > 0.0;
                if ok && self.bullets.len() < 256 {
                    self.bullets.push((at, velocity, damage, now, now + BULLET_LIFE));
                }
            }
            Shot::Blast { at, radius, damage } => {
                let reach = radius + PROP_RADIUS;
                for e in self.combat_props() {
                    let away: [f32; 3] = position(&e.record).map(|x| x as f32);
                    let away: [f32; 3] = std::array::from_fn(|k| away[k] - at[k]);
                    let d = away.iter().map(|x| x * x).sum::<f32>().sqrt();
                    if d >= reach {
                        continue;
                    }
                    let dir = if d > 1e-3 { away.map(|x| x / d) } else { [0.0, 1.0, 0.0] };
                    e.push(dir.map(|x| x * damage * (1.0 - d / reach)), now);
                }
            }
        }
    }

    /// The combat area's props no player has.
    fn combat_props(&mut self) -> impl Iterator<Item = &mut Entry> {
        self.sets.iter_mut().filter(|s| s.id == COMBAT_SET).flat_map(|s| &mut s.entries).filter(|e| e.owner.is_none())
    }

    fn fly_bullets(&mut self, now: Instant) {
        let walls = self.walls();
        for (at, v, damage, last, end) in std::mem::take(&mut self.bullets) {
            let dt = now.saturating_duration_since(last).as_secs_f32();
            let go = v.map(|x| x * dt);
            let far = go.iter().map(|x| x * x).sum::<f32>();
            if far <= 0.0 {
                self.bullets.push((at, v, damage, last, end));
                continue;
            }
            let wall = walls.and_then(|w| w.first_hit(at, go)).map(|(t, _)| t);
            // The first prop its path passes, on this side of the wall.
            let reach = wall.unwrap_or(1.0);
            let hit = self
                .combat_props()
                .filter_map(|e| {
                    let p = position(&e.record).map(|x| x as f32);
                    let t = ((0..3).map(|k| (p[k] - at[k]) * go[k]).sum::<f32>() / far).clamp(0.0, reach);
                    let miss = (0..3).map(|k| (at[k] + go[k] * t - p[k]).powi(2)).sum::<f32>();
                    (miss <= SHOT_RADIUS * SHOT_RADIUS).then_some((t, e))
                })
                .min_by(|a, b| a.0.total_cmp(&b.0));
            if let Some((_, e)) = hit {
                let speed = v.iter().map(|x| x * x).sum::<f32>().sqrt();
                e.push(v.map(|x| x / speed * damage), now);
            } else if wall.is_none() && now < end {
                self.bullets.push((std::array::from_fn(|k| at[k] + go[k]), v, damage, now, end));
            }
        }
    }

    /// Fly the Fury (call every server frame).
    ///
    /// Whoever holds its controller steers: the ship turns to the
    /// controller's facing with or without the trigger. The trigger
    /// (`pilot`) is the engine: thrust along the nose. Let go, it coasts and
    /// keeps turning, slowing down, then sleeps.
    pub fn step(&mut self, now: Instant) {
        self.qc_step(now);
        self.sat_step(now);
        self.fly_bullets(now);
        let walls = self.walls();
        // Released objects still moving (the Fury and the cube sat fly their own way).
        let (fury, sat, christmas) = (self.fury, self.xmas.as_ref().map(|_| super::xmas::SAT), self.xmas.is_some());
        for s in &mut self.sets {
            let id = s.id;
            let fury_set = s.id == FURY_SET;
            for e in s.entries.iter_mut().filter(|e| e.owner.is_none() && !(fury_set && (entry_of(&e.record) == fury || Some(entry_of(&e.record)) == sat))) {
                e.fly(walls, body::shape(christmas, id, entry_of(&e.record)), now);
            }
        }
        self.respawn_untouched(now);
        // The ship a player knocked is the server's again.
        self.release(|set, e| set == FURY_SET && entry_of(&e.record) == fury && e.loose.is_some_and(|t| now.saturating_duration_since(t) >= FURY_BACK));
        self.fly_fury(walls, now);
        self.knock(now);
    }

    fn fly_fury(&mut self, walls: Option<&Walls>, now: Instant) {
        let held = self.entry(self.fury_ctl).filter(|c| c.owner.is_some() && bit(&c.record, HELD)).map(|c| (c.owner, rotation(&c.record)));
        // The engine stops with the hand that started it.
        if self.pilot.is_some() && held.map(|h| h.0) != Some(self.pilot) {
            self.engine_off();
        }
        let thrust = self.pilot.is_some();
        let aim = held.map(|h| h.1);
        // Somebody picked the ship itself up: it is theirs, not ours.
        let Some(ship) = self.entry(self.fury).filter(|e| e.owner.is_none()).map(|e| e.record) else {
            self.flight = None;
            return;
        };
        if self.flight.is_none() {
            let asleep = bit(&ship, ASLEEP);
            if aim.is_none() && asleep {
                return;
            }
            // Knocked, or a player's until now: on from there.
            let (vel, spin) = if asleep { ([0.0; 3], [0.0; 3]) } else { (velocity(&ship), spin_of(&ship)) };
            self.flight = Some(Flight { pos: position(&ship), vel, rot: rotation(&ship), spin, stepped: now });
        }
        let Some(f) = self.flight.as_mut() else { return };
        let dt = now.saturating_duration_since(f.stepped).as_secs_f64().min(0.1);
        f.stepped = now;
        if let Some(aim) = aim {
            let before = f.rot;
            f.rot = turn(f.rot, aim, 1.0 - (-dt * FURY_TURN).exp());
            if dt > 0.0 {
                f.spin = angular_velocity(before, f.rot, dt);
            }
        } else {
            let k = (-dt * FURY_SPIN_DRAG).exp();
            f.spin = f.spin.map(|x| x * k);
        }
        let push = if thrust { nose(f.rot).map(|x| x * FURY_THRUST) } else { [0.0; 3] };
        let drag = if thrust { FURY_DRAG } else { FURY_COAST_DRAG };
        for k in 0..3 {
            f.vel[k] += (push[k] - drag * f.vel[k]) * dt;
        }
        let shape = body::shape(self.xmas.is_some(), FURY_SET, self.fury);
        // Steered, it turns as the hand says; coasting, as it tumbles.
        let spin = if aim.is_some() { [0.0; 3] } else { f.spin };
        let mut b = Body { p: f.pos.map(|x| x as f32), v: f.vel.map(|x| x as f32), q: f.rot.map(|x| x as f32), w: spin.map(|x| x as f32) };
        b.glide(walls, shape, dt as f32);
        let (pos, vel) = (b.p, b.v);
        if aim.is_none() {
            (f.rot, f.spin) = (b.q.map(f64::from), b.w.map(f64::from));
        }
        // Out through a gap in the lobby's collision: back where it started.
        if walls.is_some_and(|w| !w.contains(pos)) {
            self.flight = None;
            let fury = self.fury;
            if let Some(e) = self.entry_mut(fury) {
                e.go_home();
            }
            return;
        }
        (f.pos, f.vel) = (pos.map(f64::from), vel.map(f64::from));
        let len = |v: &[f64; 3]| v.iter().map(|x| x * x).sum::<f64>().sqrt();
        let stopped = aim.is_none() && len(&f.vel) < FURY_STOPPED && len(&f.spin) < FURY_SPIN_STOPPED;
        let (pos, vel, rot, spin) = if stopped { (f.pos, [0.0; 3], f.rot, [0.0; 3]) } else { (f.pos, f.vel, f.rot, f.spin) };
        if stopped {
            self.flight = None;
        }
        let fury = self.fury;
        if let Some(e) = self.entry_mut(fury) {
            e.sim = None;
            set_position(&mut e.record, pos);
            set_velocity(&mut e.record, vel);
            set_rotation(&mut e.record, rot);
            set_spin(&mut e.record, spin);
            set_bit(&mut e.record, ASLEEP, stopped);
        }
    }

    /// A client's physics message: the objects in it are that client's now.
    pub fn observe(&mut self, from: SocketAddr, d: &[u8]) {
        if d.len() < HEAD || d[..4] == [0xff; 4] {
            return;
        }
        let id = u32::from_le_bytes([d[4], d[5], d[6], d[7]]);
        if !self.sets.iter().any(|s| s.id == id) {
            return;
        }
        let now = Some(Instant::now());
        for record in records(d) {
            let entry = entry_of(&record);
            if id == QC_SET && entry == QC_ENTRY {
                self.qc_track(from, &record, Instant::now());
            }
            let Some(set) = self.sets.iter_mut().find(|s| s.id == id) else { return };
            match set.entries.iter_mut().find(|e| entry_of(&e.record) == entry) {
                // Sent before its player's game saw the server take it back.
                Some(e) if e.owner.is_none() && e.stale == Some(field(&record, 0, ASLEEP)) => {}
                Some(e) => {
                    e.loose = if bit(&record, HELD) { None } else { e.loose.filter(|_| e.owner == Some(from)).or(now) };
                    e.stale = None;
                    e.record = record;
                    e.owner = Some(from);
                    e.heard = now;
                    e.sim = None;
                    e.touched = Instant::now();
                }
                None => set.entries.push(Entry::new(record, Some(from))),
            }
        }
    }

    /// The quarter-court disc as its owner reports it: through the ring?
    fn qc_track(&mut self, from: SocketAddr, r: &Record, now: Instant) {
        let pos = position(r);
        let prev = self.qc.last.replace(pos);
        if bit(r, HELD) {
            self.qc.release = Some(pos);
            self.qc.held = true;
            return;
        }
        if std::mem::take(&mut self.qc.held) {
            self.qc.release = Some(pos);
        }
        let Some(prev) = prev else { return };
        if self.qc.hold_until.is_some() || !through_the_ring(prev, pos) {
            return;
        }
        let v = velocity(r);
        let speed = v.iter().map(|x| x * x).sum::<f64>().sqrt() as f32;
        let release = self.qc.release.take();
        let distance = release.map_or(0.0, |a| (0..3).map(|k| (QC_GOAL[k] - a[k]).powi(2)).sum::<f64>().sqrt() as f32);
        let (points, goal_type) = qc_points(release);
        tracing::info!(%from, points, speed, distance, release = ?release, "quarter court: goal");
        self.qc.hold_until = Some(now + QC_GOAL_HOLD);
        self.qc.goal = Some(QcGoal { by: from, points, goal_type, speed, distance });
        self.set_var(super::msg::VAR_GAME_STATE, LOBBY_ST_GOAL);
    }

    /// A quarter-court goal since the last call.
    pub fn take_goal(&mut self) -> Option<QcGoal> {
        self.qc.goal.take()
    }

    /// The goal state just ended: send `EV_ENABLE_SCORING`.
    pub fn take_round_start(&mut self) -> bool {
        std::mem::take(&mut self.qc.round_start)
    }

    fn qc_step(&mut self, now: Instant) {
        if self.qc.hold_until.is_some_and(|t| now >= t) {
            self.qc.hold_until = None;
            self.qc.round_start = true;
            self.set_var(super::msg::VAR_GAME_STATE, super::msg::ST_PLAYING);
        }
    }

    /// Objects nobody has had for `RESPAWN_UNTOUCHED`, away from where
    /// they start, go back there (the Fury too, unless it is flying).
    fn respawn_untouched(&mut self, now: Instant) {
        let flying = self.flight.is_some() || self.pilot.is_some();
        let (fury, sat) = (self.fury, self.xmas.as_ref().map(|_| super::xmas::SAT));
        for s in &mut self.sets {
            let fury_set = s.id == FURY_SET;
            for e in s.entries.iter_mut() {
                if fury_set && (entry_of(&e.record) == fury && flying || Some(entry_of(&e.record)) == sat) {
                    e.touched = now;
                    continue;
                }
                if e.owner.is_some() || e.sim.is_some() {
                    continue;
                }
                if now.saturating_duration_since(e.touched) >= RESPAWN_UNTOUCHED && position(&e.record) != position(&e.home) {
                    tracing::debug!(set = format_args!("{:08x}", s.id), entry = entry_of(&e.record), "lobby object untouched for 5 minutes: back where it started");
                    e.go_home();
                }
            }
        }
    }

    /// A player left: what they owned stays where they last reported it, asleep.
    pub fn forget(&mut self, who: SocketAddr) {
        if self.qc_holder == Some(who) {
            self.qc_holder = None;
            self.set_var(VAR_QC_HOLDER, 0xffff_ffff);
        }
        if self.pilot == Some(who) {
            self.engine_off();
        }
        self.release(|_, e| e.owner == Some(who));
    }

    /// Objects their owners stopped sending: the server sends them from
    /// here on, asleep where they were last reported.
    pub fn expire(&mut self, now: Instant) {
        self.release(|_, e| e.heard.is_none_or(|t| now.saturating_duration_since(t) > SILENCE));
    }

    /// One message per set with the objects no client owns: `(mailbox key, body)`.
    pub fn broadcast(&self, frame: u64, now_us: u64) -> Vec<(u64, Vec<u8>)> {
        self.sets
            .iter()
            .filter_map(|s| {
                let mine: Vec<&Record> = s.entries.iter().filter(|e| e.owner.is_none()).map(|e| &e.record).collect();
                if mine.is_empty() {
                    return None;
                }
                let bits = HEAD * 8 + mine.len() * RECORD_BITS;
                let mut b = vec![0u8; bits.div_ceil(64) * 8];
                b[..4].copy_from_slice(&[0xff; 4]);
                b[4..8].copy_from_slice(&s.id.to_le_bytes());
                b[8..16].copy_from_slice(&now_us.to_le_bytes());
                b[16..20].copy_from_slice(&(mine.len() as u32 * COUNT_UNIT).to_le_bytes());
                for (i, r) in mine.iter().enumerate() {
                    for k in 0..RECORD_BITS {
                        if bit(*r, k) {
                            set_bit(&mut b, HEAD * 8 + i * RECORD_BITS + k, true);
                        }
                    }
                }
                Some((s.key_base + (frame % 180) * 0x11, b))
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The christmas lobby: its 36 objects, the Fury on 28 and 44, and the
    /// cube sat flown by the server (moving, awake, sent to everyone) until
    /// a player takes it, then from where they left it.
    #[test]
    fn the_christmas_lobby_has_its_own_objects_fury_and_cube_sat() {
        let mut p = Props::season(true);
        let sent = records(&p.broadcast(0, 0)[0].1);
        assert_eq!(sent.len(), 36);
        assert_eq!((p.fury, p.fury_ctl), (28, 44));
        assert!(p.entry(28).is_some() && p.entry(44).is_some());
        assert!(p.active());
        let sat = |p: &Props| p.entry(super::super::xmas::SAT).expect("sat").record;
        let start = position(&sat(&p));
        let mut t = Instant::now();
        for _ in 0..(10 * 90) {
            t += Duration::from_millis(11);
            p.step(t);
        }
        let r = sat(&p);
        assert!(!bit(&r, ASLEEP));
        let moved = position(&r);
        assert!((0..3).map(|k| (moved[k] - start[k]).powi(2)).sum::<f64>() > 1.0, "{start:?} -> {moved:?}");
        // A player takes it and lets go somewhere else.
        let mut held = r;
        set_position(&mut held, [-8.0, 1.0, 1.0]);
        p.observe(addr(), &message(&held));
        p.step(t);
        assert_eq!(position(&sat(&p)), [-8.0, 1.0, 1.0]);
        p.forget(addr());
        t += Duration::from_millis(11);
        p.step(t);
        let back = position(&sat(&p));
        assert!((back[0] + 8.0).abs() < 0.1 && (back[2] - 1.0).abs() < 0.1, "{back:?}");
        // Snowballs come back for everyone within seconds.
        for _ in 0..(8 * 90) {
            t += Duration::from_millis(11);
            p.step(t);
        }
        assert!(p.take_events().iter().any(|e| e.sym == super::super::xmas::EV_SNOWBALL_RESPAWN));
        // The stock lobby has none of it.
        let mut stock = Props::season(false);
        assert_eq!((stock.fury, stock.fury_ctl), (FURY, FURY_CONTROLLER));
        stock.step(t);
        assert!(stock.take_events().is_empty());
    }

    #[test]
    fn an_object_its_owner_stopped_sending_is_the_servers_again() {
        let mut p = Props::new();
        let all = records(&p.broadcast(0, 0)[0].1).len();
        let mut r = records(&baselines()[0].2)[0];
        set_bit(&mut r, HELD, true);
        p.observe(addr(), &message(&r));
        let now = Instant::now();
        p.expire(now);
        assert_eq!(records(&p.broadcast(0, 0)[0].1).len(), all - 1);
        p.expire(now + SILENCE + Duration::from_millis(100));
        let sent = records(&p.broadcast(0, 0)[0].1);
        assert_eq!(sent.len(), all);
        let back = sent.iter().find(|x| entry_of(x) == entry_of(&r)).expect("entry");
        assert!(bit(back, ASLEEP) && !bit(back, HELD));
    }

    /// Its owner leaves while it flies: the server flies it on, off the
    /// lobby's walls (never through one), and it stops being sent asleep.
    #[test]
    fn a_released_object_flies_on_off_the_lobby_walls() {
        let w = super::super::walls::solid(super::super::msg::LEVEL_SOCIAL).expect("lobby walls");
        let mut p = Props::new();
        let mut r = records(&baselines()[0].2).into_iter().find(|r| entry_of(r) != FURY).expect("an object");
        let start = position(&r);
        set_velocity(&mut r, [6.0, 1.5, -4.0]);
        p.observe(addr(), &message(&r));
        p.forget(addr());
        let e = p.sets.iter().flat_map(|s| &s.entries).find(|e| entry_of(&e.record) == entry_of(&r)).expect("entry");
        assert!(e.sim.is_some() && !bit(&e.record, ASLEEP), "flying, not asleep");
        assert!(p.active(), "sent often while it flies");
        let mut at = Instant::now();
        let mut last = start;
        for _ in 0..(30 * 90) {
            at += Duration::from_millis(11);
            p.step(at);
            let e = p.sets.iter().flat_map(|s| &s.entries).find(|e| entry_of(&e.record) == entry_of(&r)).expect("entry");
            let now = position(&e.record);
            assert!(!w.blocked(last.map(|x| x as f32), now.map(|x| x as f32), 0.0), "through a wall: {last:?} -> {now:?}");
            last = now;
        }
        assert!((0..3).map(|k| (last[k] - start[k]).powi(2)).sum::<f64>() > 1.0, "it moved: {start:?} -> {last:?}");
        // A still object is only put to sleep.
        let mut p = Props::new();
        let r = records(&baselines()[0].2).into_iter().find(|r| entry_of(r) != FURY).expect("an object");
        p.observe(addr(), &message(&r));
        p.forget(addr());
        let e = p.sets.iter().flat_map(|s| &s.entries).find(|e| entry_of(&e.record) == entry_of(&r)).expect("entry");
        assert!(e.sim.is_none() && bit(&e.record, ASLEEP));
    }

    /// An object that leaves the lobby through a gap in its collision goes
    /// back where it started instead of flying on for ever, and one left
    /// lying somewhere goes back after 5 minutes untouched.
    #[test]
    fn lost_and_forgotten_objects_go_back_where_they_started() {
        let mut p = Props::new();
        let e = &mut p.sets[0].entries[0];
        let home = position(&e.home);
        // Thrown straight up from far above the lobby's roof.
        set_position(&mut e.record, [home[0], 500.0, home[2]]);
        set_velocity(&mut e.record, [0.0, 10.0, 0.0]);
        e.release();
        let now = Instant::now() + Duration::from_millis(20);
        p.step(now);
        let e = &p.sets[0].entries[0];
        assert!(e.sim.is_none() && position(&e.record) == home && bit(&e.record, ASLEEP), "home, at rest");

        // Left lying somewhere: nothing at 4 minutes, home at 5.
        let e = &mut p.sets[0].entries[1];
        let home = position(&e.home);
        let away = [home[0] + 1.0, home[1], home[2]];
        set_position(&mut e.record, away);
        let t0 = e.touched;
        p.step(t0 + Duration::from_secs(240));
        assert_eq!(position(&p.sets[0].entries[1].record), away, "not yet");
        p.step(t0 + RESPAWN_UNTOUCHED);
        assert_eq!(position(&p.sets[0].entries[1].record), home, "back");
    }

    fn addr() -> SocketAddr {
        "127.0.0.1:6794".parse().expect("addr")
    }

    #[test]
    fn rotation_and_position_round_trip() {
        let mut r = records(&baselines()[0].2)[2];
        assert_eq!(entry_of(&r), FURY);
        // The Fury's resting place in the recording.
        let p = position(&r);
        assert!((p[0] + 15.894).abs() < 1e-3 && (p[1] - 0.753).abs() < 1e-3 && (p[2] - 10.488).abs() < 1e-3);
        let before = r;
        set_rotation(&mut r, rotation(&before));
        set_position(&mut r, position(&before));
        assert_eq!(r, before);
    }

    /// A client's one-record message.
    fn message(rec: &Record) -> Vec<u8> {
        let mut d = vec![0u8; 64];
        d[4..8].copy_from_slice(&FURY_SET.to_le_bytes());
        d[16..20].copy_from_slice(&COUNT_UNIT.to_le_bytes());
        for k in 0..RECORD_BITS {
            set_bit(&mut d, HEAD * 8 + k, bit(rec, k));
        }
        d
    }

    #[test]
    fn the_fury_flies_where_the_controller_faces_and_stops_after() {
        let mut p = Props::new();
        let start = Instant::now();
        let home = position(&p.entry(FURY).expect("fury").record);
        // The controller in a hand, facing along +X (a quarter turn about Y).
        let mut c = records(&baselines()[0].2)[3];
        assert_eq!(entry_of(&c), FURY_CONTROLLER);
        set_bit(&mut c, HELD, true);
        let h = std::f64::consts::FRAC_1_SQRT_2;
        set_rotation(&mut c, [0.0, h, 0.0, h]);
        p.observe(addr(), &message(&c));
        let tick = std::time::Duration::from_micros(8333);
        let mut now = start;
        // Held without the trigger: it turns to the controller, it does not move.
        for _ in 0..(2 * 120) {
            now += tick;
            p.step(now);
        }
        assert!(p.active());
        let r = p.entry(FURY).expect("fury").record;
        let n = nose(rotation(&r));
        assert!(n[0] > 0.9, "{n:?}");
        let still = position(&r);
        assert!((0..3).all(|k| (still[k] - home[k]).abs() < 1e-3), "{still:?}");
        assert!(p.vars().0.is_empty());
        p.on_event(addr(), FURY_ENGINE_ON, 0);
        assert_eq!(p.vars(), (&[(VAR_FURY_ENGINE, 1)][..], true));
        for _ in 0..(8 * 120) {
            now += tick;
            p.step(now);
        }
        assert!(p.active());
        let at = position(&p.entry(FURY).expect("fury").record);
        // Eight seconds at up to 1.07 m/s, mostly along +X.
        assert!(at[0] - home[0] > 4.0 && at[0] - home[0] < 8.6, "{at:?}");
        assert!((at[1] - home[1]).abs() < 1.5 && (at[2] - home[2]).abs() < 1.5, "{at:?}");
        assert!(!bit(&p.entry(FURY).expect("fury").record, ASLEEP));
        // It is in what the server sends.
        assert_eq!(records(&p.broadcast(0, 0)[0].1).iter().filter(|r| entry_of(r) == FURY).count(), 1);
        // Trigger and controller let go: the engine var drops, the ship coasts on.
        p.on_event(addr(), FURY_ENGINE_OFF, 0);
        assert_eq!(p.vars(), (&[(VAR_FURY_ENGINE, 0)][..], true));
        set_bit(&mut c, HELD, false);
        p.observe(addr(), &message(&c));
        let speed = |p: &Props| p.flight.as_ref().map_or(0.0, |f| f.vel.iter().map(|x| x * x).sum::<f64>().sqrt());
        let before = speed(&p);
        for _ in 0..20 {
            now += tick;
            p.step(now);
        }
        assert!(p.active());
        assert!(speed(&p) > before * 0.6, "{} {before}", speed(&p));
        // And sleeps in the end.
        for _ in 0..(60 * 120) {
            now += tick;
            p.step(now);
        }
        assert!(!p.active());
        assert!(bit(&p.entry(FURY).expect("fury").record, ASLEEP));
    }

    #[test]
    fn a_first_grab_of_each_lobby_disc_sets_natives_var() {
        let mut p = Props::new();
        let who: SocketAddr = "1.2.3.4:5".parse().expect("addr");
        p.on_grant(who, 7, 0xd33d_44b7, 1);
        assert_eq!(p.vars(), (&[(0xd279_7da9_9ab3_17a5, 1)][..], true));
        p.on_grant(who, 7, 0xd33d_44b7, 1);
        assert!(!p.vars().1);
        p.on_grant(who, 7, 0xb1c7_5c04, 3);
        assert_eq!(p.vars().0.len(), 1);
    }

    // Every combat-room barrier breaks out of sight, not only the three a capture saw.
    #[test]
    fn every_lobby_barrier_has_its_var() {
        let handles: Vec<u16> = include_str!("data/lobby_combat_barriers.txt")
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.split_whitespace().nth(1).unwrap().parse().unwrap())
            .collect();
        let ours: Vec<u16> = LOBBY_BARRIER_VARS.iter().map(|&(h, _)| h).collect();
        assert_eq!(handles, ours);
    }

    // The quarter-court disc's holder var follows each grant, and is the
    // server's (`ffffffff`) once the holder leaves (captures/netrec-info-20261118).
    #[test]
    fn quarter_court_holder_var_follows_grants() {
        let mut p = Props::new();
        let a: SocketAddr = "1.2.3.4:5".parse().expect("addr");
        let b: SocketAddr = "1.2.3.4:6".parse().expect("addr");
        p.on_grant(a, 0x0002_0001, QC_SET, 0);
        assert!(p.vars().0.contains(&(VAR_QC_HOLDER, 0x0002_0001)));
        p.on_grant(b, 5, QC_SET, 0);
        assert!(p.vars().0.contains(&(VAR_QC_HOLDER, 5)));
        p.forget(a);
        assert!(p.vars().0.contains(&(VAR_QC_HOLDER, 5)));
        p.forget(b);
        assert!(p.vars().0.contains(&(VAR_QC_HOLDER, 0xffff_ffff)));
    }

    // Moves of the disc from the native recording (two samples each).
    #[test]
    fn the_ring_takes_native_goals_and_only_them() {
        // Goals (146.6 s, 242.3 s, 419.9 s, 447.4 s, 601.9 s): the two
        // samples either side of the ring.
        assert!(through_the_ring([-53.543, 1.444, -30.648], [-53.571, 1.396, -30.916]));
        assert!(through_the_ring([-53.452, 1.159, -30.583], [-53.529, 1.13, -30.965]));
        assert!(through_the_ring([-53.851, 1.387, -29.97], [-54.214, 1.488, -30.078]));
        assert!(through_the_ring([-53.641, 1.647, -30.691], [-53.926, 1.435, -30.548]));
        assert!(through_the_ring([-53.003, 1.44, -31.594], [-53.302, 1.419, -31.334]));
        // The same move backwards: from behind the ring.
        assert!(!through_the_ring([-53.571, 1.396, -30.916], [-53.543, 1.444, -30.648]));
        // Past the ring's edge (463.7 s, 1.42 m from its centre): no goal.
        assert!(!through_the_ring([-54.085, 2.331, -29.903], [-54.125, 2.435, -30.062]));
    }

    // Native's goals were all 2-pointers: first free positions of three of
    // them (146.1 s, 241.9 s, 419.6 s) and one close to the ring. A shot from
    // well outside the bubble is a 3-pointer, and an unseen release 2.
    #[test]
    fn the_bubble_splits_twos_and_threes() {
        use super::super::stats::{GOAL_INSIDE_SHOT, GOAL_LONG_SHOT};
        for at in [[-52.82, 2.693, -23.675], [-52.217, 1.624, -24.457], [-47.613, -0.347, -28.12], [-53.003, 1.44, -33.594]] {
            assert_eq!(qc_points(Some(at)), (2, GOAL_INSIDE_SHOT), "{at:?}");
        }
        assert_eq!(qc_points(Some([-45.0, 1.5, -26.0])), (3, GOAL_LONG_SHOT));
        assert_eq!(qc_points(Some([-57.241, 1.975, -20.447])), (3, GOAL_LONG_SHOT));
        assert_eq!(qc_points(None), (2, GOAL_INSIDE_SHOT));
    }

    #[test]
    fn a_shot_from_outside_the_bubble_scores_three() {
        let mut p = Props::new();
        let who: SocketAddr = "1.2.3.4:5".parse().expect("addr");
        p.observe(who, &qc_record([-44.9, 1.6, -25.8], true));
        p.observe(who, &qc_record([-45.0, 1.5, -26.0], false));
        p.observe(who, &qc_record([-53.543, 1.444, -30.648], false));
        p.observe(who, &qc_record([-53.571, 1.396, -30.916], false));
        let g = p.take_goal().expect("goal");
        assert_eq!(g.points, 3);
    }

    fn qc_record(pos: [f64; 3], held: bool) -> Vec<u8> {
        let mut r = [0u8; RECORD_BYTES];
        set_field(&mut r, ENTRY_BIT, ENTRY_BITS, u32::from(QC_ENTRY));
        set_bit(&mut r, HELD, held);
        set_position(&mut r, pos);
        set_velocity(&mut r, [-1.25, -2.15, -12.06]);
        let mut d = vec![0u8; (HEAD * 8 + RECORD_BITS).div_ceil(64) * 8];
        d[..4].copy_from_slice(&2u32.to_le_bytes());
        d[4..8].copy_from_slice(&QC_SET.to_le_bytes());
        d[16..20].copy_from_slice(&COUNT_UNIT.to_le_bytes());
        for k in 0..RECORD_BITS {
            if bit(&r, k) {
                set_bit(&mut d, HEAD * 8 + k, true);
            }
        }
        d
    }

    #[test]
    fn a_goal_holds_the_lobby_three_seconds() {
        let mut p = Props::new();
        let who: SocketAddr = "1.2.3.4:5".parse().expect("addr");
        // Native 146.06 s: the last sample in the hand, the first free one.
        p.observe(who, &qc_record([-52.798, 2.743, -23.436], true));
        p.observe(who, &qc_record([-52.82, 2.693, -23.675], false));
        p.observe(who, &qc_record([-53.543, 1.444, -30.648], false));
        assert!(p.take_goal().is_none());
        p.observe(who, &qc_record([-53.571, 1.396, -30.916], false));
        let g = p.take_goal().expect("goal");
        assert_eq!(g.by, who);
        assert_eq!((g.points, g.goal_type), (2, super::super::stats::GOAL_INSIDE_SHOT));
        assert!((g.speed - 12.3).abs() < 0.1, "{}", g.speed);
        // Native reported 7.41 m.
        assert!((g.distance - 7.4).abs() < 0.2, "{}", g.distance);
        assert!(p.vars().0.contains(&(super::super::msg::VAR_GAME_STATE, LOBBY_ST_GOAL)));
        // Through again during the goal: nothing.
        p.observe(who, &qc_record([-53.543, 1.444, -30.648], false));
        p.observe(who, &qc_record([-53.571, 1.396, -30.916], false));
        assert!(p.take_goal().is_none());
        p.step(Instant::now());
        assert!(!p.take_round_start());
        p.step(Instant::now() + QC_GOAL_HOLD);
        assert!(p.take_round_start());
        assert!(p.vars().0.contains(&(super::super::msg::VAR_GAME_STATE, super::super::msg::ST_PLAYING)));
    }

    #[test]
    fn untouched_sets_are_sent_as_native_sent_them() {
        let p = Props::new();
        let out = p.broadcast(0, 0);
        assert_eq!(out.len(), 3);
        for ((_, _, native), (_, ours)) in baselines().iter().zip(&out) {
            assert_eq!(ours.len(), native.len());
            // All but the time word.
            assert_eq!(ours[..8], native[..8]);
            assert_eq!(ours[12..], native[12..]);
        }
    }

    #[test]
    fn a_taken_object_leaves_the_servers_list_and_returns_asleep() {
        let mut p = Props::new();
        let before = p.broadcast(0, 0)[0].1.len();
        // A client's message for the main disc (entry 0), held: one record, 64 bytes.
        let mut rec = records(&baselines()[0].2)[0];
        set_bit(&mut rec, ASLEEP, false);
        set_bit(&mut rec, HELD, true);
        let mut d = vec![0u8; 64];
        d[4..8].copy_from_slice(&0xb1c7_5c04u32.to_le_bytes());
        d[16..20].copy_from_slice(&COUNT_UNIT.to_le_bytes());
        for k in 0..RECORD_BITS {
            set_bit(&mut d, HEAD * 8 + k, bit(&rec, k));
        }
        p.observe(addr(), &d);
        let during = &p.broadcast(0, 0)[0].1;
        assert!(during.len() < before);
        assert_eq!(u32::from_le_bytes(during[16..20].try_into().expect("4")), 17 * COUNT_UNIT);
        p.forget(addr());
        let after = &p.broadcast(0, 0)[0].1;
        assert_eq!(after.len(), before);
        let recs = records(after);
        let disc = recs.iter().find(|r| entry_of(r) == 0).expect("entry 0");
        assert!(bit(disc, ASLEEP) && !bit(disc, HELD));
    }

    /// Native's lobby combat room (netrec-native-srv-1201): area events on a
    /// handle set that handle's var; a broken barrier's var is 0 until it
    /// respawns; untouched barriers send nothing.
    #[test]
    fn lobby_reflexes_and_barrier_vars_follow_native() {
        let mut p = Props::new();
        p.set_barriers_down(&[]);
        assert!(p.vars().0.is_empty());
        p.on_event(addr(), 0xfbc0_427a_c211_919e, 0xb7);
        assert_eq!(p.vars(), (&[(0xab54_4d4b_2113_0c68, 0)][..], true));
        // The same event on another handle is another area's var.
        p.on_event(addr(), 0xfbc0_427a_c211_919f, 0xa8);
        assert!(p.vars().0.contains(&(0xec48_aa3f_f874_8bae, 0x3f80_0000)));
        p.set_barriers_down(&[65]);
        assert!(p.vars().0.contains(&(0x6a2a_ca43_5523_d9d2, 0)));
        p.set_barriers_down(&[]);
        let (v, changed) = p.vars();
        assert!(changed && v.contains(&(0x6a2a_ca43_5523_d9d2, 1)));
        assert!(!v.iter().any(|e| e.0 == 0x7452_cb20_8066_2e3a));
    }

    /// Native's gear stations (netrec-20261208_043130_7844): slot 1 takes
    /// its second gun (SetBits index 16, handle 0x5e), both vars to 0; the
    /// bit cleared, both back to 1.0. Every var is in the lobby baseline.
    #[test]
    fn gear_station_vars_follow_native() {
        let mut p = Props::new();
        p.on_event(addr(), STATION_TAKEN_B, 0x5e);
        p.on_event(addr(), STATION_TAKEN_A, 0x5e);
        let (v, _) = p.vars();
        assert!(v.contains(&(0x6993_493e_5b62_fe78, 0)) && v.contains(&(0x09f9_757b_57a9_17d2, 0)), "{v:x?}");
        p.station_freed(16);
        let (v, _) = p.vars();
        assert!(v.contains(&(0x6993_493e_5b62_fe78, 0x3f80_0000)) && v.contains(&(0x09f9_757b_57a9_17d2, 0x3f80_0000)));
        // The recording's other handles, by the table.
        for (h, a, b) in [
            (0x4e, 0x051f_a8af_8021_d0f4, 0x6575_94ea_8cea_395e),
            (0x6d, 0x9142_2a93_52f6_6506, 0xf128_16d6_5e3d_8cac),
            (0x7c, 0x928e_54e7_90ab_cdaa, 0xf2e4_68a2_9c60_2400),
        ] {
            assert_eq!(STATION_VARS[usize::from(h - STATION_HANDLE)], (a, b));
        }
        let base = crate::engine::msg::baseline(crate::engine::msg::LEVEL_SOCIAL, 0).expect("lobby baseline");
        for &(a, b) in &STATION_VARS {
            assert!(crate::engine::msg::var_raw(&base[0], a).is_some() && crate::engine::msg::var_raw(&base[0], b).is_some());
            assert!(lo32_var(a) && lo32_var(b));
        }
    }

    /// Native's own shot at the combat area's third prop, and the next one
    /// at it in flight (`netrec-native-srv-1201`, 97.35 s and 97.83 s): the
    /// same speeds, and where it was half a second later.
    #[test]
    fn a_shot_prop_flies_as_natives() {
        let t0 = Instant::now();
        let mut p = Props::new();
        let state = |p: &Props| {
            let e = p.sets.iter().find(|s| s.id == COMBAT_SET).unwrap().entries.iter().find(|e| entry_of(&e.record) == 2).unwrap();
            (position(&e.record), velocity(&e.record), bit(&e.record, ASLEEP))
        };
        let near = |a: [f64; 3], b: [f64; 3], by: f64| (0..3).all(|k| (a[k] - b[k]).abs() < by);
        let run = |p: &mut Props, from: u64, to: u64| (from..to).step_by(8).for_each(|ms| p.step(t0 + Duration::from_millis(ms)));
        assert!(state(&p).2 && !p.active());
        p.shoot(Shot::Bullet { at: [41.104, 1.029, -23.607], velocity: [-5.03, 4.402, -129.828], damage: 11.0 }, t0);
        run(&mut p, 0, 16);
        assert!(state(&p).2, "the bullet is still on its way");
        run(&mut p, 16, 56);
        let (_, v, asleep) = state(&p);
        assert!(!asleep && near(v, [-0.44, 0.38, -11.0], 0.05), "{v:?}");
        assert!(p.active(), "sent at the fast rate");
        run(&mut p, 56, 480);
        p.shoot(Shot::Bullet { at: [41.096, 1.028, -23.609], velocity: [-7.539, 3.677, -129.729], damage: 11.0 }, t0 + Duration::from_millis(480));
        run(&mut p, 480, 584);
        let (at, v, _) = state(&p);
        assert!(near(v, [-1.06, 0.69, -21.97], 0.05), "{v:?}");
        assert!(near(at, [40.63, 1.37, -33.2], 1.2), "{at:?}");
        // The others lie where they were; a miss moves nothing.
        assert_eq!(p.sets.iter().find(|s| s.id == COMBAT_SET).unwrap().entries.iter().filter(|e| e.sim.is_some()).count(), 1);
        let mut q = Props::new();
        q.shoot(Shot::Bullet { at: [41.104, 1.329, -23.607], velocity: [0.0, 0.0, -130.0], damage: 11.0 }, t0);
        run(&mut q, 0, 400);
        assert!(!q.active());
    }

    #[test]
    fn a_blast_pushes_props_away() {
        let now = Instant::now();
        let mut p = Props::new();
        // 0.12 m from the fourth prop (45.6, 2.33, -24.7), as a player's COMET (2026-12-21).
        p.shoot(Shot::Blast { at: [45.509, 2.259, -24.696], radius: 0.9, damage: 21.0 }, now);
        let set = p.sets.iter().find(|s| s.id == COMBAT_SET).unwrap();
        let v: Vec<[f64; 3]> = set.entries.iter().map(|e| velocity(&e.record)).collect();
        assert!(v[3][0] > 10.0 && v[3][1] > 5.0, "{v:?}");
        assert_eq!(v[..3], [[0.0; 3]; 3], "out of its reach");
        for k in 1..400 {
            p.step(now + Duration::from_millis(k * 8));
        }
        let set = p.sets.iter().find(|s| s.id == COMBAT_SET).unwrap();
        let at = position(&set.entries[3].record).map(|x| x as f32);
        assert!(super::super::walls::solid(super::super::msg::LEVEL_SOCIAL).unwrap().contains(at), "still in the lobby: {at:?}");
    }

    fn at(p: &Props, set: u32, n: u8) -> &Entry {
        p.sets.iter().find(|s| s.id == set).unwrap().entries.iter().find(|e| entry_of(&e.record) == n).unwrap()
    }

    /// Native (netrec-native-xmas-20261220): taken back, an object goes on
    /// from its player's last state under the next generation, and what
    /// that player's game still sends for a frame changes nothing. Its next
    /// grant, a generation on, is theirs again.
    #[test]
    fn an_object_taken_back_has_a_new_generation() {
        let mut p = Props::new();
        let mut r = at(&p, FURY_SET, 0).record;
        set_field(&mut r, 0, ASLEEP, 3);
        set_bit(&mut r, ASLEEP, false);
        set_velocity(&mut r, [1.0, 0.0, 0.0]);
        p.observe(addr(), &message(&r));
        assert!(p.take_back().is_empty());
        p.expire(Instant::now() + SILENCE + Duration::from_millis(100));
        assert_eq!(p.take_back(), [(FURY_SET, 0, 4)]);
        let e = at(&p, FURY_SET, 0);
        assert_eq!((field(&e.record, 0, ASLEEP), velocity(&e.record)), (4, [1.0, 0.0, 0.0]));
        p.observe(addr(), &message(&r));
        assert!(at(&p, FURY_SET, 0).owner.is_none(), "a late record of the old owner");
        set_field(&mut r, 0, ASLEEP, 5);
        p.observe(addr(), &message(&r));
        assert_eq!(at(&p, FURY_SET, 0).owner, Some(addr()));
    }

    /// The Fury a player bumped comes back to the server after a second,
    /// still moving, and at once when the trigger is pressed: the engine works.
    #[test]
    fn a_bumped_fury_is_the_servers_again() {
        for (mut p, var) in [(Props::new(), VAR_FURY_ENGINE), (Props::christmas(), VAR_FURY_ENGINE_XMAS)] {
            let (fury, ctl) = (p.fury, p.fury_ctl);
            let mut ship = at(&p, FURY_SET, fury).record;
            set_field(&mut ship, 0, ASLEEP, 1);
            set_bit(&mut ship, ASLEEP, false);
            set_velocity(&mut ship, [0.0, 0.5, 0.0]);
            p.observe(addr(), &message(&ship));
            let t = Instant::now();
            p.step(t + Duration::from_millis(500));
            assert!(at(&p, FURY_SET, fury).owner.is_some());
            p.step(t + Duration::from_millis(1100));
            assert!(at(&p, FURY_SET, fury).owner.is_none());
            assert!(p.flight.as_ref().is_some_and(|f| f.vel[1] > 0.4), "it drifts on");
            // Bumped again, then flown.
            set_field(&mut ship, 0, ASLEEP, 3);
            p.observe(addr(), &message(&ship));
            let mut c = at(&p, FURY_SET, ctl).record;
            set_bit(&mut c, HELD, true);
            p.observe(addr(), &message(&c));
            p.fury_event(addr(), FURY_ENGINE_ON);
            assert!(at(&p, FURY_SET, fury).owner.is_none());
            assert_eq!(p.vars().0, [(var, 1)]);
            assert_eq!(p.take_back(), [(FURY_SET, u32::from(fury), 2), (FURY_SET, u32::from(fury), 4)]);
        }
    }

    /// Thrust at a wall for ten seconds, let go and taken again: the ship
    /// stays on its side, does not shake there, and flies off again.
    #[test]
    fn the_fury_stays_out_of_the_walls() {
        for mut p in [Props::new(), Props::christmas()] {
            let walls = p.walls().unwrap();
            let (fury, ctl) = (p.fury, p.fury_ctl);
            let mut c = at(&p, FURY_SET, ctl).record;
            set_bit(&mut c, HELD, true);
            let mut now = Instant::now();
            let h = std::f64::consts::FRAC_1_SQRT_2;
            // Down, up, along X.
            for q in [[h, 0.0, 0.0, h], [-h, 0.0, 0.0, h], [0.0, h, 0.0, h]] {
                set_rotation(&mut c, q);
                p.observe(addr(), &message(&c));
                p.fury_event(addr(), FURY_ENGINE_ON);
                let mut last = position(&at(&p, FURY_SET, fury).record).map(|x| x as f32);
                let mut turns = 0;
                let mut dir = [0.0f64; 3];
                for i in 0..(30 * 120) {
                    now += Duration::from_micros(8333);
                    p.observe(addr(), &message(&c));
                    p.step(now);
                    let r = at(&p, FURY_SET, fury).record;
                    let to = position(&r).map(|x| x as f32);
                    assert!(!walls.blocked(last, to, 0.0), "through a wall: {last:?} -> {to:?}");
                    last = to;
                    let v = velocity(&r);
                    if i > 25 * 120 && (0..3).map(|k| v[k] * dir[k]).sum::<f64>() < 0.0 {
                        turns += 1;
                    }
                    dir = v;
                }
                assert!(turns < 40, "it shakes: {turns} turns in 5 s at {last:?}");
                p.fury_event(addr(), FURY_ENGINE_OFF);
            }
        }
    }

    /// The ship runs into a prop: the server moves the prop, smoothly, and
    /// it is the server's own state all along. A player's object does the same.
    #[test]
    fn an_object_run_into_is_knocked_along() {
        for players in [false, true] {
            let mut p = Props::christmas();
            let fury = p.fury;
            // Well clear of everything: a prop in the way of the ship.
            let mid = [-8.0, 1.5, 1.0];
            let target = p.sets[0].entries.iter().map(|e| entry_of(&e.record)).find(|&n| n != fury && n != p.fury_ctl && n != super::super::xmas::SAT).unwrap();
            for e in &mut p.sets[0].entries {
                let n = entry_of(&e.record);
                if n == target {
                    set_position(&mut e.record, mid);
                } else if n == fury {
                    set_position(&mut e.record, [mid[0] - 0.6, mid[1], mid[2]]);
                    set_velocity(&mut e.record, [1.0, 0.0, 0.0]);
                    set_bit(&mut e.record, ASLEEP, false);
                }
            }
            let mut ship = at(&p, FURY_SET, fury).record;
            let t0 = Instant::now();
            let mut last = mid;
            for i in 1..=180 {
                let now = t0 + Duration::from_micros(8333 * i);
                if players {
                    // The player's game flies it on through.
                    set_bit(&mut ship, HELD, true);
                    set_position(&mut ship, [mid[0] - 0.6 + 0.008_333 * i as f64, mid[1], mid[2]]);
                    p.observe(addr(), &message(&ship));
                }
                p.step(now);
                let r = at(&p, FURY_SET, target).record;
                let to = position(&r);
                assert!((0..3).all(|k| (to[k] - last[k]).abs() < 0.03), "a jump: {last:?} -> {to:?}");
                last = to;
            }
            let v = velocity(&at(&p, FURY_SET, target).record);
            assert!(v[0] > 0.8 && last[0] - mid[0] > 0.5, "{players}: {v:?} {last:?}");
            assert!(at(&p, FURY_SET, target).owner.is_none() && !bit(&at(&p, FURY_SET, target).record, ASLEEP));
        }
    }
}
