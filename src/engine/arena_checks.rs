//! Arena cheat checks: what a game says its hands and the disc did, against
//! what native matches show people can do.
//!
//! Each client moves its own body, hands and (while it owns it) the disc, so
//! a modified one can say anything. The limits sit well past the most seen
//! in native public matches (recordings of 2026-11-19 and 2026-11-20, run
//! through `measure_arena` below):
//!
//! | check | most seen on native | flagged past |
//! |---|---|---|
//! | disc pulled into a hand (hand to the disc's path) | 1.51 m | `PULL_M` |
//! | arm (hand from head) at a grab | 1.11 m | `ARM_M` |
//! | stun (hand to the victim's path) | 3.3 m, once in 225 | `STUN_M` |
//! | disc in flight gaining speed, or turning with no speed lost | once each in 240,000 states | `STEERS` in one flight |
//! | time over 20 m/s in a row | 3.6 s | `FAST_FOR` |
//!
//! They only ever log: a flag is a reason to watch the replay, not proof.
//! Distances are measured to where things were over the last second, so a
//! laggy player, who acts on an old view, isn't flagged for the lag.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::time::{Duration, Instant};

use super::checks::Flag;

type V3 = [f32; 3];

pub const PULL_M: f32 = 2.5;
pub const ARM_M: f32 = 1.6;
pub const STUN_M: f32 = 4.0;
/// A flight's speed may not rise by more than this from one state to the next.
const GAIN: f32 = 0.5;
/// Nor its direction turn this far (degrees) with its speed kept.
const TURN_DEG: f32 = 2.0;
/// Such changes in one flight before it counts (a hit or a lost packet can
/// make one; steering makes one with nearly every state).
pub const STEERS: u32 = 5;
const FAST: f32 = 20.0;
const FAST_FOR: Duration = Duration::from_secs(8);
/// How far back a player may have seen the disc or their victim.
const SEEN: Duration = Duration::from_secs(1);
/// And how far on (s) their own game may have flown the disc from there.
const AHEAD_S: f32 = 0.3;
/// A disc path older than this says nothing about where it is now.
const FRESH: Duration = Duration::from_millis(500);

/// What the disc's state word says it is doing.
pub const HELD: u8 = 2;
pub const FLYING: u8 = 0;

struct Disc {
    owner: SocketAddr,
    state: u8,
    /// The owner's own clock (us).
    stamp: u32,
    vel: V3,
}

#[derive(Default)]
pub struct ArenaChecks {
    disc: Option<Disc>,
    path: VecDeque<(Instant, V3, V3)>,
    steers: u32,
    bodies: HashMap<SocketAddr, VecDeque<(Instant, V3)>>,
    fast: HashMap<SocketAddr, (Instant, bool)>,
}

fn sub(a: V3, b: V3) -> V3 {
    std::array::from_fn(|i| a[i] - b[i])
}

fn len(v: V3) -> f32 {
    v.iter().map(|x| x * x).sum::<f32>().sqrt()
}

/// The distance from `p` to the line from `a` to `b`.
fn to_segment(p: V3, a: V3, b: V3) -> f32 {
    let (ab, ap) = (sub(b, a), sub(p, a));
    let l2: f32 = ab.iter().map(|x| x * x).sum();
    let k = if l2 > 0.0 { ((0..3).map(|i| ab[i] * ap[i]).sum::<f32>() / l2).clamp(0.0, 1.0) } else { 0.0 };
    len(sub(p, std::array::from_fn(|i| a[i] + ab[i] * k)))
}

impl ArenaChecks {
    /// A player's body: kept for stuns, and its speed checked. `pushed`:
    /// someone else (a moderator's force) is moving them.
    pub fn body(&mut self, who: SocketAddr, pos: V3, vel: V3, pushed: bool, now: Instant) -> Option<(Flag, String)> {
        let q = self.bodies.entry(who).or_default();
        q.push_back((now, pos));
        while q.front().is_some_and(|x| now.saturating_duration_since(x.0) > SEEN) {
            q.pop_front();
        }
        if pushed || len(vel) <= FAST {
            self.fast.remove(&who);
            return None;
        }
        let (since, told) = self.fast.entry(who).or_insert((now, false));
        if !*told && now.saturating_duration_since(*since) > FAST_FOR {
            *told = true;
            return Some((Flag::KeptSpeed, format!("over {FAST:.0} m/s for {} s without slowing", FAST_FOR.as_secs())));
        }
        None
    }

    /// The server has the disc (a goal, a launch): the next grab is from its
    /// place, not from this path.
    pub fn server_disc(&mut self) {
        self.disc = None;
        self.path.clear();
        self.steers = 0;
    }

    /// A state of the disc from the player simulating it. `hands`: theirs,
    /// as (where, how far from the head).
    #[allow(clippy::too_many_arguments)]
    pub fn disc(&mut self, who: SocketAddr, state: u8, stamp: u32, pos: V3, vel: V3, hands: Option<[(V3, f32); 2]>, now: Instant) -> Option<(Flag, String)> {
        let mut flag = None;
        let same = self.disc.as_ref().filter(|d| d.owner == who);
        if same.is_some_and(|d| (stamp.wrapping_sub(d.stamp) as i32) <= 0) {
            return None; // late or a repeat
        }
        let grabbed = state == HELD && same.is_none_or(|d| d.state != HELD);
        if grabbed {
            if let Some(hands) = hands {
                // The hand the disc is in.
                let (hand, arm) = if len(sub(hands[0].0, pos)) <= len(sub(hands[1].0, pos)) { hands[0] } else { hands[1] };
                let fresh = self.path.back().is_some_and(|x| now.saturating_duration_since(x.0) <= FRESH);
                let off = self
                    .path
                    .iter()
                    .map(|(_, p, v)| to_segment(hand, *p, std::array::from_fn(|i| p[i] + v[i] * AHEAD_S)))
                    .fold(f32::MAX, f32::min);
                if fresh && off > PULL_M {
                    flag = Some((Flag::DiscPull, format!("grabbed the disc from {off:.1} m away (over {PULL_M} m)")));
                } else if arm > ARM_M {
                    flag = Some((Flag::ArmLength, format!("grabbed the disc with a hand {arm:.2} m from their head (over {ARM_M} m)")));
                }
            }
        }
        let flying_on = state == FLYING && same.is_some_and(|d| d.state == FLYING && stamp.wrapping_sub(d.stamp) < 50_000);
        if flying_on {
            let was = same.map_or(vel, |d| d.vel);
            let (v0, v1) = (len(was), len(vel));
            let turn = if v0 > 3.0 && v1 > 3.0 && (v1 - v0).abs() < 0.1 {
                let dot = (0..3).map(|i| was[i] * vel[i]).sum::<f32>() / (v0 * v1);
                dot.clamp(-1.0, 1.0).acos().to_degrees()
            } else {
                0.0
            };
            if v1 - v0 > GAIN || turn > TURN_DEG {
                self.steers += 1;
                if self.steers == STEERS {
                    flag = Some((Flag::DiscSteered, format!("the disc changed course or sped up on its own {STEERS} times in one flight")));
                }
            }
        } else if state != FLYING {
            self.steers = 0;
        }
        self.path.push_back((now, pos, vel));
        while self.path.front().is_some_and(|x| now.saturating_duration_since(x.0) > SEEN) {
            self.path.pop_front();
        }
        self.disc = Some(Disc { owner: who, state, stamp, vel });
        flag
    }

    /// A stun claimed by the player whose hands these are.
    pub fn stun(&self, victim: SocketAddr, hands: [V3; 2], now: Instant) -> Option<(Flag, String)> {
        let q = self.bodies.get(&victim)?;
        if q.back().is_none_or(|x| now.saturating_duration_since(x.0) > FRESH) {
            return None;
        }
        let off = q.iter().flat_map(|(_, p)| hands.map(|h| len(sub(h, *p)))).fold(f32::MAX, f32::min);
        (off > STUN_M).then(|| (Flag::StunReach, format!("stunned someone {off:.1} m from their hands (over {STUN_M} m)")))
    }

    pub fn forget(&mut self, who: SocketAddr) {
        self.bodies.remove(&who);
        self.fast.remove(&who);
        if self.disc.as_ref().is_some_and(|d| d.owner == who) {
            self.server_disc();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::replay::{decode_body, decode_pose};
    use std::collections::BTreeMap;

    fn unhex(s: &str) -> Vec<u8> {
        (0..s.len() / 2).filter_map(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).ok()).collect()
    }
    fn show(name: &str, v: &mut Vec<f32>) {
        v.sort_by(f32::total_cmp);
        let q = |p: f64| v.get(((v.len().max(1) - 1) as f64 * p) as usize).copied().unwrap_or(0.0);
        println!("MEAS {name:26} n={:7} p50 {:.3} p95 {:.3} p99 {:.3} p99.9 {:.3} max {:.3}", v.len(), q(0.5), q(0.95), q(0.99), q(0.999), q(1.0));
    }

    /// `REPLAY_CSV=<msgs.csv> cargo test --release measure_arena -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn measure_arena() {
        use std::io::BufRead;
        let f = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(std::env::var("REPLAY_CSV").expect("REPLAY_CSV")).expect("csv"));
        let mut bodies: HashMap<u16, (f64, [f32; 3])> = HashMap::new();
        let mut poses: HashMap<u16, (f64, [f32; 3], [f32; 3])> = HashMap::new();
        let mut speed_at: HashMap<u16, (f64, [f32; 3])> = HashMap::new();
        let (mut arms, mut grabs, mut holds, mut stuns, mut speeds, mut vels, mut gain) = (vec![], vec![], vec![], vec![], vec![], vec![], vec![]);
        let mut last_disc: Option<(u16, u8, f64, f32)> = None;
        // The disc's last second (time, place, velocity), to see how far it
        // jumped into a hand.
        let mut trail: std::collections::VecDeque<(f64, [f32; 3], [f32; 3], u16)> = Default::default();
        let (mut pulls, mut turns, mut runs, mut armgrab) = (vec![], vec![], vec![], vec![]);
        let mut prev_v: Option<[f32; 3]> = None;
        let mut fast: HashMap<u16, f64> = HashMap::new();
        let mut arm_by: BTreeMap<u16, f32> = BTreeMap::new();
        for line in f.lines().skip(1) {
            let line = line.expect("line");
            let c: Vec<&str> = line.split(',').collect();
            if c.len() < 9 {
                continue;
            }
            let t: f64 = c[1].parse().unwrap_or(0.0);
            if !matches!(c[4], "SR15NetPhysicsSimStateEvent" | "SR15NetPlayerStateMsg" | "SR15StunPlayerMsg") {
                continue;
            }
            let d = unhex(c[7]);
            let slot = |o: usize| u16::from_le_bytes([d[o], d[o + 1]]);
            match c[4] {
                "SR15StunPlayerMsg" if d.len() == 16 => {
                    let near = |a: u16, v: u16| -> Option<f32> {
                        let (b, p, vb) = (bodies.get(&a)?, poses.get(&a)?, bodies.get(&v)?);
                        let h = |o: [f32; 3]| [b.1[0] + o[0], b.1[1] + o[1], b.1[2] + o[2]];
                        Some(len(sub(h(p.1), vb.1)).min(len(sub(h(p.2), vb.1))))
                    };
                    let (a, v) = (slot(0), slot(4));
                    println!("STUN t {t:.2} {} {a}->{v} first-hits-second {:?} second-hits-first {:?}", c[0], near(a, v), near(v, a));
                    if let Some(x) = near(v, a).into_iter().chain(near(a, v)).reduce(f32::min) {
                        stuns.push(x);
                    }
                }
                "SR15NetPlayerStateMsg" => {
                    if let Some(p) = decode_pose(&d) {
                        let m = len(p.l_off).max(len(p.r_off));
                        arms.push(m);
                        let e = arm_by.entry(slot(0)).or_default();
                        *e = e.max(m);
                        poses.insert(slot(0), (t, p.l_off, p.r_off));
                    }
                }
                _ if d.len() == 64 && d[4..8] == crate::engine::gear::BODY_OBJECT => {
                    let Some(b) = decode_body(&d) else { continue };
                    vels.push(len(b.vel));
                    let s = slot(0);
                    if len(b.vel) > 20.0 {
                        fast.entry(s).or_insert(t);
                    } else if let Some(t0) = fast.remove(&s) {
                        runs.push((t - t0) as f32);
                    }
                    bodies.insert(s, (t, b.pos));
                    match speed_at.get(&s) {
                        Some((t0, p0)) if t - t0 >= 1.0 => {
                            if t - t0 < 1.3 {
                                speeds.push(len(sub(b.pos, *p0)) / (t - t0) as f32);
                            }
                            speed_at.insert(s, (t, b.pos));
                        }
                        None => {
                            speed_at.insert(s, (t, b.pos));
                        }
                        _ => {}
                    }
                }
                _ if d.len() == 64 && d[4..8] == crate::engine::msg::DISC_OBJECT_ID.to_le_bytes() => {
                    let Some(b) = decode_body(&d) else { continue };
                    let (o, st) = (slot(0), d[25] & 0xf);
                    if st == 2
                        && let (Some(bd), Some(p)) = (bodies.get(&o), poses.get(&o))
                        && t - bd.0 < 0.1
                        && t - p.0 < 0.1
                    {
                        let h = |x: [f32; 3]| [bd.1[0] + x[0], bd.1[1] + x[1], bd.1[2] + x[2]];
                        let m = len(sub(h(p.1), b.pos)).min(len(sub(h(p.2), b.pos)));
                        holds.push(m);
                        if last_disc.is_none_or(|l| l.0 != o || l.1 != 2) {
                            grabs.push(m);
                            armgrab.push(len(p.1).max(len(p.2)));
                            // Hand to the disc's path: where it was over the
                            // last 0.5 s, and on from its last state.
                            let hands = [h(p.1), h(p.2)];
                            let mut best = f32::MAX;
                            for (tt, pos, v, _) in trail.iter().filter(|x| t - x.0 <= 0.5) {
                                for k in 0..=10 {
                                    let dt = k as f32 * 0.03;
                                    let _ = tt;
                                    let q = [pos[0] + v[0] * dt, pos[1] + v[1] * dt, pos[2] + v[2] * dt];
                                    for hh in hands {
                                        best = best.min(len(sub(hh, q)));
                                    }
                                }
                            }
                            if best < f32::MAX {
                                if best > 1.0 {
                                    println!("PULL t {t:.2} slot {o} {best:.2} m last {:?}", trail.back().map(|x| (t - x.0, x.3)));
                                }
                                pulls.push(best);
                            }
                        }
                    }
                    let v = len(b.vel);
                    if let Some((lo, ls, lt, lv)) = last_disc
                        && lo == o && ls == 0 && st == 0 && t - lt < 0.1
                    {
                        gain.push(v - lv);
                        if let Some(pv) = prev_v && v > 3.0 && lv > 3.0 && (v - lv).abs() < 0.1 {
                            let dot = (pv[0] * b.vel[0] + pv[1] * b.vel[1] + pv[2] * b.vel[2]) / (v * lv);
                            turns.push(dot.clamp(-1.0, 1.0).acos().to_degrees());
                        }
                    }
                    prev_v = Some(b.vel);
                    trail.push_back((t, b.pos, b.vel, o));
                    while trail.front().is_some_and(|x| t - x.0 > 1.0) {
                        trail.pop_front();
                    }
                    last_disc = Some((o, st, t, v));
                }
                _ => {}
            }
        }
        show("hand from head (m)", &mut arms);
        println!("MEAS per slot {arm_by:.3?}");
        show("disc from hand, grab (m)", &mut grabs);
        show("disc from hand, held (m)", &mut holds);
        show("hand to body, stun (m)", &mut stuns);
        show("speed over 1 s (m/s)", &mut speeds);
        show("body velocity (m/s)", &mut vels);
        show("flight speed gain (m/s)", &mut gain);
        show("hand to disc's path, grab", &mut pulls);
        show("arm length at grab (m)", &mut armgrab);
        show("turn, speed kept (deg)", &mut turns);
        show("time over 20 m/s (s)", &mut runs);
    }

    fn a(n: u16) -> SocketAddr {
        format!("10.9.0.1:{}", 1000 + n).parse().unwrap()
    }

    /// `REPLAY_CSV=<msgs.csv> cargo test --release arena_replay -- --ignored
    /// --nocapture`: a recording's match through the live checks.
    #[test]
    #[ignore]
    fn arena_replay() {
        use std::io::BufRead;
        let f = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(std::env::var("REPLAY_CSV").expect("REPLAY_CSV")).expect("csv"));
        let mut c = ArenaChecks::default();
        let (mut body, mut pose) = (HashMap::new(), HashMap::new());
        let t0 = Instant::now();
        let (mut grabs, mut stuns, mut discs, mut flags) = (0, 0, 0, 0);
        for line in f.lines().skip(1) {
            let line = line.expect("line");
            let x: Vec<&str> = line.split(',').collect();
            if x.len() < 9 || !matches!(x[4], "SR15NetPhysicsSimStateEvent" | "SR15NetPlayerStateMsg" | "SR15StunPlayerMsg") {
                continue;
            }
            let now = t0 + Duration::from_secs_f64(x[1].parse().unwrap_or(0.0));
            let d = unhex(x[7]);
            if d.len() < 8 {
                continue;
            }
            let slot = u16::from_le_bytes([d[0], d[1]]);
            let hands = |s: u16, body: &HashMap<u16, V3>, pose: &HashMap<u16, (V3, V3)>| -> Option<[(V3, f32); 2]> {
                let (b, p) = (body.get(&s)?, pose.get(&s)?);
                Some([p.0, p.1].map(|o| (std::array::from_fn(|i| b[i] + o[i]), len(o))))
            };
            let got = if x[4] == "SR15StunPlayerMsg" {
                stuns += 1;
                hands(u16::from_le_bytes([d[4], d[5]]), &body, &pose).and_then(|h| c.stun(a(slot), h.map(|x| x.0), now))
            } else if x[4] == "SR15NetPlayerStateMsg" {
                if let Some(p) = decode_pose(&d) {
                    pose.insert(slot, (p.l_off, p.r_off));
                }
                None
            } else if d.len() != 64 {
                None
            } else if d[4..8] == crate::engine::gear::BODY_OBJECT {
                decode_body(&d).and_then(|b| {
                    body.insert(slot, b.pos);
                    c.body(a(slot), b.pos, b.vel, false, now)
                })
            } else if d[4..8] == crate::engine::msg::DISC_OBJECT_ID.to_le_bytes() {
                if slot == u16::MAX {
                    c.server_disc();
                    None
                } else {
                    discs += 1;
                    let st = d[25] & 0xf;
                    grabs += u32::from(st == HELD && c.disc.as_ref().is_none_or(|p| p.owner != a(slot) || p.state != HELD));
                    let stamp = u32::from_le_bytes([d[8], d[9], d[10], d[11]]);
                    decode_body(&d).and_then(|b| c.disc(a(slot), st, stamp, b.pos, b.vel, hands(slot, &body, &pose), now))
                }
            } else {
                None
            };
            if let Some((f, why)) = got {
                flags += 1;
                println!("LIVE t {} slot {slot} {f:?}: {why}", x[1]);
            }
        }
        println!("LIVE total: discs {discs} grabs {grabs} stuns {stuns} flags {flags}");
    }

    fn fly(c: &mut ArenaChecks, t0: Instant, n: u32, vel: impl Fn(u32) -> V3) -> u32 {
        (0..n).filter(|&i| c.disc(a(0), FLYING, 1 + i * 16_000, [i as f32 * 0.16, 0.0, 0.0], vel(i), None, t0 + Duration::from_millis(u64::from(i) * 16)).is_some()).count() as u32
    }

    #[test]
    fn a_disc_pulled_across_the_arena_is_flagged_and_a_catch_is_not() {
        let t0 = Instant::now();
        let at = t0 + Duration::from_millis(400);
        let hands = |x: f32, y: f32| Some([([x, y, 0.0], 0.8), ([x, y + 1.0, 0.0], 0.8)]);
        let grab = |x: f32, y: f32| {
            let mut c = ArenaChecks::default();
            fly(&mut c, t0, 20, |_| [10.0, 0.0, 0.0]);
            c.disc(a(1), HELD, 5, [x, y, 0.0], [0.0; 3], hands(x, y), at).map(|f| f.0)
        };
        assert_eq!(grab(4.0, 0.2), None, "on its path");
        assert_eq!(grab(1.0, 0.2), None, "where a laggy player still saw it");
        assert_eq!(grab(4.0, 6.0), Some(Flag::DiscPull));
        // Out of the server's hands there is no path to be off.
        let mut c = ArenaChecks::default();
        fly(&mut c, t0, 20, |_| [10.0, 0.0, 0.0]);
        c.server_disc();
        assert!(c.disc(a(1), HELD, 5, [0.0, 30.0, 0.0], [0.0; 3], hands(0.0, 30.0), at).is_none());
        // A hand further from the head than an arm reaches.
        let mut c = ArenaChecks::default();
        let long = Some([([0.0; 3], 1.9), ([3.0; 3], 0.5)]);
        assert_eq!(c.disc(a(1), HELD, 5, [0.0; 3], [0.0; 3], long, t0).map(|f| f.0), Some(Flag::ArmLength));
    }

    #[test]
    fn a_steered_disc_is_flagged_once_and_a_bounce_is_not() {
        let t0 = Instant::now();
        let mut c = ArenaChecks::default();
        assert_eq!(fly(&mut c, t0, 60, |i| if i < 30 { [10.0, 0.0, 0.0] } else { [-5.0, 0.0, 0.0] }), 0, "a bounce loses speed");
        let mut c = ArenaChecks::default();
        let curve = |i: u32| {
            let r = (i as f32 * 4.0).to_radians();
            [10.0 * r.cos(), 10.0 * r.sin(), 0.0]
        };
        assert_eq!(fly(&mut c, t0, 60, curve), 1, "homing: flagged once a flight");
    }

    #[test]
    fn stuns_reach_and_speed() {
        let t0 = Instant::now();
        let mut c = ArenaChecks::default();
        c.body(a(1), [0.0; 3], [0.0; 3], false, t0);
        assert!(c.stun(a(1), [[0.4, 0.0, 0.0], [9.0; 3]], t0).is_none());
        assert_eq!(c.stun(a(1), [[8.0, 0.0, 0.0], [9.0; 3]], t0).map(|f| f.0), Some(Flag::StunReach));
        let run = |secs: u64, pushed: bool| {
            let mut c = ArenaChecks::default();
            (0..secs * 10).filter(|i| c.body(a(1), [0.0; 3], [30.0, 0.0, 0.0], pushed, t0 + Duration::from_millis(i * 100)).is_some()).count()
        };
        assert_eq!((run(5, false), run(20, false), run(20, true)), (0, 1, 0));
    }
}
