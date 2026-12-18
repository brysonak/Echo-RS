//! The server's own disc physics, for a disc nobody owns that is still
//! moving (its holder left or went silent). Native's server simulates such a
//! disc itself; this one used to hold it still where it was last seen, and a
//! disc held still against a wall shook in every client's view.
//!
//! Fitted to native (NetRecorder `netrec-20261120_004239_19372`, 22k disc
//! states with their velocity, 80 wall bounces checked against the level's
//! collision):
//! - In the air the disc keeps its velocity: no drag, no gravity (the
//!   velocity field stays the same over whole flights, and the positions
//!   move at that speed).
//! - Off a surface it keeps half its speed into the surface (restitution
//!   0.5 in all 80), and loses speed along it as friction would: about 0.24
//!   of the normal impulse, never below half of it.
//! - The disc touches a surface about 0.1 m from its centre.

use super::walls::Walls;

pub const RESTITUTION: f32 = 0.5;
pub const FRICTION: f32 = 0.24;
/// Friction never takes more than this share of the speed along the wall.
pub const MIN_TANGENT_KEEP: f32 = 0.5;
pub const RADIUS: f32 = 0.1;
/// Slower than this (m/s) off a surface, the disc stops there.
pub const REST_SPEED: f32 = 0.2;
/// Slower than this (m/s) it is not moving at all: half the wire's velocity
/// step (1/32 m/s). In the air a disc keeps any speed above it, however
/// slow, as native's does: one a leaving player let go of drifts on from
/// their hand instead of hanging frozen where it was.
pub const STILL: f32 = 1.0 / 64.0;
/// The longest step taken at once (s): a late frame doesn't throw the disc
/// further than the walls are checked.
pub const MAX_STEP: f32 = 0.1;

fn dot(a: [f32; 3], b: [f32; 3]) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn len(a: [f32; 3]) -> f32 {
    dot(a, a).sqrt()
}

/// The velocity after a bounce off a surface with unit normal `n` (facing
/// the disc).
pub fn bounce(v: [f32; 3], n: [f32; 3]) -> [f32; 3] {
    let vn = dot(v, n);
    if vn >= 0.0 {
        return v;
    }
    let normal = [vn * n[0], vn * n[1], vn * n[2]];
    let tangent = [v[0] - normal[0], v[1] - normal[1], v[2] - normal[2]];
    let t = len(tangent);
    let keep = if t > 1e-6 { (1.0 - FRICTION * (1.0 + RESTITUTION) * -vn / t).max(MIN_TANGENT_KEEP) } else { 1.0 };
    std::array::from_fn(|k| tangent[k] * keep - RESTITUTION * normal[k])
}

/// Move the disc on by `dt` seconds: straight lines, bouncing off `walls`.
pub fn step(walls: Option<&Walls>, mut p: [f32; 3], mut v: [f32; 3], dt: f32) -> ([f32; 3], [f32; 3]) {
    let mut left = dt.clamp(0.0, MAX_STEP);
    // A corner can turn it a few times in one step.
    for _ in 0..4 {
        let speed = len(v);
        if speed < STILL {
            return (p, [0.0; 3]);
        }
        if left <= 0.0 {
            break;
        }
        let travel = speed * left;
        let dir = v.map(|x| x / speed);
        // Look one radius further than the disc's centre goes.
        let reach = dir.map(|x| x * (travel + RADIUS));
        match walls.and_then(|w| w.first_hit(p, reach)) {
            Some((t, n)) => {
                let to_contact = (t * (travel + RADIUS) - RADIUS).max(0.0);
                p = std::array::from_fn(|k| p[k] + dir[k] * to_contact);
                left -= to_contact / speed;
                v = bounce(v, n);
                // Slow off a surface: at rest against it (no shaking there).
                if len(v) < REST_SPEED {
                    return (p, [0.0; 3]);
                }
            }
            None => {
                p = std::array::from_fn(|k| p[k] + v[k] * left);
                left = 0.0;
            }
        }
    }
    (p, v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bounce_keeps_half_the_speed_into_the_wall_and_some_along_it() {
        // Into a floor (normal +y) at 6 m/s, along it at 8 m/s.
        let v = bounce([8.0, -6.0, 0.0], [0.0, 1.0, 0.0]);
        assert!((v[1] - 3.0).abs() < 1e-4, "half of 6 back out: {v:?}");
        // Friction: 0.24 * 1.5 * 6 = 2.16 off 8.
        assert!((v[0] - 5.84).abs() < 1e-3, "{v:?}");
        // A glancing hit loses no more than half along the wall.
        let v = bounce([1.0, -20.0, 0.0], [0.0, 1.0, 0.0]);
        assert!((v[0] - 0.5).abs() < 1e-4 && (v[1] - 10.0).abs() < 1e-4, "{v:?}");
        // Moving away from the surface: untouched.
        assert_eq!(bounce([1.0, 2.0, 0.0], [0.0, 1.0, 0.0]), [1.0, 2.0, 0.0]);
    }

    #[test]
    fn in_the_air_it_keeps_its_speed_however_slow() {
        let (p, v) = step(None, [0.0; 3], [3.0, 0.0, -4.0], 0.05);
        assert_eq!(v, [3.0, 0.0, -4.0]);
        assert!((p[0] - 0.15).abs() < 1e-6 && (p[2] + 0.2).abs() < 1e-6);
        // A slow drift (a hand letting go) goes on, as native's.
        let (p, v) = step(None, [1.0; 3], [0.1, 0.0, 0.0], 0.05);
        assert_eq!(v, [0.1, 0.0, 0.0]);
        assert!((p[0] - 1.005).abs() < 1e-6);
        assert_eq!(step(None, [1.0; 3], [0.01, 0.0, 0.0], 0.05), ([1.0; 3], [0.0; 3]), "below the wire's step: still");
    }

    #[test]
    fn slow_off_a_wall_it_comes_to_rest() {
        let w = super::super::walls::solid(super::super::msg::LEVEL_ARENA).expect("arena walls");
        // Drifting at 0.3 m/s at a wall: it reaches it and rests there.
        let (mut p, mut v) = ([0.0, 0.0, 0.0], [0.3, 0.0, 0.0]);
        for _ in 0..(200 * 90) {
            (p, v) = step(Some(w), p, v, 1.0 / 90.0);
            if v == [0.0; 3] {
                break;
            }
        }
        assert_eq!(v, [0.0; 3], "at rest by {p:?}");
        assert!(p[0] > 1.0, "it drifted to the wall first: {p:?}");
    }

    #[test]
    fn it_never_goes_through_the_arena_walls() {
        let w = super::super::walls::solid(super::super::msg::LEVEL_ARENA).expect("arena walls");
        // From the middle, fast in every direction for 20 s of 180 Hz
        // frames: it stays inside the arena, never crossing a wall.
        let dirs = [[1.0, 0.0, 0.0], [-1.0, 0.3, 0.0], [0.0, 1.0, 0.2], [0.2, -1.0, 0.0], [0.0, 0.1, 1.0], [0.3, 0.2, -1.0], [0.7, 0.7, 0.7]];
        for d in dirs {
            let l = len(d);
            let (mut p, mut v) = ([0.0, 0.0, 0.0], d.map(|x| x / l * 30.0));
            for _ in 0..(20 * 180) {
                let (np, nv) = step(Some(w), p, v, 1.0 / 180.0);
                assert!(!w.blocked(p, np, 0.0), "crossed a wall going {d:?}: {p:?} -> {np:?}");
                (p, v) = (np, nv);
            }
            assert!(p[0].abs() < 20.0 && p[1].abs() < 20.0 && p[2].abs() < 45.0, "left the arena: {p:?}");
        }
    }

    #[test]
    fn every_map_with_a_loose_object_has_walls() {
        use super::super::msg::{LEVEL_ARENA, LEVEL_SOCIAL};
        assert!(super::super::walls::solid(LEVEL_ARENA).is_some_and(|w| w.triangles() < super::super::walls::of(LEVEL_ARENA).expect("arena").triangles()), "the arena's solid set leaves out the bodies the disc flies through");
        // The lobby with both its sections: well over the main level's 171k.
        assert!(super::super::walls::solid(LEVEL_SOCIAL).expect("lobby").triangles() > 250_000);
    }
}
