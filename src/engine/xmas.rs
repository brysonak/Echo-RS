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
//!   client sees one sat. It goes from point to point at 1.5 m/s (reaching
//!   it in about a second), stops for about 2 s, and goes on: a loop of 22
//!   stops that came back home after 125 s. [`ROUTE`] is that loop. One
//!   stretch is not native's: the client grabbed the sat at the far end
//!   (0.3, 2.3, -25.3) and let go, and from there native flew without
//!   stopping to (-8.7, 0.2, 6.5). The bends of that flight are pass points
//!   here; native may stop at points the recording never showed.
//!
//!   The script also raises `nevt_to_all_snowball_respawn` every 4.8 to
//!   6.8 s (its snowballs come back), and `..._respawn_vo` with every second
//!   or third of them. Clients never send them. Not reproduced: the sat
//!   homing on players and shooting snowballs at them (native fired once in
//!   200 s), and its turning (the sat keeps the rotation it starts with).
//! - **The train** (script `da6485f96b3c9ac4`, net actor `d61d6f2065dfc3c9`).
//!   Its place comes from the server's clock (`R15NetServerTimeMod`), which
//!   every client already gets from this server. Native's server also raises
//!   `nevt_to_all_snd_train_whistle` on it every 35 to 41 s.
//!
//! Event handles are this server's own for those actors (the lobby's
//! IdsResponse, `msg::social_handle`), not native's.

use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, Instant};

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

/// The sat's cruising speed (m/s), and how fast it gets there or stops (m/s²).
const SAT_SPEED: f64 = 1.5;
const SAT_ACCEL: f64 = 1.5;
/// How long it waits at a stop.
const SAT_HOLD: Duration = Duration::from_secs(2);
/// A pass point counts as reached this near (m).
const PASS_RADIUS: f64 = 0.6;
/// A stop counts as reached this near, and this slow (m, m/s).
const STOP_RADIUS: f64 = 0.03;

/// The sat's loop: (point, stops there). From home, in native's order.
pub const ROUTE: [([f64; 3], bool); 27] = [
    ([1.53, 1.68, -5.40], true), // home
    ([2.30, 2.33, -8.58], true),
    ([-0.97, 1.39, -10.67], true),
    ([-0.65, 1.77, -14.94], true),
    ([1.43, 1.00, -17.46], true),
    ([0.45, 2.10, -20.50], false),
    ([0.34, 2.26, -25.34], true),
    // Not native's (see the module docs): the bends of its flight after a grab.
    ([-0.90, 0.60, -16.70], false),
    ([-4.60, 0.37, -13.00], false),
    ([-6.80, 2.45, -8.90], false),
    ([-8.75, 1.10, 1.50], false),
    ([-8.72, 0.21, 6.47], true),
    ([-10.03, 1.50, 3.95], true),
    ([-9.12, 0.59, 3.26], true),
    ([-6.63, 1.13, 5.16], true),
    ([-6.97, -0.95, 4.19], true),
    ([-4.97, 0.52, 3.19], true),
    ([-4.59, -0.36, 6.01], true),
    ([4.00, 1.00, 1.90], false),
    ([5.82, 0.19, -0.78], true),
    ([6.85, -1.11, -2.65], true),
    ([7.55, 0.72, 0.36], true),
    ([6.12, 0.38, -2.73], true),
    ([4.29, 0.90, -3.79], false),
    ([3.04, 1.25, -4.53], false),
    ([1.85, 1.59, -5.21], false),
    // Then home again (ROUTE[0]).
    ([1.53, 1.68, -5.40], false),
];

fn len(v: [f64; 3]) -> f64 {
    v.iter().map(|x| x * x).sum::<f64>().sqrt()
}

/// The cube sat while the server flies it.
pub struct CubeSat {
    pub pos: [f64; 3],
    pub vel: [f64; 3],
    /// The point it is going to (index into `ROUTE`).
    next: usize,
    hold_until: Option<Instant>,
    stepped: Instant,
}

impl CubeSat {
    /// At home, about to leave for the next point.
    pub fn new(now: Instant) -> Self {
        Self { pos: ROUTE[0].0, vel: [0.0; 3], next: 1, hold_until: Some(now + SAT_HOLD), stepped: now }
    }

    /// The server has it again (a player let go of it): on from where it is,
    /// to the nearest point of the loop.
    pub fn resume(&mut self, pos: [f64; 3], now: Instant) {
        self.pos = pos;
        self.vel = [0.0; 3];
        self.hold_until = None;
        self.stepped = now;
        let d = |i: usize| len([0, 1, 2].map(|k| ROUTE[i].0[k] - pos[k]));
        self.next = (0..ROUTE.len()).min_by(|a, b| d(*a).total_cmp(&d(*b))).unwrap_or(0);
    }

    /// Whether it is waiting at a stop.
    pub fn holding(&self) -> bool {
        self.hold_until.is_some()
    }

    /// One step of its flight.
    pub fn step(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.stepped).as_secs_f64().min(0.1);
        self.stepped = now;
        if let Some(t) = self.hold_until {
            if now < t {
                self.vel = [0.0; 3];
                return;
            }
            self.hold_until = None;
        }
        let (target, stop) = ROUTE[self.next];
        let to = [0, 1, 2].map(|k| target[k] - self.pos[k]);
        let dist = len(to);
        let speed = len(self.vel);
        if stop && dist < STOP_RADIUS && speed < 0.1 || !stop && dist < PASS_RADIUS {
            if stop {
                self.pos = target;
                self.vel = [0.0; 3];
                self.hold_until = Some(now + SAT_HOLD);
            }
            self.next = (self.next + 1) % ROUTE.len();
            return;
        }
        // Full speed, slowing into a stop so as to come to rest on it.
        let want_speed = if stop { SAT_SPEED.min((2.0 * SAT_ACCEL * dist).sqrt()) } else { SAT_SPEED };
        let want = to.map(|x| x / dist.max(1e-9) * want_speed);
        let dv = [0, 1, 2].map(|k| want[k] - self.vel[k]);
        let n = len(dv);
        let k = if n > SAT_ACCEL * dt { SAT_ACCEL * dt / n } else { 1.0 };
        for i in 0..3 {
            self.vel[i] += dv[i] * k;
        }
        // Never past a stop in one step.
        let step = len(self.vel) * dt;
        if stop && step >= dist {
            self.pos = target;
            self.vel = [0.0; 3];
            return;
        }
        for i in 0..3 {
            self.pos[i] += self.vel[i] * dt;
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

/// The scripts' timed events.
pub struct Timers {
    respawn_at: Instant,
    respawns_to_vo: u32,
    whistle_at: Instant,
}

fn between(lo: f64, hi: f64) -> Duration {
    Duration::from_secs_f64(lo + (hi - lo) * rand::random::<f64>())
}

impl Timers {
    pub fn new(now: Instant) -> Self {
        Self { respawn_at: now + between(4.8, 6.8), respawns_to_vo: 2, whistle_at: now + between(35.0, 41.0) }
    }

    /// The events due by `now`.
    pub fn due(&mut self, now: Instant) -> Vec<Event> {
        let mut out = Vec::new();
        if now >= self.respawn_at {
            self.respawn_at = now + between(4.8, 6.8);
            out.push(Event { sym: EV_SNOWBALL_RESPAWN, module: SAT_MODULE, actor: SAT_ACTOR });
            self.respawns_to_vo = self.respawns_to_vo.saturating_sub(1);
            if self.respawns_to_vo == 0 {
                out.push(Event { sym: EV_SNOWBALL_RESPAWN_VO, module: SAT_MODULE, actor: SAT_ACTOR });
                self.respawns_to_vo = 2 + u32::from(rand::random::<bool>());
            }
        }
        if now >= self.whistle_at {
            self.whistle_at = now + between(35.0, 41.0);
            out.push(Event { sym: EV_TRAIN_WHISTLE, module: TRAIN_MODULE, actor: TRAIN_ACTOR });
        }
        out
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

    /// The sat goes round the whole loop at native's pace, stopping at each
    /// stop, never faster than 1.5 m/s, and is home again in about the time
    /// native took (125 s).
    #[test]
    fn the_sat_flies_its_loop() {
        let t0 = Instant::now();
        let mut s = CubeSat::new(t0);
        let mut t = t0;
        let mut stops = 0;
        let mut was_holding = true;
        let mut home_at = None;
        for i in 0..(200 * 90) {
            t += Duration::from_millis(11);
            let before = s.pos;
            s.step(t);
            let moved = len([0, 1, 2].map(|k| s.pos[k] - before[k]));
            assert!(moved <= SAT_SPEED * 0.011 + 1e-6, "too fast at step {i}: {moved}");
            if s.holding() && !was_holding {
                stops += 1;
                if s.pos == ROUTE[0].0 && home_at.is_none() {
                    home_at = Some(t - t0);
                }
            }
            was_holding = s.holding();
        }
        let native_stops = ROUTE.iter().filter(|r| r.1).count();
        assert!(stops >= native_stops, "{stops} stops");
        let home = home_at.expect("came home").as_secs_f64();
        assert!((100.0..160.0).contains(&home), "home after {home} s");
    }

    #[test]
    fn a_let_go_sat_heads_for_the_nearest_point() {
        let t0 = Instant::now();
        let mut s = CubeSat::new(t0);
        s.resume([-8.0, 1.0, 1.0], t0);
        assert_eq!(ROUTE[s.next].0, [-8.75, 1.10, 1.50]);
        assert!(!s.holding());
    }

    #[test]
    fn snowballs_every_few_seconds_and_a_whistle_every_forty() {
        let t0 = Instant::now();
        let mut tm = Timers::new(t0);
        let (mut respawn, mut vo, mut whistle) = (0, 0, 0);
        for s in 1..=120 {
            for e in tm.due(t0 + Duration::from_secs(s)) {
                match e.sym {
                    EV_SNOWBALL_RESPAWN => respawn += 1,
                    EV_SNOWBALL_RESPAWN_VO => vo += 1,
                    EV_TRAIN_WHISTLE => whistle += 1,
                    _ => panic!(),
                }
            }
        }
        assert!((17..=25).contains(&respawn), "{respawn}");
        assert!((5..=12).contains(&vo), "{vo}");
        assert!((2..=3).contains(&whistle), "{whistle}");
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
}
