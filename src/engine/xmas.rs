//! The christmas lobby (`--season ask|xmas`): what native's server does there
//! that a client cannot do for itself.
//!
//! A lobby holds players of both kinds. Before it loads the level, a game that
//! has the map asks for it (`veilnet::LOBBY_ASK`, a raw packet); once in, it
//! says over its own connection which lobby it is in (`veilnet::LOBBY_IN`).
//! The one object set that differs (`b1c75c04`) is kept once for each kind and
//! never crosses over; the rest of the lobby is shared.
//!
//! From a native server running the PC christmas lobby (pc-xmas-8516c604
//! `mpl_lobby_b2`, which keeps the stock level hash), recorded with
//! NetRecorder: `captures/netrec-native-xmas-20261220` (200 s, one client).
//!
//! - **The objects.** Set `b1c75c04` holds 36 objects (entries 0 and
//!   10..=44) instead of stock's 18 (0..=17): `props_b1c75c04_xmas.hex` is
//!   native's first message for it, every object where it starts. The other
//!   lobby sets are stock's.
//! - **The Fury.** It flies as in the stock lobby; only its entries differ:
//!   the ship is 28, its controller 44 (29 is its stand). Grabbing the
//!   controller woke 28 on the server, and the ship moved under it.
//! - **The cube sat** (entry 10, script `8af13004a97ce83a`, net actor
//!   `82fcb72c482b322f`). Native's copy of the script flies it, so every
//!   client sees one sat. It follows the level's own path nodes ([`ROUTE`],
//!   from the map package): snowball stops, and nodes it passes. At 2 m/s² it
//!   speeds up to 1.5 m/s, slowing to twice its distance from a stop (1/s);
//!   its nose (+Z) turns the way it flies, and at a stop to the snowball
//!   there. About half a second after it has settled it raises
//!   `nevt_to_all_snowball_respawn` (with `..._respawn_vo` every second or
//!   third time) and *that stop's snowball* goes home; a second later it
//!   flies on. Clients never send those events. A player who lets go of it
//!   loses it to the server at once.
//!
//!   Not reproduced: the side trips the level takes only while a player is
//!   in certain volumes (nodes 19 to 22 and 32 to 39), the sat homing on
//!   players and shooting snowballs at them (native fired once in 200 s).
//!   Not native's: the way back to the route from where a player let go of
//!   it ([`CubeSat::resume`]).
//! - **The train** (script `da6485f96b3c9ac4`, net actor `d61d6f2065dfc3c9`).
//!   Its place comes from the server's clock (`R15NetServerTimeMod`), which
//!   every client already gets from this server. Native's server also raises
//!   `nevt_to_all_snd_train_whistle` on it every 35 to 41 s.
//!
//! Event handles are this server's own for those actors (the lobby's
//! IdsResponse, `msg::social_handle`), not native's.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

use super::body::{Body, Shape};
use super::props::{angular_velocity, turn};
use super::walls::Walls;
use crate::wire::symbol::symbol;

/// Who gets the christmas lobby on this server (`--season`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Season {
    /// Nobody.
    None,
    /// The players whose game asks for it (`ask`). Everyone else in the same
    /// lobby plays the stock one; the default.
    Ask,
    /// Everyone but those whose game says it is in the stock lobby (`xmas`):
    /// for games that have the christmas map but cannot ask.
    All,
}

static SEASON: AtomicU8 = AtomicU8::new(0);

pub fn set_season(s: Season) {
    SEASON.store(s as u8, Ordering::Relaxed);
}

pub fn season() -> Season {
    match SEASON.load(Ordering::Relaxed) {
        1 => Season::Ask,
        2 => Season::All,
        _ => Season::None,
    }
}

pub fn season_from(name: &str) -> Season {
    match name {
        "xmas" => Season::All,
        "ask" => Season::Ask,
        _ => Season::None,
    }
}

/// `veilnet::LOBBY_ASK`'s wish and `LOBBY_ANSWER`'s grant: the christmas lobby.
pub const WANT_XMAS: u8 = 1;
/// A game about to load its lobby asks which one it may have: what it is
/// granted. It is only an answer: which lobby a player is in, its game says
/// over its own connection (`veilnet::LOBBY_IN`).
pub fn on_ask(season: Season, want: u8) -> u8 {
    if season == Season::None { 0 } else { want & WANT_XMAS }
}

/// The lobby set's entries that differ from stock.
pub const FURY: u8 = 28;
pub const FURY_CONTROLLER: u8 = 44;
pub const SAT: u8 = 10;

/// The cube sat's script: its net actor and the module its events name.
pub const SAT_ACTOR: u64 = 0x82fc_b72c_482b_322f;
pub const SAT_MODULE: u64 = 0xdde3_022b_7133_c262;
/// The train's script.
pub const TRAIN_ACTOR: u64 = 0xd61d_6f20_65df_c3c9;
pub const TRAIN_MODULE: u64 = 0x6aea_99ee_b2ba_b6c4;

pub const EV_SNOWBALL_RESPAWN: u64 = symbol("nevt_to_all_snowball_respawn");
pub const EV_SNOWBALL_RESPAWN_VO: u64 = symbol("nevt_to_all_snowball_respawn_vo");
pub const EV_TRAIN_WHISTLE: u64 = symbol("nevt_to_all_snd_train_whistle");

/// A snowball broke against something: its player's game tells the server
/// (one name for each of its three shapes).
pub const EV_SNOWBALL_DESTROYED: [u64; 4] = [
    symbol("nevt_to_server_snowball_destroyed"),
    symbol("nevt_to_server_snowball_destroyed_0"),
    symbol("nevt_to_server_snowball_destroyed_1"),
    symbol("nevt_to_server_snowball_destroyed_2"),
];
/// The shapes a snowball comes back in, one after the other (its script's
/// `(shape + 1) % 3`).
pub const SNOWBALL_SHAPES: u64 = 3;
/// The sat's own snowball, the one it shoots: broken (hidden) until then in
/// native's first full set of vars.
pub const SAT_SNOWBALL: u8 = 11;

/// The snowballs (script `9435dac4d519b449`): entry, net actor, and their two
/// replicated vars. The first is 1 while the ball is broken: every client
/// hides it then, those who join later too. The second is its shape. Native's
/// server sets the first when a player's game says the ball broke, and at the
/// sat's stop clears it and moves the shape on (108.4 to 192.7 s of the
/// recording: seven broken, four back). A var's id is a CSymbol64 of a name
/// holding the ball's net handle: native's, with this server's handles in
/// them (`tools/gen_combat_vars.py`'s `barrier_var`, which gives all 17 of
/// native's own from one).
pub const SNOWBALLS: [(u8, u64, u64, u64); 17] = [
    (11, 0x04c9_6cea_21d8_263b, 0xb1d5_c75f_d6ee_a44c, 0xd153_d95b_0c34_26da),
    (12, 0xd018_daca_80eb_796d, 0xc181_2a19_3cab_496a, 0xa107_341d_e671_cbfc),
    (13, 0x7676_adaa_2b57_f737, 0xf5f9_d62e_b4c1_dfae, 0x957f_c82a_6e1b_5d38),
    (14, 0x3ba0_d638_2a00_a435, 0xb375_caeb_32ad_900e, 0xd3f3_d4ef_e877_1298),
    (15, 0x6b10_1276_1412_5dab, 0x9bd5_3a0b_8bc1_c560, 0xfb53_240f_511b_47f6),
    (16, 0xf61e_0b75_2e04_a397, 0x7c10_2b05_710e_3518, 0x1c96_3501_abd4_b78e),
    (17, 0x09e4_c86e_9aff_c5c3, 0xf635_a85a_769c_7702, 0x96b3_b65e_ac46_f594),
    (18, 0x8989_a416_0ddc_0891, 0x2574_cd12_7d2c_4536, 0x45f2_d316_a7f6_c7a0),
    (19, 0x4f66_5393_144e_86a5, 0xdc35_550e_2bb3_162e, 0xbcb3_4b0a_f169_94b8),
    (20, 0xb09c_9088_a0b5_e0f1, 0xdff9_2b7a_e9ee_be82, 0xbf7f_357e_3334_3c14),
    (21, 0x3603_bef1_4e3f_1d03, 0xf495_a5ee_92df_4340, 0x9413_bbea_4805_c1d6),
    (22, 0x6f92_c02d_c308_6cff, 0xeb81_d74d_6184_2846, 0x8b07_c949_bb5e_aad0),
    (23, 0x16e5_a934_ebac_ba6f, 0x5780_2de0_732a_9c52, 0x3706_33e4_a9f0_1ec4),
    (24, 0x4e67_8d56_f6dc_99d7, 0xc24d_546d_fef6_e1c6, 0xa2cb_4a69_242c_6350),
    (25, 0x120d_9aff_50a4_1625, 0xe84d_a939_a3d9_80ea, 0x88cb_b73d_7903_027c),
    (26, 0x88ac_c7f7_a908_fafd, 0x84c1_48a8_789a_ae66, 0xe447_56ac_a240_2cf0),
    (27, 0x7777_736f_c9c5_e845, 0xb219_b92b_14b3_0ce0, 0xd29f_a72f_ce69_8e76),
];

/// The sat's cruising speed (m/s), and how fast it gets there or turns off
/// (m/s²).
const SAT_SPEED: f64 = 1.5;
const SAT_ACCEL: f64 = 2.0;
/// Let go of faster than it flies, it slows down this fast (m/s²).
const SAT_BRAKE: f64 = 8.0;
/// Near a stop its speed is this times the distance left (1/s).
const SAT_APPROACH: f64 = 2.0;
/// Back along the way a player carried it, round corners, it goes slower.
const SAT_BACK_SPEED: f64 = 1.0;
/// A node it passes counts as reached this near (m).
const PASS_RADIUS: f64 = 0.65;
/// The same for a point of the way back.
const BACK_RADIUS: f64 = 0.25;
/// Settled at a stop: this near (m).
const STOP_RADIUS: f64 = 0.02;
/// From settling to the snowball's return, and from there to leaving.
const SETTLE: Duration = Duration::from_millis(500);
const LEAVE: Duration = Duration::from_secs(1);
/// This near a stop (m) it looks at the snowball instead of ahead.
const LOOK_RADIUS: f64 = 0.3;
/// How fast it turns there (s, time constant).
const TURN_TIME: f64 = 0.45;
/// No nearer to where it is going for this long: it is stuck.
const STUCK: Duration = Duration::from_secs(3);
/// After this many ways out of being stuck it is put back at home.
const STUCK_TRIES: u32 = 3;
/// About its size from the centre (m): what has to be clear around its path.
const SAT_RADIUS: f64 = 0.1;
/// The way it was carried is noted this often (m), at most this many points.
const CRUMB: f64 = 0.5;
const CRUMBS_MAX: usize = 600;
/// Moved further in one step, it was not carried there (m).
const CARRY_JUMP: f64 = 3.0;
/// How far it looks for a node to go to (m).
const SEE: f64 = 15.0;

/// What the sat does at a node.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum At {
    /// Stops at this snowball (entry), and brings it back.
    Ball(u8),
    /// Flies past.
    Pass,
    /// Waits (s).
    Wait(f64),
}

/// The sat's loop, from its place in the first native message: the level's
/// path nodes 7 to 17, 23 to 31, 2 to 6 (script `fddb5fb5a78f30fe`). Node 11
/// is where the recorded sat stopped; the package's table lacks it.
pub const ROUTE: [([f64; 3], At); 24] = [
    ([1.518, 1.684, -5.408], At::Ball(16)), // home
    ([2.306, 2.337, -8.598], At::Ball(17)),
    ([-0.989, 1.387, -10.680], At::Ball(18)),
    ([-0.644, 1.768, -14.959], At::Ball(19)),
    ([1.426, 1.001, -17.461], At::Ball(20)),
    ([0.235, 2.358, -20.457], At::Pass),
    ([0.342, 2.267, -25.450], At::Wait(2.25)),
    ([-0.908, 0.414, -15.924], At::Pass),
    ([-5.083, 0.323, -12.575], At::Pass),
    ([-7.102, 2.881, -8.541], At::Pass),
    ([-8.944, 0.987, 2.460], At::Pass),
    ([-8.724, 0.205, 6.491], At::Ball(21)),
    ([-10.040, 1.502, 3.936], At::Ball(22)),
    ([-9.104, 0.577, 3.248], At::Ball(23)),
    ([-6.613, 1.131, 5.171], At::Ball(24)),
    ([-6.972, -0.967, 4.181], At::Ball(25)),
    ([-4.959, 0.528, 3.189], At::Ball(26)),
    ([-4.584, -0.363, 6.026], At::Ball(27)),
    ([-1.533, 0.342, 4.613], At::Pass),
    ([4.820, 1.144, 1.552], At::Pass),
    ([5.824, 0.183, -0.789], At::Ball(12)),
    ([6.858, -1.122, -2.667], At::Ball(13)),
    ([7.554, 0.728, 0.380], At::Ball(14)),
    ([6.114, 0.374, -2.750], At::Ball(15)),
];

type P3 = [f64; 3];

fn len(v: P3) -> f64 {
    v.iter().map(|x| x * x).sum::<f64>().sqrt()
}

fn sub(a: P3, b: P3) -> P3 {
    [0, 1, 2].map(|k| a[k] - b[k])
}

fn cross(a: P3, b: P3) -> P3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

/// The rotation whose nose (+Z) points along `d`, its top as far up as that
/// leaves it (`now`'s own top when `d` is straight up or down).
pub fn facing(d: P3, now: [f64; 4]) -> [f64; 4] {
    let z = d.map(|x| x / len(d).max(1e-9));
    let mut x = cross([0.0, 1.0, 0.0], z);
    if len(x) < 0.05 {
        let [a, b, c, w] = now;
        x = cross([2.0 * (a * b - c * w), 1.0 - 2.0 * (a * a + c * c), 2.0 * (b * c + a * w)], z);
        if len(x) < 0.05 {
            // Its top points there already: about its own side.
            x = [1.0 - 2.0 * (b * b + c * c), 2.0 * (a * b + c * w), 2.0 * (a * c - b * w)];
        }
    }
    let l = len(x);
    let x = x.map(|c| c / l);
    let y = cross(z, x);
    // The matrix with columns x, y, z as a quaternion.
    let (m00, m11, m22) = (x[0], y[1], z[2]);
    let q = if m00 + m11 + m22 > 0.0 {
        [y[2] - z[1], z[0] - x[2], x[1] - y[0], 1.0 + m00 + m11 + m22]
    } else if m00 >= m11 && m00 >= m22 {
        [1.0 + m00 - m11 - m22, x[1] + y[0], z[0] + x[2], y[2] - z[1]]
    } else if m11 >= m22 {
        [x[1] + y[0], 1.0 - m00 + m11 - m22, y[2] + z[1], z[0] - x[2]]
    } else {
        [z[0] + x[2], y[2] + z[1], 1.0 - m00 - m11 + m22, x[1] - y[0]]
    };
    let n = q.iter().map(|c| c * c).sum::<f64>().sqrt();
    q.map(|c| c / n)
}

/// Whether the sat can fly from `a` straight to `b`: nothing in the way of
/// its centre, nor (`wide`) of its sides.
fn clear(walls: Option<&Walls>, a: P3, b: P3, wide: bool) -> bool {
    let Some(w) = walls else { return true };
    let free = |o: P3| !w.blocked([0, 1, 2].map(|k| (a[k] + o[k]) as f32), [0, 1, 2].map(|k| (b[k] + o[k]) as f32), 0.0);
    if !free([0.0; 3]) {
        return false;
    }
    let d = sub(b, a);
    if !wide || len(d) < 1e-6 {
        return true;
    }
    let side = cross(d, if d[1].abs() < 0.9 * len(d) { [0.0, 1.0, 0.0] } else { [1.0, 0.0, 0.0] });
    let side = side.map(|x| x / len(side) * SAT_RADIUS);
    let up = cross(d, side);
    let up = up.map(|x| x / len(up) * SAT_RADIUS);
    free(side) && free(side.map(|x| -x)) && free(up) && free(up.map(|x| -x))
}

/// What a step of the sat's flight led to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Did {
    /// The snowball (entry) at the stop it is at comes back.
    Snowball(u8),
    /// It could not get back to its route: it is home now.
    PutHome,
}

#[derive(Clone, Copy, Debug)]
struct Hold {
    since: Instant,
    /// The snowball's return has been raised.
    fired: bool,
}

/// The cube sat while the server flies it.
pub struct CubeSat {
    pub pos: P3,
    pub vel: P3,
    /// Rotation (x, y, z, w) and world spin (rad/s).
    pub rot: [f64; 4],
    pub spin: P3,
    /// The node it is going to, or at (index into `ROUTE`).
    next: usize,
    hold: Option<Hold>,
    stepped: Instant,
    /// Carried by a player: where it has been since it left the route, and
    /// whether that way has a gap.
    trail: Vec<P3>,
    lost: bool,
    /// The points to go back through before `next`, the last one first.
    back: Vec<P3>,
    /// The nearest it has been to where it is going, and since when.
    best: (f64, Instant),
    stuck: u32,
}

impl CubeSat {
    /// At home, by its first snowball, turned `rot`.
    pub fn new(now: Instant, rot: [f64; 4]) -> Self {
        Self {
            pos: ROUTE[0].0,
            vel: [0.0; 3],
            rot,
            spin: [0.0; 3],
            next: 0,
            hold: None,
            stepped: now,
            trail: Vec::new(),
            lost: false,
            back: Vec::new(),
            best: (f64::MAX, now),
            stuck: 0,
        }
    }

    /// The snowball at the stop it is going to, or at.
    pub fn ball(&self) -> Option<u8> {
        match ROUTE[self.next].1 {
            At::Ball(n) if self.back.is_empty() => Some(n),
            _ => None,
        }
    }

    /// A player has it, at `pos` now: remember the way.
    pub fn carried(&mut self, pos: P3, walls: Option<&Walls>) {
        if self.trail.is_empty() {
            // From where it left its route, or its way back to it.
            self.trail = std::mem::take(&mut self.back);
            self.trail.push(self.pos);
            self.lost = false;
            self.hold = None;
        }
        let last = *self.trail.last().expect("not empty");
        let gone = len(sub(pos, last));
        if gone < CRUMB {
            return;
        }
        if gone > CARRY_JUMP || !clear(walls, last, pos, false) || self.trail.len() >= CRUMBS_MAX {
            self.lost = true;
        }
        // Back near where it was before: the round trip is not needed.
        if let Some(i) = self.trail.iter().position(|p| len(sub(*p, pos)) < CRUMB) {
            self.trail.truncate(i + 1);
        } else if self.trail.len() < CRUMBS_MAX {
            self.trail.push(pos);
        }
    }

    /// The server has it again (a player let go of it), from where and as it
    /// is: on to the nearest node it can fly straight to, else back the way
    /// it was carried.
    pub fn resume(&mut self, pos: P3, vel: P3, rot: [f64; 4], now: Instant, walls: Option<&Walls>) {
        (self.pos, self.vel, self.rot, self.spin) = (pos, vel, rot, [0.0; 3]);
        self.hold = None;
        self.stepped = now;
        self.stuck = 0;
        self.back = std::mem::take(&mut self.trail);
        if !self.to_route(walls, None) {
            if self.lost {
                // Nothing in sight and no way back known: home, next step.
                self.stuck = STUCK_TRIES;
            }
            // As far back along the way as it can see.
            if let Some(i) = self.back.iter().position(|p| len(sub(*p, pos)) < SEE && clear(walls, pos, *p, true)) {
                self.back.truncate(i + 1);
            }
        }
        self.best = (f64::MAX, now);
    }

    /// Make for the nearest node in sight (not `but`), if there is one.
    fn to_route(&mut self, walls: Option<&Walls>, but: Option<usize>) -> bool {
        let far = |i: usize| len(sub(ROUTE[i].0, self.pos));
        let mut near: Vec<usize> = (0..ROUTE.len()).filter(|&i| Some(i) != but && far(i) < SEE).collect();
        near.sort_by(|a, b| far(*a).total_cmp(&far(*b)));
        let Some(i) = near.into_iter().find(|&i| clear(walls, self.pos, ROUTE[i].0, true)) else { return false };
        self.next = i;
        self.back.clear();
        true
    }

    fn put_home(&mut self, now: Instant) -> Did {
        *self = Self::new(now, self.rot);
        Did::PutHome
    }

    /// One step of its flight, off `walls` with its own `shape`. `ball`:
    /// where the snowball of [`Self::ball`] belongs.
    pub fn step(&mut self, now: Instant, walls: Option<&Walls>, shape: &Shape, ball: Option<P3>) -> Option<Did> {
        let dt = now.saturating_duration_since(self.stepped).as_secs_f64().min(0.1);
        self.stepped = now;
        if self.stuck >= STUCK_TRIES {
            return Some(self.put_home(now));
        }
        let (node, at) = ROUTE[self.next];
        let backing = self.back.last().copied();
        let target = backing.unwrap_or(node);
        let to = sub(target, self.pos);
        let dist = len(to);
        let mut did = None;
        let look = if let Some(h) = self.hold.as_mut() {
            (self.vel, self.spin) = ([0.0; 3], [0.0; 3]);
            let waited = now.saturating_duration_since(h.since);
            let leave = match at {
                At::Ball(n) => {
                    if waited >= SETTLE && !h.fired {
                        h.fired = true;
                        did = Some(Did::Snowball(n));
                    }
                    SETTLE + LEAVE
                }
                At::Wait(s) => Duration::from_secs_f64(s),
                At::Pass => Duration::ZERO,
            };
            if waited >= leave {
                self.arrived(now);
            }
            ball.map(|b| sub(b, self.pos))
        } else {
            let stops = backing.is_none() && at != At::Pass;
            let radius = if backing.is_some() { BACK_RADIUS } else { PASS_RADIUS };
            if stops && dist < STOP_RADIUS {
                self.hold = Some(Hold { since: now, fired: false });
                (self.vel, self.stuck) = ([0.0; 3], 0);
            } else if !stops && dist < radius {
                if backing.is_some() {
                    self.back.pop();
                    self.best = (f64::MAX, now);
                    self.to_route(walls, None);
                } else {
                    self.stuck = 0;
                    self.arrived(now);
                }
            } else {
                self.fly(to, dist, if stops { SAT_SPEED.min(SAT_APPROACH * dist) } else if backing.is_some() { SAT_BACK_SPEED } else { SAT_SPEED }, dt, walls, shape);
                self.watch(dist, stops, now, walls);
            }
            match ball {
                Some(b) if dist < LOOK_RADIUS => Some(sub(b, self.pos)),
                _ => (len(self.vel) > 0.1).then_some(self.vel),
            }
        };
        // Nose to where it flies, or to the snowball.
        if let Some(d) = look.filter(|d| len(*d) > 0.02) {
            let before = self.rot;
            self.rot = turn(before, facing(d, before), 1.0 - (-dt / TURN_TIME).exp());
            self.spin = angular_velocity(before, self.rot, dt);
        }
        did
    }

    /// On to the next node.
    fn arrived(&mut self, now: Instant) {
        self.hold = None;
        self.next = (self.next + 1) % ROUTE.len();
        self.best = (f64::MAX, now);
    }

    fn fly(&mut self, to: P3, dist: f64, speed: f64, dt: f64, walls: Option<&Walls>, shape: &Shape) {
        let want = to.map(|x| x / dist.max(1e-9) * speed);
        let dv = sub(want, self.vel);
        let n = len(dv);
        let most = if len(self.vel) > SAT_SPEED * 1.1 { SAT_BRAKE } else { SAT_ACCEL } * dt;
        let k = if n > most { most / n } else { 1.0 };
        for i in 0..3 {
            self.vel[i] += dv[i] * k;
        }
        let f = |v: P3| v.map(|x| x as f32);
        let mut b = Body { p: f(self.pos), v: f(self.vel), q: self.rot.map(|x| x as f32), w: [0.0; 3] };
        // A wall in the way: along it, as its shape allows. In the air it
        // keeps to its own sums (a millimetre of rounding a step adds up).
        if b.glide(walls, shape, dt as f32) {
            (self.pos, self.vel) = (b.p.map(f64::from), b.v.map(f64::from));
        } else {
            for i in 0..3 {
                self.pos[i] += self.vel[i] * dt;
            }
        }
    }

    /// Not getting anywhere? Then another way, and in the end home.
    fn watch(&mut self, dist: f64, stops: bool, now: Instant, walls: Option<&Walls>) {
        if dist < self.best.0 - 0.02 {
            self.best = (dist, now);
        } else if now.saturating_duration_since(self.best.1) >= STUCK {
            if stops && dist < 2.0 * SAT_RADIUS {
                // As near as it gets (something lies in its place): that will do.
                self.hold = Some(Hold { since: now, fired: false });
                self.vel = [0.0; 3];
                return;
            }
            self.stuck += 1;
            tracing::debug!(at = ?self.pos, next = self.next, tries = self.stuck, "christmas cube sat: stuck, trying another way");
            self.best = (f64::MAX, now);
            self.to_route(walls, Some(self.next));
        }
    }
}

/// An event for every peer: (symbol, module, the net actor it is on).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Event {
    pub sym: u64,
    pub module: u64,
    pub actor: u64,
}

/// The scripts' events that go by time or count.
pub struct Timers {
    respawns_to_vo: u32,
    whistle_at: Instant,
}

fn between(lo: f64, hi: f64) -> Duration {
    Duration::from_secs_f64(lo + (hi - lo) * rand::random::<f64>())
}

impl Timers {
    pub fn new(now: Instant) -> Self {
        Self { respawns_to_vo: 2, whistle_at: now + between(35.0, 41.0) }
    }

    /// The sat brings a snowball back.
    pub fn snowball(&mut self) -> Vec<Event> {
        let mut out = vec![Event { sym: EV_SNOWBALL_RESPAWN, module: SAT_MODULE, actor: SAT_ACTOR }];
        self.respawns_to_vo = self.respawns_to_vo.saturating_sub(1);
        if self.respawns_to_vo == 0 {
            out.push(Event { sym: EV_SNOWBALL_RESPAWN_VO, module: SAT_MODULE, actor: SAT_ACTOR });
            self.respawns_to_vo = 2 + u32::from(rand::random::<bool>());
        }
        out
    }

    /// The events due by `now`.
    pub fn due(&mut self, now: Instant) -> Option<Event> {
        (now >= self.whistle_at).then(|| {
            self.whistle_at = now + between(35.0, 41.0);
            Event { sym: EV_TRAIN_WHISTLE, module: TRAIN_MODULE, actor: TRAIN_ACTOR }
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_event_ids() {
        // As captured (little-endian bytes in the recording).
        assert_eq!(EV_SNOWBALL_RESPAWN.to_le_bytes(), [0xb8, 0xe5, 0x99, 0x96, 0xbb, 0xa6, 0x5a, 0xda]);
        assert_eq!(EV_SNOWBALL_RESPAWN_VO.to_le_bytes(), [0x9d, 0x9d, 0xa3, 0xcc, 0xdc, 0xc4, 0x25, 0xf4]);
        assert_eq!(EV_TRAIN_WHISTLE.to_le_bytes(), [0xbb, 0x5e, 0x06, 0x44, 0x36, 0x02, 0x68, 0xee]);
        assert_eq!(SAT_MODULE.to_le_bytes(), [0x62, 0xc2, 0x33, 0x71, 0x2b, 0x02, 0xe3, 0xdd]);
        assert_eq!(TRAIN_MODULE.to_le_bytes(), [0xc4, 0xb6, 0xba, 0xb2, 0xee, 0x99, 0xea, 0x6a]);
    }

    const LEVEL: [f64; 4] = [0.0, 0.0, 0.0, 1.0];
    const TICK: Duration = Duration::from_micros(8333);

    fn shape() -> &'static Shape {
        super::super::body::shape(true, super::super::props::FURY_SET, SAT)
    }

    fn walls() -> Option<&'static Walls> {
        Some(super::super::walls::christmas())
    }

    fn nose(q: [f64; 4]) -> P3 {
        let [x, y, z, w] = q;
        [2.0 * (x * z + y * w), 2.0 * (y * z - x * w), 1.0 - 2.0 * (x * x + y * y)]
    }

    fn cos(a: P3, b: P3) -> f64 {
        (0..3).map(|k| a[k] * b[k]).sum::<f64>() / (len(a) * len(b)).max(1e-9)
    }

    #[test]
    fn it_faces_where_it_is_told() {
        for d in [[1.0, 0.0, 0.0], [0.0, 0.0, -1.0], [-0.5, 0.7, -0.3], [0.2, -0.9, 0.1], [-1.0, 0.0, 0.01], [0.0, 1.0, 0.0]] {
            let q = facing(d, LEVEL);
            assert!(cos(nose(q), d) > 0.9999, "{d:?}: {q:?}");
            assert!((q.iter().map(|x| x * x).sum::<f64>() - 1.0).abs() < 1e-9);
        }
    }

    /// The whole loop in the christmas lobby's real walls: every stop in
    /// order, each one's own snowball brought back, native's speed and pace,
    /// never through a wall or stuck, nose first.
    #[test]
    fn the_sat_flies_its_loop() {
        let t0 = Instant::now();
        let mut s = CubeSat::new(t0, LEVEL);
        let mut t = t0;
        let mut balls = Vec::new();
        let (mut ahead, mut flying) = (0, 0);
        let mut worst = Duration::ZERO;
        for _ in 0..(150 * 120) {
            t += TICK;
            let before = s.pos;
            let did = s.step(t, walls(), shape(), None);
            assert_eq!(s.stuck, 0, "stuck at {:?} on the way to {}", s.pos, s.next);
            worst = worst.max(t.saturating_duration_since(s.best.1));
            assert!(len(sub(s.pos, before)) <= SAT_SPEED * TICK.as_secs_f64() + 1e-4, "too fast at {:?}", s.pos);
            assert!(!walls().unwrap().blocked(before.map(|x| x as f32), s.pos.map(|x| x as f32), 0.0), "through a wall at {:?}", s.pos);
            if len(s.vel) > 1.4 {
                flying += 1;
                ahead += i32::from(cos(nose(s.rot), s.vel) > 0.9);
            }
            if let Some(d) = did {
                balls.push((d, (t - t0).as_secs_f64()));
            }
        }
        println!("{balls:?}\nahead {ahead} of {flying}, longest without progress {worst:?}");
        let want: Vec<Did> = ROUTE.iter().filter_map(|r| if let At::Ball(n) = r.1 { Some(Did::Snowball(n)) } else { None }).collect();
        assert_eq!(want.len(), 16, "every snowball the level respawns");
        assert_eq!(balls.iter().map(|b| b.0).take(17).collect::<Vec<_>>(), [&want[..], &want[..1]].concat());
        assert!(f64::from(ahead) > 0.8 * f64::from(flying), "nose first: {ahead} of {flying}");
        // Native's calls, from one stop to the next (s; not 20 to 21, where a
        // player had the sat, nor 22 to 23, where it shot at one).
        let native = [5.37, 5.98, 6.25, 5.07, 0.0, 4.73, 0.0, 4.90, 5.18, 5.02, 4.73, 12.13, 4.77, 5.52, 5.57, 6.87];
        for (w, n) in balls.windows(2).zip(native).filter(|(_, n)| *n > 0.0) {
            let took = w[1].1 - w[0].1;
            assert!((took - n).abs() < 0.6, "{:?} to {:?}: {took} s, native {n}", w[0].0, w[1].0);
        }
    }

    /// Let go of anywhere on its route it is back at a stop within a minute;
    /// carried round a corner, out of sight of every node, it goes back the
    /// way it came; and with no way back it is put home, not left there.
    #[test]
    fn a_let_go_sat_always_gets_back_to_its_route() {
        let w = walls();
        let stop_within = |s: &mut CubeSat, mut t: Instant, secs: u64| {
            for _ in 0..(secs * 120) {
                t += TICK;
                let was = s.pos;
                match s.step(t, w, shape(), None) {
                    Some(Did::PutHome) => return Some(Did::PutHome),
                    Some(d) => return Some(d),
                    None => assert!(!w.unwrap().blocked(was.map(|x| x as f32), s.pos.map(|x| x as f32), 0.0), "through a wall at {was:?}"),
                }
            }
            None
        };
        let t = Instant::now();
        // Off every node by a little, thrown either way.
        for (i, (p, _)) in ROUTE.iter().enumerate() {
            for v in [[0.0; 3], [0.0, 3.0, 0.0], [-6.0, 0.0, 2.0]] {
                let mut s = CubeSat::new(t, LEVEL);
                s.pos = *p;
                s.carried([p[0] + 0.1, p[1] + 0.1, p[2]], w);
                s.resume([p[0] + 0.1, p[1] + 0.1, p[2]], v, LEVEL, t, w);
                assert!(matches!(stop_within(&mut s, t, 60), Some(Did::Snowball(_))), "from node {i} at {v:?}: {:?}", s.pos);
            }
        }
        // Carried far from every node along a bent way.
        let out = [[0.342, 2.267, -25.45], [0.342, 2.267, -20.457]];
        let mut s = CubeSat::new(t, LEVEL);
        s.pos = out[1];
        s.carried(out[1], w);
        s.back = vec![out[1]];
        s.next = 7;
        assert!(stop_within(&mut s, t, 90).is_some(), "back along the way: {:?}", s.pos);
        // Nowhere in the level, and nothing known of the way.
        let mut s = CubeSat::new(t, LEVEL);
        s.carried([500.0, 0.0, 0.0], w);
        assert!(s.lost);
        s.resume([500.0, 0.0, 0.0], [0.0; 3], LEVEL, t, w);
        assert_eq!(stop_within(&mut s, t, 1), Some(Did::PutHome));
        assert_eq!(s.pos, ROUTE[0].0);
    }

    #[test]
    fn a_snowball_call_every_time_and_a_whistle_every_forty_seconds() {
        let t0 = Instant::now();
        let mut tm = Timers::new(t0);
        let whistles = (1..=120).filter(|s| tm.due(t0 + Duration::from_secs(*s)).is_some_and(|e| e.sym == EV_TRAIN_WHISTLE)).count();
        assert!((2..=3).contains(&whistles), "{whistles}");
        let calls: Vec<Event> = (0..30).flat_map(|_| tm.snowball()).collect();
        assert_eq!(calls.iter().filter(|e| e.sym == EV_SNOWBALL_RESPAWN).count(), 30);
        let vo = calls.iter().filter(|e| e.sym == EV_SNOWBALL_RESPAWN_VO).count();
        assert!((10..=15).contains(&vo), "{vo}");
    }

    /// Who is granted the christmas lobby.
    #[test]
    fn a_game_asks_for_its_lobby() {
        use super::super::veilnet::{LOBBY_ANSWER, LOBBY_ASK, PACKET_LEN, lobby_answer, packet};
        let mut ask = packet(LOBBY_ASK, 0x1234_5678);
        ask[5] = WANT_XMAS;
        let answer = |s: Season, d: &[u8]| lobby_answer(d, |w| on_ask(s, w));
        let a = answer(Season::None, &ask).unwrap();
        assert_eq!((a[4], a[5], &a[8..12]), (LOBBY_ANSWER, 0, &ask[8..12]), "refused, but answered at once");
        assert_eq!(a.len(), PACKET_LEN);
        assert_eq!(answer(Season::Ask, &ask).unwrap()[5], WANT_XMAS);
        assert_eq!(answer(Season::All, &ask).unwrap()[5], WANT_XMAS);
        ask[5] = 0;
        assert_eq!(answer(Season::All, &ask).unwrap()[5], 0, "only what it asks for");
        assert!(answer(Season::Ask, &packet(b'H', 0)).is_none(), "other packets are EchoCombat's");
        assert!(answer(Season::Ask, &ask[..15]).is_none());
        assert_eq!([season_from("ask"), season_from("xmas"), season_from("none")], [Season::Ask, Season::All, Season::None]);
    }

    /// The snowballs' net actors are the lobby's, and native's own event.
    #[test]
    fn the_snowballs_are_the_lobbys() {
        assert_eq!(EV_SNOWBALL_DESTROYED[1], 0x7e16_5ce3_d5f4_e3c4);
        for (i, b) in SNOWBALLS.iter().enumerate() {
            assert_eq!(usize::from(b.0), 11 + i);
            let h = super::super::msg::social_handle(b.1).expect("a net handle");
            assert_eq!(super::super::msg::social_actor(h), Some(b.1));
        }
    }
}
