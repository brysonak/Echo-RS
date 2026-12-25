// Contains code modified from nevr-server-rs (Apache-2.0). See NOTICE.

//! Arena match stats: per-player running totals and the disc tracker that
//! credits them.
//!
//! **Native sends running match totals, not deltas.** In the recorded native
//! game (`captures/native-20261111`) every `SR15NetReliableStatUpdate` repeats
//! the whole total each 3 s (`"Points":{"op":"add","val":2}` again and again,
//! then 5 after a 3-pointer). The binary agrees (`OnScoreCB` accumulates,
//! nothing clears on send).
//!
//! The twelve screen stats, in native's list order. The team update's twelve
//! record hashes follow this same order (`msg::TEAM_STATS`): the recorded
//! team records carry Points at 0, PossessionTime at 4, ShotsOnGoal at 6 and
//! Goals at 8, which is exactly this list.
//!
//! What native's server derives itself (stuns, saves, steals...) has no
//! readable producer, so these are credited from what the server sees:
//! - **Possession, passes, catches, steals, interceptions, saves, shots,
//!   assists, 2/3 points**: from the disc transform, but only the copy sent by
//!   the client that the disc names as its owner (that client simulates it).
//!   A zero-g disc in free flight moves in a straight line at constant speed;
//!   a held one follows a hand. That tells a throw from a carry.
//! - **Stuns**: one per `SR15StunPlayerMsg` the stunner's client sends.
//!
//! Distances are in the disc transform's units (millimetres).

use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stat {
    Points = 0,
    Assists,
    Saves,
    Stuns,
    PossessionTime,
    Steals,
    ShotsOnGoal,
    Interceptions,
    Goals,
    /// No rule credits it yet; it keeps its slot in the list.
    #[allow(dead_code)]
    Blocks,
    Catches,
    Passes,
}

pub const STAT_NAMES: [&str; 12] = [
    "Points",
    "Assists",
    "Saves",
    "Stuns",
    "PossessionTime",
    "Steals",
    "ShotsOnGoal",
    "Interceptions",
    "Goals",
    "Blocks",
    "Catches",
    "Passes",
];

/// An arena player's counts the awards need beyond the screen stats
/// (`awards::ARENA`). Possession runs are in server frames.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct ArenaExtra {
    pub three_point_goals: u32,
    /// Dunker's count: 1-point goals and slam dunks (carried in, 2 points).
    pub dunks: u32,
    pub bounce_goals: u32,
    pub hat_tricks: u32,
    pub clears: u32,
    pub jousts_won: u32,
    pub longest_possession: u32,
    pub possession_run: u32,
    /// SPEEDSTER: the fastest speed (m/s) they held for two body states in
    /// a row, counted from `SPEEDSTER_MIN`; 0 below it.
    pub top_speed: f32,
    /// The last body state's speed (0 after a push).
    pub last_speed: f32,
}

/// SPEEDSTER counts only speeds from this (m/s).
pub const SPEEDSTER_MIN: f32 = 40.0;

impl ArenaExtra {
    /// A goal of theirs: `goals` is their total with it.
    pub fn goal(&mut self, points: u32, goal_type: u16, goals: u32) {
        if points >= 3 {
            self.three_point_goals += 1;
        }
        if points == 1 || goal_type == GOAL_SLAM_DUNK {
            self.dunks += 1;
        }
        if matches!(goal_type, GOAL_BOUNCE_SHOT | GOAL_LONG_BOUNCE_SHOT) {
            self.bounce_goals += 1;
        }
        if goals > 0 && goals % 3 == 0 {
            self.hat_tricks += 1;
        }
    }

    /// Their body's speed (m/s) in a state of theirs. A single state
    /// doesn't count: the speed must hold for two in a row.
    pub fn speed(&mut self, v: f32) {
        let held = v.min(self.last_speed);
        self.last_speed = v;
        if held >= SPEEDSTER_MIN && held > self.top_speed {
            self.top_speed = held;
        }
    }

    /// Someone else pushed them: their speed now isn't theirs.
    pub fn pushed(&mut self) {
        self.last_speed = 0.0;
    }

    /// One more server frame with the disc in their hand.
    pub fn holding(&mut self) {
        self.possession_run += 1;
        self.longest_possession = self.longest_possession.max(self.possession_run);
    }
}

/// One player's running totals. Possession is counted in server frames.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct Stats {
    pub v: [u32; 12],
}

impl Stats {
    pub fn add(&mut self, s: Stat, n: u32) {
        self.v[s as usize] += n;
    }
    pub fn get(&self, s: Stat) -> u32 {
        self.v[s as usize]
    }

    /// The `SR15NetReliableStatUpdate` JSON: every non-zero total, as native
    /// writes them (possession as a real in seconds, the rest integers).
    pub fn to_json(&self, frame_hz: u64) -> String {
        let mut fields = Vec::new();
        for (i, name) in STAT_NAMES.iter().enumerate() {
            let n = self.v[i];
            if n == 0 {
                continue;
            }
            let val = if i == Stat::PossessionTime as usize { format!("{:.6}", n as f32 / frame_hz as f32) } else { n.to_string() };
            fields.push(format!("\"{name}\":{{\"op\":\"add\",\"val\":{val}}}"));
        }
        format!("{{{}}}", fields.join(","))
    }
}

/// Goal types, 1-based in the client's list: slam dunk, inside shot, long
/// shot, bounce shot, long bounce shot, headbutt, long headbutt, bumper
/// shot, long bumper shot, self goal. Native's carried-in goal sent 1.
pub const GOAL_SLAM_DUNK: u16 = 1;
pub const GOAL_INSIDE_SHOT: u16 = 2;
pub const GOAL_LONG_SHOT: u16 = 3;
pub const GOAL_BOUNCE_SHOT: u16 = 4;
pub const GOAL_LONG_BOUNCE_SHOT: u16 = 5;
pub const GOAL_HEADBUTT: u16 = 6;
pub const GOAL_LONG_HEADBUTT: u16 = 7;
/// A bumper shot: thrown at an opponent, who headbutts it into
/// their own goal. The thrower scores.
pub const GOAL_BUMPER_SHOT: u16 = 8;
pub const GOAL_LONG_BUMPER_SHOT: u16 = 9;
pub const GOAL_SELF: u16 = 10;

/// Goal plane depth and ring radius, as the goal detector uses them.
pub const GOAL_DEPTH: i32 = 36_000;
pub const GOAL_RADIUS: i32 = 1_400;
/// The arena's scoring zones (`mpl_arena_a`'s `SR15FlagBaseCD` records,
/// resource 8b5329ab0ac01796; the game's test is `ClassifyScoreZone`,
/// echovr.exe 0x140911220, where the throw's release point is tested):
/// zone 0 is a sphere of 8 m around a point 0.67 m behind each goal's
/// middle, zone 1 one of 250 m (the rest of the arena), zone 2 none.
/// Ours measured 7 m from where the disc crossed into the goal, so the
/// 3-point line was not where the game draws it (VM 2026-12-19).
/// By scoring team: blue scores in the goal at +z, orange at -z.
pub const ZONE_CENTRE_MM: [[f32; 3]; 2] = [[0.0, 0.0, 36_708.0], [0.0, 44.0, -36_737.0]];
/// Zone 0's radius: inside it a goal is worth zone 0's points (2).
pub const THREE_POINT_MM: f32 = 8_000.0;
/// From this far out a goal is in zone 2 (the host's pick, 2026-12-05;
/// native has no zone 2 in the arena).
pub const ZONE_2_MM: f32 = 55_000.0;

/// How far a throw released at `start` was from the zones' centre of the
/// goal `scoring_team` scores in (metres): what `zone_of` takes.
pub fn zone_distance(start: [i32; 3], scoring_team: u8) -> f32 {
    let c = ZONE_CENTRE_MM[usize::from(scoring_team.min(1))];
    let d = [start[0] as f32 - c[0], start[1] as f32 - c[1], start[2] as f32 - c[2]];
    (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt() / 1000.0
}

/// The scoring zone of a goal thrown from `distance_m` from its goal's zone
/// centre (`zone_distance`): 0 inside `THREE_POINT_MM`, 2 from `ZONE_2_MM`,
/// else 1.
pub fn zone_of(distance_m: f32) -> usize {
    let mm = distance_m * 1000.0;
    if mm >= ZONE_2_MM {
        2
    } else if mm >= THREE_POINT_MM {
        1
    } else {
        0
    }
}

/// An assist: the scorer's teammate handed off to the scorer this recently.
pub const ASSIST_WINDOW_US: u64 = 10_000_000;
/// Free flight: at least this fast (mm/ms == m/s)...
const FLIGHT_MIN_SPEED: f32 = 0.6;
/// ...with consecutive velocities this close (m/s).
const FLIGHT_TOLERANCE: f32 = 0.15;
const HISTORY: usize = 48;
/// A bounce: in one step of a flight the disc, at least this fast before
/// and after (m/s), turns by more than this (cosine; about 25 degrees).
const BOUNCE_MIN_SPEED: f32 = 1.0;
const BOUNCE_COS: f32 = 0.9;
/// Turns are ignored for this many samples after the release (see `Flight::free`).
const BOUNCE_AFTER: u8 = 3;
/// A turn is a bounce only with arena geometry this close (metres) to the
/// disc around it, the way it was pushed from (the disc is 0.15 m across the
/// rim; samples come every 10-20 ms, up to 0.4 m apart at shot speeds).
const BOUNCE_REACH: f32 = 0.8;

#[derive(Clone, Copy, Debug)]
struct Sample {
    t_us: u64,
    /// The sender's own clock (µs, wraps), from the transform: free of
    /// network jitter, so velocities use it when present.
    client_us: Option<u32>,
    p: [i32; 3],
}

#[derive(Clone, Copy, Debug)]
struct Flight {
    thrower: u16,
    start: [i32; 3],
    /// Heading into the goal the thrower attacks.
    on_goal: bool,
    /// Sent on its way by a headbutt (disc state 4), not a throw.
    hit: bool,
    /// It has come off a wall since.
    bounced: bool,
    /// It turned in flight (a wall, a player, anything): not a clean pass.
    deflected: bool,
    /// Samples since the release. A turn only counts as a bounce once both
    /// velocity steps it compares are past the release: the first ones still
    /// span the hand's last positions, and a throw's flick turned them enough
    /// to call most inside shots bounce shots (pub, 2026-11-19).
    free: u8,
    /// Already judged as a clear (or not).
    clear_judged: bool,
    /// Already came off the goal it was headed into (`posts`).
    posted: bool,
}

/// A clear (`clears`, the long_arm award): a throw released in the thrower's
/// own half at least this far from centre (mm) that crosses centre before
/// anyone catches it, still at `CLEAR_MIN_SPEED`. A headbutt is no clear.
/// Native's own rule is unrecorded.
pub const CLEAR_FROM_MM: f32 = 12_000.0;
/// A clear's speed where it crosses centre (m/s): a drifting disc is none.
pub const CLEAR_MIN_SPEED: f32 = 5.0;
/// A shot on goal that bounces off a surface within this much of the goal's
/// plane came off the goal (its ring, or the wall around it).
const POST_REACH_MM: i32 = 3_000;

/// What the tracker reports about a goal.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GoalInfo {
    pub points: u32,
    /// The client's goal type list, 1-based: see `GOAL_*`.
    pub goal_type: u16,
    pub assister: Option<u16>,
    /// The player credited when it is not the disc's owner (a bumper shot:
    /// the thrower, while the opponent who hit it in owns the disc).
    pub scorer: Option<u16>,
    /// Disc speed at the goal (m/s) and release-to-goal distance (m).
    pub speed: f32,
    pub distance: f32,
}

#[derive(Default)]
pub struct DiscTracker {
    hist: VecDeque<Sample>,
    owner: Option<(u16, u8)>,
    /// The previous owner, its team and when the current owner took over.
    handoff: Option<(u16, u8, u64)>,
    flight: Option<Flight>,
    /// The current flight already credited a shot on goal.
    shot_credited: bool,
    /// The throw the current owner took out of the air from the other team:
    /// (thrower, thrower's team, where it was released). Gone once the new
    /// owner has the disc in a hand.
    bumped: Option<(u16, u8, [i32; 3])>,
    pub credits: Vec<(u16, Stat)>,
    /// Clears (slots), for the awards: not a screen stat.
    pub clears: Vec<u16>,
    /// A throw being timed: (thrower, samples since the release, top speed).
    timing: Option<(u16, u8, f32)>,
    /// Throws timed (thrower, release speed m/s), for the cheat checks.
    pub throw_speeds: Vec<(u16, f32)>,
    /// Shots on goal that came off the goal or the wall around it instead
    /// of going in (thrower slots), for the announcer.
    pub posts: Vec<u16>,
    /// The other team took a disc nobody had held for
    /// `announcer::POSSESSION_LOOSE_S` (slot, team), for the announcer.
    pub pickups: Vec<(u16, u8)>,
    /// Passes caught at least `announcer::PASS_CALL_MIN_M` from their
    /// release (catcher slots), for the announcer.
    pub long_passes: Vec<u16>,
    /// When the disc was last in a hand.
    last_held_us: u64,
}

/// A throw's speed is its fastest step among the first `THROW_STEPS` after
/// the release. The release's own step is left out: it still spans the
/// hand's last held position, and a flick moves the hand faster than the
/// disc leaves it. (Our pubs, 2026-11-19: 147 throws, fastest 18.52 m/s;
/// the game caps a throw at 18.95.)
const THROW_STEPS: u8 = 3;

fn sub(a: [i32; 3], b: [i32; 3]) -> [f32; 3] {
    [(a[0] - b[0]) as f32, (a[1] - b[1]) as f32, (a[2] - b[2]) as f32]
}
fn len(v: [f32; 3]) -> f32 {
    (v[0] * v[0] + v[1] * v[1] + v[2] * v[2]).sqrt()
}

/// Blue attacks +depth (the goal detector: `blue_scored = depth > 0`).
/// A thrown disc the defending team takes this close in front of its own
/// goal (from the goal's plane, and from its axis), having come toward that
/// goal, is a save even when the throw's last samples no longer point into
/// the goal circle.
pub const SAVE_ZONE_DEPTH_MM: f32 = 8_000.0;
pub const SAVE_ZONE_RADIUS_MM: f32 = 4_500.0;

/// Whether `at` is in front of the goal `attacker` shoots at, inside the save zone.
fn in_save_zone(at: [i32; 3], attacker: u8) -> bool {
    let s = attack_sign(attacker);
    let depth = GOAL_DEPTH as f32 - at[2] as f32 * s;
    let off_axis = (at[0] as f32).hypot(at[1] as f32);
    (-1_000.0..=SAVE_ZONE_DEPTH_MM).contains(&depth) && off_axis <= SAVE_ZONE_RADIUS_MM
}

fn attack_sign(team: u8) -> f32 {
    if team == 0 { 1.0 } else { -1.0 }
}

impl DiscTracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// Forget everything (a goal, a relaunch: the server holds the disc).
    pub fn reset(&mut self) {
        self.hist.clear();
        self.owner = None;
        self.handoff = None;
        self.flight = None;
        self.shot_credited = false;
        self.bumped = None;
        self.timing = None;
        self.last_held_us = 0;
    }

    /// The disc in flight is a bumper shot for `scoring_team` if it goes in
    /// now: one of its players threw it, and an opponent hit it on (did not
    /// catch it) toward that opponent's own goal.
    pub fn bumper(&self, scoring_team: u8) -> bool {
        self.bumped.is_some_and(|(_, team, _)| team == scoring_team)
            && self.owner.is_some_and(|(_, team)| team != scoring_team)
            && self.flight.is_some_and(|f| f.hit)
    }

    /// Who had the disc last, and their team.
    pub fn owner_and_team(&self) -> Option<(u16, u8)> {
        self.owner
    }

    pub fn owner(&self) -> Option<u16> {
        self.owner.map(|(s, _)| s)
    }

    /// Velocity (mm/ms) between the last two distinct samples.
    fn velocity(&self, back: usize) -> Option<[f32; 3]> {
        let n = self.hist.len();
        if n < back + 2 {
            return None;
        }
        let (a, b) = (self.hist[n - 2 - back], self.hist[n - 1 - back]);
        let dt_us = match (a.client_us, b.client_us) {
            (Some(x), Some(y)) => u64::from(y.wrapping_sub(x)),
            _ => b.t_us.saturating_sub(a.t_us),
        };
        let dt = dt_us as f32 / 1000.0;
        if dt <= 0.0 {
            return None;
        }
        let d = sub(b.p, a.p);
        Some([d[0] / dt, d[1] / dt, d[2] / dt])
    }

    /// Whether the disc's last turn was at a surface of the arena: from the
    /// samples around it, level geometry within `BOUNCE_REACH` the way the
    /// turn pushed it from (a bounce pushes the disc off what it hit; a turn
    /// in open air, a player's hand or body, has nothing there).
    fn at_a_surface(&self) -> bool {
        let Some(w) = super::walls::of(super::msg::LEVEL_ARENA) else { return true };
        let (Some(v0), Some(v1)) = (self.velocity(0), self.velocity(1)) else { return false };
        let into = sub_f(v1, v0);
        let l = len(into);
        if l < 1e-3 {
            return false;
        }
        let into = [into[0] / l * BOUNCE_REACH, into[1] / l * BOUNCE_REACH, into[2] / l * BOUNCE_REACH];
        let n = self.hist.len();
        self.hist.iter().skip(n.saturating_sub(3)).any(|s| {
            let p = [s.p[0] as f32 / 1000.0, s.p[1] as f32 / 1000.0, s.p[2] as f32 / 1000.0];
            w.blocked(p, [p[0] + into[0], p[1] + into[1], p[2] + into[2]], 0.0)
        })
    }

    /// Straight, steady and fast over the last three intervals.
    fn in_free_flight(&self) -> bool {
        let (Some(v0), Some(v1), Some(v2)) = (self.velocity(0), self.velocity(1), self.velocity(2)) else { return false };
        len(v0) >= FLIGHT_MIN_SPEED && len(sub_f(v0, v1)) <= FLIGHT_TOLERANCE && len(sub_f(v1, v2)) <= FLIGHT_TOLERANCE
    }

    /// Does the current straight line carry the disc into `team`'s target goal?
    fn heading_into_goal(&self, team: u8) -> bool {
        let (Some(v), Some(last)) = (self.velocity(0), self.hist.back()) else { return false };
        let sign = attack_sign(team);
        if v[2] * sign <= 0.0 {
            return false;
        }
        let plane = GOAL_DEPTH as f32 * sign;
        let t = (plane - last.p[2] as f32) / v[2];
        if t < 0.0 {
            return false;
        }
        let (x, y) = (last.p[0] as f32 + v[0] * t, last.p[1] as f32 + v[1] * t);
        x * x + y * y <= (GOAL_RADIUS as f32 * 1.1).powi(2)
    }

    /// A disc transform from the client the disc names as its owner.
    /// `team` is that owner's team.
    /// `held`: the client's own word on whether the disc is in a hand
    /// (None: unknown, judged from the motion instead).
    ///
    /// `hit`: the client says a headbutt sent it flying (native:
    /// disc state 4 from the hit's grant on; 0 after a throw, 2 in a hand).
    pub fn sample(&mut self, t_us: u64, client_us: Option<u32>, owner: u16, team: u8, p: [i32; 3], held: Option<bool>, hit: bool) {
        if self.hist.back().is_some_and(|s| s.p == p) {
            return; // the client repeats an unchanged transform
        }
        if self.owner.map(|(s, _)| s) != Some(owner) {
            self.change_owner(t_us, owner, team, p);
        }
        let release = self.hist.back().map(|s| s.p);
        self.hist.push_back(Sample { t_us, client_us, p });
        if self.hist.len() > HISTORY {
            self.hist.pop_front();
        }
        // A throw's speed: headbutts (hit) and catches end the timing.
        if let Some((thrower, steps, top)) = self.timing {
            if held != Some(false) || hit || thrower != owner {
                self.timing = None;
            } else {
                let top = top.max(self.velocity(0).map_or(0.0, len));
                if steps + 1 >= THROW_STEPS {
                    self.throw_speeds.push((thrower, top));
                    self.timing = None;
                } else {
                    self.timing = Some((thrower, steps + 1, top));
                }
            }
        }
        if held == Some(true) || (held.is_none() && self.flight.is_none() && !self.in_free_flight()) {
            self.last_held_us = t_us;
        }
        if held == Some(true) {
            self.flight = None; // carried, however fast
            self.bumped = None; // caught: theirs now
            return;
        }
        if held == Some(false) && self.flight.is_none() {
            if !hit {
                self.timing = Some((owner, 0, 0.0));
            }
            // Just released: the flight starts at the last held position.
            self.flight = Some(Flight { thrower: owner, start: release.unwrap_or(p), on_goal: false, hit, bounced: false, deflected: false, free: 0, clear_judged: false, posted: false });
            self.shot_credited = false;
        }
        let turned = match (self.velocity(0), self.velocity(1)) {
            (Some(v0), Some(v1)) => {
                len(v0) >= BOUNCE_MIN_SPEED && len(v1) >= BOUNCE_MIN_SPEED && (v0[0] * v1[0] + v0[1] * v1[1] + v0[2] * v1[2]) < BOUNCE_COS * len(v0) * len(v1)
            }
            _ => false,
        };
        // Only a turn at the arena's own surfaces is a bounce.
        let off_a_surface = turned && self.at_a_surface();
        if let Some(f) = self.flight.as_mut() {
            f.free = f.free.saturating_add(1);
            if turned && f.free > BOUNCE_AFTER {
                f.deflected = true;
            }
            if hit && !f.hit {
                // Headbutted on in flight: native still measures from the
                // release (its long headbutt goal: thrown, then hit 2.4 s
                // later, reported 8.86 m). The hit's own turn is no bounce.
                f.hit = true;
            } else if turned && f.free > BOUNCE_AFTER && off_a_surface {
                f.bounced = true;
                let near_goal = self.hist.back().is_some_and(|s| s.p[2] as f32 * attack_sign(team) >= (GOAL_DEPTH - POST_REACH_MM) as f32);
                if f.on_goal && !f.posted && f.thrower == owner && near_goal {
                    f.posted = true;
                    self.posts.push(owner);
                }
            }
        }
        if held == Some(false) || self.in_free_flight() {
            if self.flight.is_none() {
                // Released: the flight starts where the straight line began.
                let n = self.hist.len();
                let start = self.hist[n.saturating_sub(4)].p;
                // Already straight for three steps: turns count from here.
                self.flight = Some(Flight { thrower: owner, start, on_goal: false, hit, bounced: false, deflected: false, free: BOUNCE_AFTER, clear_judged: false, posted: false });
                self.shot_credited = false;
            }
            // A clear is judged where the throw crosses centre: still in
            // the thrower's flight (no one caught it on the way), still
            // moving at `CLEAR_MIN_SPEED`. Judging at the release called
            // every forward pass, flick and dropped disc in the own end.
            let v0 = self.velocity(0);
            let z = self.hist.back().map_or(0.0, |s| s.p[2] as f32);
            if let (Some(f), Some(v)) = (self.flight.as_mut(), v0)
                && f.thrower == owner
                && !f.clear_judged
                && z * attack_sign(team) >= 0.0
            {
                f.clear_judged = true;
                let sign = attack_sign(team);
                if !f.hit && -(f.start[2] as f32) * sign >= CLEAR_FROM_MM && v[2] * sign > 0.0 && len(v) >= CLEAR_MIN_SPEED {
                    self.clears.push(owner);
                }
            }
            let on_goal = self.flight.as_ref().is_some_and(|f| f.thrower == owner) && self.heading_into_goal(team);
            if let Some(f) = self.flight.as_mut() {
                // Once on goal, the shot stays one until it comes off the
                // arena's walls: the shooter's last samples before a catch
                // already show the disc turning off the goalie's hand, and
                // judging only those made most goalie saves interceptions.
                f.on_goal = if off_a_surface { on_goal } else { f.on_goal || on_goal };
            }
            if on_goal && !self.shot_credited {
                self.shot_credited = true;
                self.credits.push((owner, Stat::ShotsOnGoal));
            }
        } else if self.flight.is_some_and(|f| f.thrower == owner) && self.velocity(0).is_some_and(|v| len(v) < FLIGHT_MIN_SPEED * 0.5) {
            // Caught again by the thrower, or stopped dead.
            self.flight = None;
        }
    }

    /// The other team took a disc nobody had held for
    /// `POSSESSION_LOOSE_S`: a loose pickup, not a pass picked off or a
    /// disc taken from a hand.
    fn loose_pickup(&mut self, t_us: u64, to: u16, to_team: u8) {
        let loose_us = (super::announcer::POSSESSION_LOOSE_S * 1e6) as u64;
        if self.last_held_us > 0 && t_us.saturating_sub(self.last_held_us) >= loose_us {
            self.pickups.push((to, to_team));
        }
    }

    fn change_owner(&mut self, t_us: u64, to: u16, to_team: u8, at: [i32; 3]) {
        let flight = self.flight.take();
        self.bumped = None;
        if let Some((from, from_team)) = self.owner {
            if from_team != to_team
                && let Some(f) = flight.filter(|f| f.thrower == from)
            {
                self.bumped = Some((from, from_team, f.start));
            }
            match (from_team == to_team, flight) {
                (true, Some(f)) => {
                    self.credits.push((from, Stat::Passes));
                    self.credits.push((to, Stat::Catches));
                    let d = (0..3).map(|i| (at[i] as f32 - f.start[i] as f32).powi(2)).sum::<f32>().sqrt();
                    // Only a clean, direct pass is called (the host,
                    // 2026-12-10: passes off a wall were called too).
                    if !f.hit && !f.bounced && !f.deflected && d >= super::announcer::PASS_CALL_MIN_M * 1000.0 {
                        self.long_passes.push(to);
                    }
                }
                (true, None) => {}
                (false, Some(f)) => {
                    let toward = (at[2] as f32 - f.start[2] as f32) * attack_sign(from_team) > 0.0;
                    let zone = !f.hit && toward && in_save_zone(at, from_team);
                    let save = f.on_goal || zone;
                    tracing::debug!(thrower = from, taker = to, call = if save { "save" } else { "interception" }, on_goal = f.on_goal, save_zone = zone, from_m = ?f.start.map(|v| v / 1000), at_m = ?at.map(|v| v / 1000), "thrown disc taken by the other team");
                    if save {
                        self.credits.push((to, Stat::Saves));
                    } else {
                        self.credits.push((to, Stat::Interceptions));
                        self.loose_pickup(t_us, to, to_team);
                    }
                }
                (false, None) => {
                    tracing::debug!(from, taker = to, at_m = ?at.map(|v| v / 1000), "disc taken from the other team with no throw in flight: steal");
                    self.credits.push((to, Stat::Steals));
                    self.loose_pickup(t_us, to, to_team);
                }
            }
            self.handoff = Some((from, from_team, t_us));
        }
        self.owner = Some((to, to_team));
        self.shot_credited = false;
        self.hist.clear();
    }

    /// The owner possesses the disc this frame (not while it flies free).
    pub fn holding(&self) -> Option<u16> {
        if self.flight.is_some() { None } else { self.owner() }
    }

    /// A goal by the current owner, crossing at `at`, for `scoring_team`.
    /// Credits the scorer's stats and returns what the score messages carry.
    /// How far out a goal for `scoring_team` was thrown from, as the zones
    /// measure it (`zone_distance`, metres). 0 for a slam dunk; `None` for an
    /// own goal (no shot of the scoring team's).
    pub fn shot_distance(&self, _at: [i32; 3], scoring_team: u8) -> Option<f32> {
        let (scorer, team) = self.owner?;
        if self.bumper(scoring_team)
            && let Some((_, _, start)) = self.bumped
        {
            return Some(zone_distance(start, scoring_team));
        }
        if team != scoring_team {
            return None;
        }
        Some(self.flight.filter(|f| f.thrower == scorer).map_or(0.0, |f| zone_distance(f.start, scoring_team)))
    }

    pub fn goal(&mut self, t_us: u64, at: [i32; 3], scoring_team: u8, sc: &super::balance::Scoring) -> GoalInfo {
        let speed = self.velocity(0).map(len).unwrap_or(0.0);
        let pts = |d: f32| sc.points(d).unwrap_or(sc.zone_points[super::stats::zone_of(d)]);
        // A slam dunk (the disc still in a hand) has no disc speed and no
        // distance: the hand's own speed is not the disc's.
        let mut info = GoalInfo { points: pts(0.0), goal_type: GOAL_SLAM_DUNK, assister: None, scorer: None, speed: 0.0, distance: 0.0 };
        let Some((scorer, team)) = self.owner else { return info };
        if self.bumper(scoring_team)
            && let Some((thrower, _, start)) = self.bumped
        {
            // Off an opponent's head into their own goal: the thrower's
            // goal, measured from the throw's release.
            info.speed = speed;
            info.distance = len(sub(at, start)) / 1000.0;
            let zd = zone_distance(start, scoring_team);
            let long = zone_of(zd) > 0;
            info.points = pts(zd);
            info.goal_type = if long { GOAL_LONG_BUMPER_SHOT } else { GOAL_BUMPER_SHOT };
            info.scorer = Some(thrower);
            self.credits.push((thrower, Stat::ShotsOnGoal));
            self.credits.push((thrower, Stat::Goals));
            for _ in 0..info.points {
                self.credits.push((thrower, Stat::Points));
            }
            return info;
        }
        if team != scoring_team {
            info.goal_type = GOAL_SELF;
            return info; // an own goal: the team scores, nobody is credited
        }
        if let Some(f) = self.flight.filter(|f| f.thrower == scorer) {
            info.speed = speed;
            info.distance = len(sub(at, f.start)) / 1000.0;
            let zd = zone_distance(f.start, scoring_team);
            let long = zone_of(zd) > 0;
            info.points = pts(zd);
            // Native's list: slam dunk, inside, long, bounce, long bounce,
            // headbutt, long headbutt (bumper shots need the level: not told apart).
            info.goal_type = match (f.hit, f.bounced, long) {
                (true, _, false) => GOAL_HEADBUTT,
                (true, _, true) => GOAL_LONG_HEADBUTT,
                (false, true, false) => GOAL_BOUNCE_SHOT,
                (false, true, true) => GOAL_LONG_BOUNCE_SHOT,
                (false, false, false) => GOAL_INSIDE_SHOT,
                (false, false, true) => GOAL_LONG_SHOT,
            };
        }
        if !self.shot_credited {
            self.credits.push((scorer, Stat::ShotsOnGoal));
        }
        self.credits.push((scorer, Stat::Goals));
        for _ in 0..info.points {
            self.credits.push((scorer, Stat::Points));
        }
        if let Some((from, from_team, at_us)) = self.handoff
            && from_team == team
            && from != scorer
            && t_us.saturating_sub(at_us) <= ASSIST_WINDOW_US
        {
            self.credits.push((from, Stat::Assists));
            info.assister = Some(from);
        }
        info
    }
}

fn sub_f(a: [f32; 3], b: [f32; 3]) -> [f32; 3] {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: u64 = 1000;

    /// Feed a straight flight: `n` samples, 33 ms apart, `v` mm per sample.
    fn fly(t: &mut DiscTracker, t0: u64, owner: u16, team: u8, from: [i32; 3], v: [i32; 3], n: usize) -> (u64, [i32; 3]) {
        let mut p = from;
        let mut at = t0;
        for _ in 0..n {
            t.sample(at, None, owner, team, p, None, false);
            p = [p[0] + v[0], p[1] + v[1], p[2] + v[2]];
            at += 33 * MS;
        }
        (at, p)
    }

    /// Hand jitter: a held disc wobbles.
    fn hold(t: &mut DiscTracker, t0: u64, owner: u16, team: u8, at: [i32; 3], n: usize) -> u64 {
        let mut ts = t0;
        for i in 0..n {
            let w = if i % 2 == 0 { 40 } else { -25 };
            t.sample(ts, None, owner, team, [at[0] + w, at[1] - w, at[2] + (i as i32 % 3) * 15], None, false);
            ts += 33 * MS;
        }
        ts
    }

    /// A long throw from deep in the own end that crosses centre: a clear,
    /// judged at centre, not at the release.
    #[test]
    fn a_long_throw_out_of_the_own_end_is_a_clear() {
        let mut t = DiscTracker::new();
        let at = hold(&mut t, 0, 0, 0, [0, 0, -20_000], 10);
        // ~12 m/s toward the orange end: 20 m to centre in ~50 samples.
        let (at, _) = fly(&mut t, at, 0, 0, [0, 0, -19_600], [0, 0, 400], 30);
        assert!(t.clears.is_empty(), "not judged before centre");
        fly(&mut t, at, 0, 0, [0, 0, -7_600], [0, 0, 400], 30);
        assert_eq!(t.clears, vec![0]);
    }

    /// A forward pass inside the own end, caught by a teammate: no clear.
    #[test]
    fn a_pass_caught_in_the_own_end_is_no_clear() {
        let mut t = DiscTracker::new();
        let at = hold(&mut t, 0, 0, 0, [0, 0, -20_000], 10);
        let (at, p) = fly(&mut t, at, 0, 0, [0, 0, -19_600], [0, 0, 400], 15);
        let at = hold(&mut t, at, 1, 0, p, 10);
        fly(&mut t, at, 1, 0, [0, 0, p[2] + 400], [0, 300, 0], 10);
        assert!(t.clears.is_empty());
    }

    /// A disc let go of in the own end that drifts slowly over centre: no
    /// clear.
    #[test]
    fn a_disc_drifting_over_centre_is_no_clear() {
        let mut t = DiscTracker::new();
        let at = hold(&mut t, 0, 0, 0, [0, 0, -13_000], 10);
        // 3 m/s.
        fly(&mut t, at, 0, 0, [0, 0, -12_900], [0, 0, 100], 140);
        assert!(t.clears.is_empty());
    }

    /// The team-record hashes are a length-keyed symbol hash of these
    /// names: same-length names share the top 12 bits (Points/Steals/Blocks/
    /// Passes, Saves/Stuns/Goals, Assists/Catches). That pins the order.
    #[test]
    fn team_hashes_follow_stat_names() {
        let ts = crate::engine::msg::TEAM_STATS;
        for i in 0..12 {
            for j in 0..12 {
                let same_len = STAT_NAMES[i].len() == STAT_NAMES[j].len();
                assert_eq!(ts[i] >> 52 == ts[j] >> 52, same_len, "{} vs {}", STAT_NAMES[i], STAT_NAMES[j]);
            }
        }
    }

    /// A straight 13 m/s throw whose packets reach the server 10..12.5 ms
    /// apart (network jitter) but are stamped 11 ms apart on the client's
    /// clock: still a flight, timed by the client clock.
    #[test]
    fn jittered_arrivals_still_a_flight() {
        let mut t = DiscTracker::new();
        let at = hold(&mut t, 0, 0, 0, [0, 0, 24_000], 10);
        let (mut ts, mut cs) = (at, 5_000_000u32);
        let mut p = [0, 0, 24_000];
        for i in 0..90 {
            t.sample(ts, Some(cs), 0, 0, p, None, false);
            p = [p[0], p[1], p[2] + 143];
            ts += if i % 2 == 0 { 10_000 } else { 12_500 };
            cs = cs.wrapping_add(11_000);
        }
        let g = t.goal(ts, [0, 0, 36_000], 0, &super::super::balance::Scoring::default());
        assert_eq!(g.points, 3, "{g:?}");
        assert!((g.distance - 12.0).abs() < 0.5, "{}", g.distance);
    }

    #[test]
    fn json_is_running_totals() {
        let mut s = Stats::default();
        s.add(Stat::Points, 2);
        s.add(Stat::Stuns, 1);
        s.add(Stat::PossessionTime, 30);
        assert_eq!(
            s.to_json(20),
            r#"{"Points":{"op":"add","val":2},"Stuns":{"op":"add","val":1},"PossessionTime":{"op":"add","val":1.500000}}"#
        );
        assert_eq!(Stats::default().to_json(20), "{}");
    }

    #[test]
    fn native_three_pointer_scores_three() {
        // The recorded native 3-pointer: released near (418,3652,27732) at
        // ~2.4 m/s, scored at (-378,672,36000), reported 8.855 m.
        let mut t = DiscTracker::new();
        let ts = hold(&mut t, 0, 0, 0, [400, 3650, 27700], 10);
        let (ts, _) = fly(&mut t, ts, 0, 0, [418, 3652, 27732], [-10, -30, 80], 60);
        let g = t.goal(ts, [-378, 672, 36_000], 0, &super::super::balance::Scoring::default());
        assert_eq!((g.points, g.goal_type), (3, GOAL_LONG_SHOT));
        assert!((g.distance - 8.8).abs() < 0.3, "{}", g.distance);
        let pts = t.credits.iter().filter(|c| c.1 == Stat::Points).count();
        assert_eq!(pts, 3);
        assert_eq!(t.credits.iter().filter(|c| c.1 == Stat::ShotsOnGoal).count(), 1);
    }

    /// Zones: under 8 m, 8 m to 55 m, 55 m and beyond.
    #[test]
    fn zones_by_distance() {
        assert_eq!(zone_of(0.5), 0);
        assert_eq!(zone_of(7.99), 0);
        assert_eq!(zone_of(8.0), 1);
        assert_eq!(zone_of(54.9), 1);
        assert_eq!(zone_of(55.0), 2);
        assert_eq!(zone_of(70.0), 2);
    }

    /// A 60 m throw scores zone 2's points (stock 3) as a long shot.
    #[test]
    fn a_sixty_metre_goal_is_zone_two() {
        let mut t = DiscTracker::new();
        let ts = hold(&mut t, 0, 1, 0, [0, 0, -24_000], 10);
        let (ts, _) = fly(&mut t, ts, 1, 0, [0, 0, -24_000], [0, 0, 1_000], 60);
        let g = t.goal(ts, [0, 0, 36_000], 0, &super::super::balance::Scoring::default());
        assert!(g.distance >= 55.0, "{g:?}");
        assert_eq!((g.points, g.goal_type), (crate::engine::msg::arena_public().zone_points[2], GOAL_LONG_SHOT), "{g:?}");
    }

    /// The arena's own sphere (8 m around a point 0.67 m behind the goal):
    /// released 7.5 m out from the goal's mouth is 8.2 m from it, a 3; one
    /// released 7.5 m out but well off to the side of the orange goal too;
    /// 7 m straight out from the mouth is 7.7 m from it, a 2 (ours had 7
    /// m from the mouth as the line).
    #[test]
    fn zones_are_the_arena_s_spheres() {
        assert!((zone_distance([0, 0, 36_000 - 7_500], 0) - 8.208).abs() < 0.01);
        assert_eq!(zone_of(zone_distance([0, 0, 36_000 - 7_500], 0)), 1);
        assert_eq!(zone_of(zone_distance([0, 0, 36_000 - 7_000], 0)), 0);
        assert_eq!(zone_of(zone_distance([0, 44, -36_000 + 7_000], 1)), 0, "orange's goal at -z");
        assert_eq!(zone_of(zone_distance([0, 0, 36_000 - 7_000], 1)), 2, "orange's zone is around the other goal");
    }

    #[test]
    fn carried_in_is_two_points() {
        let mut t = DiscTracker::new();
        hold(&mut t, 0, 0, 0, [0, 0, 35_500], 20);
        let g = t.goal(1_000 * MS, [0, 0, 36_000], 0, &super::super::balance::Scoring::default());
        assert_eq!((g.points, g.goal_type), (2, GOAL_SLAM_DUNK));
    }

    #[test]
    fn pass_catch_and_assist() {
        let mut t = DiscTracker::new();
        let ts = hold(&mut t, 0, 1, 0, [0, 0, 10_000], 10);
        let (ts, p) = fly(&mut t, ts, 1, 0, [0, 0, 10_000], [0, 100, 0], 10);
        let ts = hold(&mut t, ts, 2, 0, p, 10);
        t.goal(ts, [0, 0, 36_000], 0, &super::super::balance::Scoring::default());
        assert!(t.credits.contains(&(1, Stat::Passes)));
        assert!(t.credits.contains(&(2, Stat::Catches)));
        assert!(t.credits.contains(&(1, Stat::Assists)));
    }

    /// Only a pass that travels `PASS_CALL_MIN_M` is one for the announcer.
    #[test]
    fn long_passes_are_marked_for_the_announcer() {
        let mut t = DiscTracker::new();
        let ts = hold(&mut t, 0, 1, 0, [0, 0, 10_000], 10);
        let (ts, p) = fly(&mut t, ts, 1, 0, [0, 0, 10_000], [0, 100, 0], 10);
        let ts = hold(&mut t, ts, 2, 0, p, 10);
        assert!(t.long_passes.is_empty(), "a 1 m pass is no call");
        let (ts, p) = fly(&mut t, ts, 2, 0, p, [1_500, 0, 0], 10);
        let ts = hold(&mut t, ts, 3, 0, p, 10);
        assert!(t.long_passes.is_empty(), "a 15 m pass is no call");
        let (ts, p) = fly(&mut t, ts, 3, 0, p, [2_500, 0, 0], 10);
        let ts = hold(&mut t, ts, 4, 0, p, 10);
        assert_eq!(t.long_passes, vec![4]);
        // 21 m, but it turned on the way (off a wall): no call.
        t.long_passes.clear();
        let (ts, p) = fly(&mut t, ts, 4, 0, p, [2_500, 0, 0], 6);
        let (ts, p) = fly(&mut t, ts, 4, 0, p, [0, 0, 2_500], 6);
        hold(&mut t, ts, 5, 0, p, 10);
        assert!(t.long_passes.is_empty(), "a pass that turned is no clean pass");
    }

    /// The shooter's client shows the disc turning off the goalie's hand
    /// before the goalie's own samples take over: still a save.
    #[test]
    fn a_save_whose_last_samples_turn_away_is_still_a_save() {
        let mut t = DiscTracker::new();
        let ts = hold(&mut t, 0, 1, 0, [0, 0, 20_000], 10);
        let (ts, p) = fly(&mut t, ts, 1, 0, [0, 0, 20_000], [0, 0, 400], 10);
        assert!(t.credits.contains(&(1, Stat::ShotsOnGoal)));
        let (ts, p) = fly(&mut t, ts, 1, 0, p, [300, 100, -200], 3);
        hold(&mut t, ts, 5, 1, p, 5);
        assert!(t.credits.contains(&(5, Stat::Saves)), "{:?}", t.credits);
        assert!(!t.credits.contains(&(5, Stat::Interceptions)));
    }

    /// A shot that, on the shooter's client, ends a little off the goal
    /// circle, taken by the goalie in front of the goal: a save.
    #[test]
    fn a_shot_taken_in_front_of_the_goal_is_a_save() {
        let mut t = DiscTracker::new();
        let ts = hold(&mut t, 0, 1, 0, [0, 0, 20_000], 10);
        // Aimed 2.5 m off the goal's axis: never inside the goal circle.
        let (ts, p) = fly(&mut t, ts, 1, 0, [0, 0, 20_000], [80, 0, 400], 30);
        assert!(!t.credits.contains(&(1, Stat::ShotsOnGoal)));
        hold(&mut t, ts, 5, 1, p, 5);
        assert!(t.credits.contains(&(5, Stat::Saves)), "{:?}", t.credits);
    }

    /// A throw that never heads at the goal, taken by the other team, is
    /// an interception.
    #[test]
    fn a_pass_picked_off_is_an_interception() {
        let mut t = DiscTracker::new();
        let ts = hold(&mut t, 0, 1, 0, [0, 0, 0], 10);
        let (ts, p) = fly(&mut t, ts, 1, 0, [0, 0, 0], [400, 0, 0], 10);
        hold(&mut t, ts, 5, 1, p, 5);
        assert!(t.credits.contains(&(5, Stat::Interceptions)), "{:?}", t.credits);
        assert!(!t.credits.contains(&(5, Stat::Saves)));
    }

    #[test]
    fn defender_touching_a_shot_is_a_save() {
        let mut t = DiscTracker::new();
        let ts = hold(&mut t, 0, 1, 0, [0, 0, 20_000], 10);
        let (ts, p) = fly(&mut t, ts, 1, 0, [0, 0, 20_000], [0, 0, 150], 10);
        assert!(t.credits.contains(&(1, Stat::ShotsOnGoal)));
        hold(&mut t, ts, 5, 1, p, 5);
        assert!(t.credits.contains(&(5, Stat::Saves)));
    }

    #[test]
    fn steal_and_interception() {
        let mut t = DiscTracker::new();
        let ts = hold(&mut t, 0, 1, 0, [0, 0, 0], 10);
        let ts = hold(&mut t, ts, 5, 1, [0, 0, 0], 10);
        assert!(t.credits.contains(&(5, Stat::Steals)));
        // A pass sideways (not on goal) taken by the other team.
        let (ts, p) = fly(&mut t, ts, 5, 1, [0, 0, 0], [120, 0, 0], 10);
        hold(&mut t, ts, 2, 0, p, 5);
        assert!(t.credits.contains(&(2, Stat::Interceptions)));
    }

    #[test]
    fn possession_only_while_held() {
        let mut t = DiscTracker::new();
        let ts = hold(&mut t, 0, 1, 0, [0, 0, 0], 10);
        assert_eq!(t.holding(), Some(1));
        fly(&mut t, ts, 1, 0, [0, 0, 0], [0, 100, 0], 10);
        assert_eq!(t.holding(), None);
    }

    #[test]
    fn own_goal_credits_nobody() {
        let mut t = DiscTracker::new();
        hold(&mut t, 0, 5, 1, [0, 0, 35_000], 10);
        t.goal(1_000 * MS, [0, 0, 36_000], 0, &super::super::balance::Scoring::default());
        assert!(t.credits.is_empty());
    }
}

#[cfg(test)]
mod held_tests {
    use super::*;

    #[test]
    fn a_headbutted_throw_is_a_headbutt_goal_measured_from_the_release() {
        // Native 2026-11-11: thrown (state 0), headbutted on (state 4), in
        // from 8.86 m: type 7, 3 points.
        let mut t = DiscTracker::new();
        t.sample(0, None, 0, 0, [0, 0, 27_000], Some(true), false);
        for i in 1..20u64 {
            t.sample(i * 16_000, None, 0, 0, [0, 0, 27_000 + i as i32 * 40], Some(false), false);
        }
        for i in 20..60u64 {
            t.sample(i * 16_000, None, 0, 0, [0, 0, 27_800 + (i as i32 - 20) * 60], Some(false), true);
        }
        let g = t.goal(1_000_000, [0, 0, 36_000], 0, &super::super::balance::Scoring::default());
        assert_eq!((g.points, g.goal_type), (3, GOAL_LONG_HEADBUTT), "{g:?}");
        assert!((g.distance - 9.0).abs() < 0.1, "{g:?}");
    }

    #[test]
    fn headbutted_into_their_own_goal_is_the_throwers_bumper_shot() {
        // Blue (slot 1) throws at orange (slot 5), who headbutts it into
        // orange's goal (where blue scores, +depth).
        let mut t = DiscTracker::new();
        t.sample(0, None, 1, 0, [0, 0, 32_000], Some(true), false);
        for i in 1..20u64 {
            t.sample(i * 16_000, None, 1, 0, [0, 0, 32_000 + i as i32 * 60], Some(false), false);
        }
        assert!(!t.bumper(0));
        for i in 20..40u64 {
            t.sample(i * 16_000, None, 5, 1, [0, 0, 33_200 + (i as i32 - 20) * 100], Some(false), true);
        }
        assert!(t.bumper(0) && !t.bumper(1));
        let g = t.goal(700_000, [0, 0, 36_000], 0, &super::super::balance::Scoring::default());
        assert_eq!((g.points, g.goal_type, g.scorer), (2, GOAL_BUMPER_SHOT, Some(1)), "{g:?}");
        assert!((g.distance - 4.0).abs() < 0.1 && g.speed > 5.0, "{g:?}");
        assert!(t.credits.contains(&(1, Stat::Goals)) && !t.credits.contains(&(5, Stat::Goals)));

        // Caught first, then carried in: an own goal, nobody's bumper.
        let mut t = DiscTracker::new();
        t.sample(0, None, 1, 0, [0, 0, 32_000], Some(true), false);
        for i in 1..20u64 {
            t.sample(i * 16_000, None, 1, 0, [0, 0, 32_000 + i as i32 * 60], Some(false), false);
        }
        t.sample(400_000, None, 5, 1, [0, 0, 33_200], Some(true), false);
        t.sample(416_000, None, 5, 1, [0, 0, 33_300], Some(true), false);
        assert!(!t.bumper(0));
        assert_eq!(t.goal(700_000, [0, 0, 36_000], 0, &super::super::balance::Scoring::default()).goal_type, GOAL_SELF);
    }

    #[test]
    fn a_flicked_release_is_an_inside_shot_not_a_bounce() {
        let mut t = DiscTracker::new();
        // The hand sweeps sideways at 4 m/s, then the disc leaves it straight
        // at the goal: a 90 degree turn across the release.
        for i in 0..6u64 {
            t.sample(i * 8_000, None, 0, 0, [i as i32 * 32, 0, 33_000], Some(true), false);
        }
        for i in 1..30u64 {
            t.sample((5 + i) * 8_000, None, 0, 0, [160, 0, 33_000 + i as i32 * 80], Some(false), false);
        }
        let g = t.goal(400_000, [160, 0, 36_000], 0, &super::super::balance::Scoring::default());
        assert_eq!((g.points, g.goal_type), (2, GOAL_INSIDE_SHOT), "{g:?}");
    }

    /// A disc nobody had held for 2 s, taken by the other team, is a loose
    /// pickup (the announcer's possession call); one taken from a hand isn't.
    #[test]
    fn loose_pickups_are_told_from_steals() {
        let mut t = DiscTracker::new();
        for i in 0..4 {
            t.sample(i * 16_000, None, 2, 0, [0, 0, i as i32 * 10], Some(true), false);
        }
        t.sample(1_000_000, None, 5, 1, [0, 0, 40], Some(true), false);
        assert!(t.pickups.is_empty(), "taken from a hand");
        assert!(t.credits.contains(&(5, Stat::Steals)));
        // Dropped and left lying: still the owner's, out of every hand.
        t.sample(1_016_000, None, 5, 1, [0, 0, 41], Some(false), false);
        t.sample(2_000_000, None, 5, 1, [0, 0, 42], Some(false), false);
        t.sample(3_500_000, None, 5, 1, [0, 0, 43], Some(false), false);
        t.sample(3_600_000, None, 2, 0, [0, 0, 44], Some(true), false);
        assert_eq!(t.pickups, vec![(2, 0)]);
    }

    /// Throws are timed after the release's own step; headbutts aren't.
    #[test]
    fn throws_are_timed() {
        let throw = |mm_per_step: i32, flick: i32, hit: bool| {
            let mut t = DiscTracker::new();
            for i in 0..5 {
                t.sample(i * 16_000, None, 2, 0, [0, 0, i as i32 * 50], Some(true), false);
            }
            // The release step: the hand's flick.
            let mut z = 4 * 50 + flick;
            t.sample(5 * 16_000, None, 2, 0, [0, 0, z], Some(false), hit);
            for i in 6..12 {
                z += mm_per_step;
                t.sample(i * 16_000, None, 2, 0, [0, 0, z], Some(false), hit);
            }
            t.throw_speeds
        };
        // 15 m/s (240 mm a 16 ms step), with a 30 m/s flick at the release.
        let v = throw(240, 480, false);
        assert_eq!(v.len(), 1);
        assert!((v[0].1 - 15.0).abs() < 0.01, "{v:?}");
        assert_eq!(v[0].0, 2);
        // 25 m/s: over the game's most.
        assert!(throw(400, 400, false)[0].1 > crate::engine::checks::MAX_THROW_SPEED);
        // A headbutt isn't a throw.
        assert!(throw(400, 400, true).is_empty());
    }

    #[test]
    fn a_throw_off_a_wall_is_a_bounce_shot() {
        // The arena's side wall at z 25 is at x 16.02.
        let throw = |x0: i32| {
            let mut t = DiscTracker::new();
            t.sample(0, None, 0, 0, [x0, 0, 25_000], Some(true), false);
            // Out to the side at 5 m/s, then back in.
            for i in 1..20u64 {
                t.sample(i * 16_000, None, 0, 0, [x0 + i as i32 * 80, 0, 25_000 + i as i32 * 20], Some(false), false);
            }
            for i in 20..40u64 {
                t.sample(i * 16_000, None, 0, 0, [x0 + 1_520 - (i as i32 - 19) * 80, 0, 25_380 + (i as i32 - 19) * 20], Some(false), false);
            }
            t.goal(700_000, [0, 0, 36_000], 0, &super::super::balance::Scoring::default())
        };
        // Turned 10 cm from the wall: off it.
        let g = throw(14_400);
        assert!(matches!(g.goal_type, GOAL_BOUNCE_SHOT | GOAL_LONG_BOUNCE_SHOT), "{g:?}");
        assert!(g.speed > 4.0, "{g:?}");
        // The same turn in open air, 10 m from any wall, is no bounce.
        let g = throw(3_000);
        assert!(!matches!(g.goal_type, GOAL_BOUNCE_SHOT | GOAL_LONG_BOUNCE_SHOT), "{g:?}");
    }

    /// Dunker counts slam dunks (2 points) and 1-point goals; other goals not.
    #[test]
    fn dunker_counts_slam_dunks() {
        let mut x = ArenaExtra::default();
        x.goal(2, GOAL_SLAM_DUNK, 1);
        x.goal(2, GOAL_INSIDE_SHOT, 2);
        x.goal(1, GOAL_INSIDE_SHOT, 3);
        x.goal(3, GOAL_LONG_SHOT, 4);
        assert_eq!((x.dunks, x.three_point_goals, x.hat_tricks), (2, 1, 1));
    }

    #[test]
    fn carried_in_fast_is_a_slam_dunk() {
        let mut t = DiscTracker::new();
        // Carried at 8 m/s straight at the goal: still held.
        for i in 0..40u64 {
            t.sample(i * 16_000, None, 0, 0, [0, 0, 20_000 + i as i32 * 128], Some(true), false);
        }
        let g = t.goal(700_000, [0, 0, 36_000], 0, &super::super::balance::Scoring::default());
        assert_eq!((g.points, g.goal_type), (2, GOAL_SLAM_DUNK));
        // However fast the hand: no disc speed, no distance.
        assert_eq!((g.speed, g.distance), (0.0, 0.0));
    }

    #[test]
    fn released_long_throw_is_a_long_shot() {
        let mut t = DiscTracker::new();
        t.sample(0, None, 0, 0, [0, 0, 20_000], Some(true), false);
        for i in 1..40u64 {
            t.sample(i * 16_000, None, 0, 0, [0, 0, 20_000 + i as i32 * 200], Some(false), false);
        }
        let g = t.goal(700_000, [0, 0, 36_000], 0, &super::super::balance::Scoring::default());
        assert_eq!((g.points, g.goal_type), (3, GOAL_LONG_SHOT));
    }
}

// ── Combat ────────────────────────────────────────────────────────────────

/// A combat player's match totals, as native's combat server keeps them
/// (server recordings, 2026-11-16): `SR15NetReliableStatUpdate` every 3 s
/// with the running totals, `{}` for a player with none.
#[derive(Clone, Copy, Default, PartialEq, Debug)]
pub struct CombatStats {
    /// For the awards only (not sent): eliminations since the last death and
    /// the best run, eliminations by a head hit, with nobody's help, stun
    /// field stuns, capture-point captures (on the point when the team took
    /// it) and defends (eliminating someone on the team's own point).
    pub streak: u32,
    pub best_streak: u32,
    pub headshot_kills: u32,
    pub solo_kills: u32,
    pub stuns: u32,
    pub hill_captures: u32,
    pub hill_defends: u32,
    /// Health their REPAIR MATRIX gave back (to them and teammates).
    pub healing: f32,
    pub objective_damage: f32,
    pub eliminations: u32,
    pub objective_eliminations: u32,
    pub objective_time: f32,
    pub kills: u32,
    pub assists: u32,
    pub deaths: u32,
    pub damage: f32,
    pub damage_taken: f32,
    /// Seconds of play on a team (not sent: it decides the XP).
    pub played: f32,
}

/// The team update's eight records, in native's order.
pub const COMBAT_TEAM_STATS: [&str; 8] = [
    "CombatEliminations",
    "CombatObjectiveEliminations",
    "CombatObjectiveTime",
    "CombatObjectiveDamage",
    "CombatKills",
    "CombatAssists",
    "CombatDeaths",
    "CombatDamage",
];

/// A stat value as native's team record writes it: `m * 2^e`. Counts are
/// whole (`e` 0); times and damage are reals, on a 1/64 grid, a whole one
/// with its factors of two moved into `e` (native: 110 damage = 55 * 2^1).
pub fn mantissa_exp(v: f32, real: bool) -> (i32, i32) {
    if !real || v == 0.0 {
        return (v as i32, 0);
    }
    if v.fract() == 0.0 {
        let (mut m, mut e) = (v as i64, 0);
        while m != 0 && m % 2 == 0 {
            m /= 2;
            e += 1;
        }
        return (m as i32, e);
    }
    ((v * 64.0).round() as i32, -6)
}

impl CombatStats {
    /// (name, value, real) in the order native writes a player's JSON.
    fn fields(&self) -> [(&'static str, f32, bool); 9] {
        [
            ("CombatObjectiveDamage", self.objective_damage, true),
            ("CombatEliminations", self.eliminations as f32, false),
            ("CombatObjectiveEliminations", self.objective_eliminations as f32, false),
            ("CombatObjectiveTime", self.objective_time, true),
            ("CombatKills", self.kills as f32, false),
            ("CombatAssists", self.assists as f32, false),
            ("CombatDeaths", self.deaths as f32, false),
            ("CombatDamage", self.damage, true),
            ("CombatDamageTaken", self.damage_taken, true),
        ]
    }

    /// One team record's value: by its name in `COMBAT_TEAM_STATS`.
    pub fn get(&self, name: &str) -> (f32, bool) {
        self.fields().iter().find(|f| f.0 == name).map_or((0.0, false), |f| (f.1, f.2))
    }

    /// The `SR15NetReliableStatUpdate` JSON: every non-zero total (native
    /// leaves out what a player has none of; damage taken is profile-only).
    pub fn to_json(&self) -> String {
        let mut out = Vec::new();
        for (name, v, real) in self.fields() {
            if v == 0.0 || name == "CombatDamageTaken" {
                continue;
            }
            let val = if real { format!("{v}") } else { format!("{}", v as u32) };
            out.push(format!("\"{name}\":{{\"op\":\"add\",\"val\":{val}}}"));
        }
        format!("{{{}}}", out.join(","))
    }

    /// An award's stat (`awards::COMBAT`).
    /// `CombatDamageAbsorbed` is what native's screen calls DAMAGE TAKEN.
    pub fn award_value(&self, stat: &str) -> f32 {
        match stat {
            "CombatEliminations" => self.eliminations as f32,
            "CombatObjectiveEliminations" => self.objective_eliminations as f32,
            "CombatObjectiveTime" => self.objective_time,
            "CombatObjectiveDamage" => self.objective_damage,
            "CombatBestEliminationStreak" => self.best_streak as f32,
            "CombatKills" => self.kills as f32,
            "CombatAssists" => self.assists as f32,
            "CombatDamage" => self.damage,
            "CombatHeadshotKills" => self.headshot_kills as f32,
            "CombatDamageAbsorbed" => self.damage_taken,
            "CombatHealing" => self.healing,
            "CombatStuns" => self.stuns as f32,
            "CombatSoloKills" => self.solo_kills as f32,
            "CombatHillCaptures" => self.hill_captures as f32,
            "CombatHillDefends" => self.hill_defends as f32,
            _ => 0.0,
        }
    }

}

/// XP for a match (native, all four recorded maps): 1200 for a win, 1000 for
/// a loss, for a player there for most of it (late joiners got only their
/// tier reward); +100 for the MVP; + the tier reward's XP.
pub fn combat_xp(won: bool, stayed: bool, mvp: bool, tier_xp: u64) -> u64 {
    let base = match (stayed, won) {
        (false, _) => 0,
        (true, true) => 1200,
        (true, false) => 1000,
    };
    base + if mvp { 100 } else { 0 } + tier_xp
}

#[cfg(test)]
mod combat_tests {
    use super::*;

    /// Native's team records (Dyson, 181.73 s): 110 damage = 55e1, 8.97 s = 574e-6.
    #[test]
    fn team_values_encode_like_native() {
        assert_eq!(mantissa_exp(110.0, true), (55, 1));
        assert_eq!(mantissa_exp(65.0, true), (65, 0));
        assert_eq!(mantissa_exp(313.80167, true), (20083, -6));
        assert_eq!(mantissa_exp(7.0, false), (7, 0));
        assert_eq!(mantissa_exp(0.0, true), (0, 0));
    }

    /// Native Dyson's XP: the MVP winner with a gold 1450, the loser with a gold 1150.
    #[test]
    fn xp_matches_native() {
        assert_eq!(combat_xp(true, true, true, 150), 1450);
        assert_eq!(combat_xp(false, true, false, 150), 1150);
        assert_eq!(combat_xp(true, true, false, 0), 1200);
        assert_eq!(combat_xp(false, false, false, 150), 150);
    }

    /// The team records' symbols, as native's wire bytes.
    #[test]
    fn team_stat_symbols_are_natives() {
        let wire = |n: &str| crate::sns::symbol(n).to_le_bytes();
        assert_eq!(wire("CombatKills"), [0x4b, 0x69, 0xe9, 0xaa, 0x02, 0x71, 0x50, 0x11]);
        assert_eq!(wire("CombatObjectiveTime"), [0x99, 0x59, 0x4a, 0xf1, 0x72, 0xc4, 0xd2, 0xf8]);
        assert_eq!(wire("CombatEliminations"), [0x6f, 0x8d, 0xd3, 0x65, 0x48, 0x09, 0x82, 0x26]);
    }

    #[test]
    fn json_leaves_out_zeros() {
        let s = CombatStats { kills: 2, eliminations: 2, damage: 35.5, ..Default::default() };
        assert_eq!(s.to_json(), r#"{"CombatEliminations":{"op":"add","val":2},"CombatKills":{"op":"add","val":2},"CombatDamage":{"op":"add","val":35.5}}"#);
        assert_eq!(CombatStats::default().to_json(), "{}");
    }
}

#[cfg(test)]
mod speedster_tests {
    use super::*;

    #[test]
    fn speedster_needs_40_held_for_two_states_and_no_push() {
        let mut x = ArenaExtra::default();
        x.speed(45.0); // one state alone: no
        assert_eq!(x.top_speed, 0.0);
        x.speed(30.0);
        assert_eq!(x.top_speed, 0.0);
        x.speed(39.0);
        x.speed(39.5); // held, but under 40
        assert_eq!(x.top_speed, 0.0);
        x.speed(42.0);
        x.speed(44.0); // held at 42
        assert_eq!(x.top_speed, 42.0);
        x.pushed(); // pushed: the next state starts over
        x.speed(48.0);
        assert_eq!(x.top_speed, 42.0);
    }
}
