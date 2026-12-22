//! The server's own physics for loose objects nobody owns: the disc, the
//! lobby's props, the Fury. Native's server simulates them as the bodies they
//! are, and every client runs the same physics between two of its states. A
//! ball that never turned, which is what this server flew before, is not
//! where the client's shape can be: after a hit the client had the object
//! part in the wall, pushed it out, and the next state put it back.
//!
//! Fitted to native (NetRecorder: 22k disc states and 212 disc bounces, 40
//! bounces of the lobby's props, against the levels' collision):
//! - In the air an object keeps its velocity and turns at its spin: no drag,
//!   no gravity. The disc keeps its spin for minutes; a prop's slows down by
//!   about 0.06 of its square a second.
//! - It touches a surface with its real shape (`data/prop_shapes.txt`), turned
//!   as it is: a disc's centre is 0.03 to 0.14 m off the wall, and the shapes
//!   fit the props' recorded distances to under 1 cm.
//! - Off a surface the centre keeps a fixed share of its speed into it, however
//!   the object was turned: 0.5 for the disc, 0.6 or 0.3 for props. The disc
//!   loses speed along it as friction would, about 0.24 of the normal impulse
//!   and never more than half; a prop loses none.
//! - A prop comes off tumbling along the surface, about 1.6 rad/s for each m/s
//!   into it and 0.5 for each along it; the disc's spin hardly changes.

use std::collections::HashMap;
use std::sync::OnceLock;

use super::walls::{Tri, Walls};

pub type V3 = [f32; 3];

pub const RESTITUTION: f32 = 0.5;
pub const FRICTION: f32 = 0.24;
/// Friction never takes more than this share of the speed along the wall.
pub const MIN_TANGENT_KEEP: f32 = 0.5;
/// Slower than this (m/s) at a surface, an object stops there.
pub const REST_SPEED: f32 = 0.2;
/// Slower than this (m/s) it is not moving at all: half the wire's velocity
/// step (1/32 m/s). In the air an object keeps any speed above it, however
/// slow, as native's does: one a leaving player let go of drifts on from
/// their hand instead of hanging frozen where it was.
pub const STILL: f32 = 1.0 / 64.0;
/// Turning slower than this (rad/s, the wire's step) it is not turning.
const STILL_SPIN: f32 = 1.0;
/// The longest step taken at once (s): a late frame doesn't throw the disc
/// further than the walls are checked.
pub const MAX_STEP: f32 = 0.1;
/// The fastest the wire's spin goes (rad/s, each axis).
const SPIN_MAX: f32 = 140.0;
const DISC: u64 = 0x3491_8b2b_464d_6b58;
/// The round props: they bounce least.
const ROUND: [u64; 2] = [0x7dbe_9f73_877f_880b, 0x4ee5_f2ee_26cc_ce8d];

pub fn dot(a: V3, b: V3) -> f32 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

pub fn len(a: V3) -> f32 {
    dot(a, a).sqrt()
}

fn add(a: V3, b: V3, k: f32) -> V3 {
    [a[0] + b[0] * k, a[1] + b[1] * k, a[2] + b[2] * k]
}

fn sub(a: V3, b: V3) -> V3 {
    add(a, b, -1.0)
}

fn cross(a: V3, b: V3) -> V3 {
    [a[1] * b[2] - a[2] * b[1], a[2] * b[0] - a[0] * b[2], a[0] * b[1] - a[1] * b[0]]
}

fn turned(q: [f32; 4], v: V3) -> V3 {
    let u = [q[0], q[1], q[2]];
    let t = cross(u, v).map(|x| x * 2.0);
    add(add(v, t, q[3]), cross(u, t), 1.0)
}

/// `q` turned by world angular velocity `w` for `dt`.
fn spun(q: [f32; 4], w: V3, dt: f32) -> [f32; 4] {
    let n = len(w);
    if n * dt < 1e-7 {
        return q;
    }
    let (s, c) = (n * dt / 2.0).sin_cos();
    let [ax, ay, az] = w.map(|x| x * s / n);
    let [bx, by, bz, bw] = q;
    let r = [c * bx + ax * bw + ay * bz - az * by, c * by - ax * bz + ay * bw + az * bx, c * bz + ax * by - ay * bx + az * bw, c * bw - ax * bx - ay * by - az * bz];
    let l = r.iter().map(|x| x * x).sum::<f32>().sqrt();
    r.map(|x| x / l)
}

/// The least an object counts as (m³): a flat one is no feather.
const MASS_MIN: f32 = 2e-5;

/// The area of the face with outward normal `n`, `h` out, of the convex hull
/// of `points`.
fn face_area(points: &[V3], n: V3, h: f32) -> f32 {
    let on: Vec<V3> = points.iter().copied().filter(|&p| dot(p, n) > h - 6e-4).collect();
    let mid = on.iter().fold([0.0; 3], |m, &p| add(m, p, 1.0 / on.len() as f32));
    let Some(u) = on.iter().map(|&p| sub(p, mid)).find(|&d| len(d) > 1e-6) else { return 0.0 };
    let v = cross(n, u);
    let mut round: Vec<(f32, V3)> = on.iter().map(|&p| sub(p, mid)).map(|d| (dot(d, v).atan2(dot(d, u)), d)).collect();
    round.sort_by(|a, b| a.0.total_cmp(&b.0));
    (0..round.len()).map(|i| dot(cross(round[i].1, round[(i + 1) % round.len()].1), n)).sum::<f32>().max(0.0) / 2.0
}

/// An object's own convex shape (m, from its centre) and how it bounces.
pub struct Shape {
    points: Vec<V3>,
    /// Its faces: outward normal and how far out.
    faces: Vec<(V3, f32)>,
    /// From the centre to the furthest point, and to the nearest face.
    reach: f32,
    inner: f32,
    /// How heavy it is next to the others: its volume (m³). The level's own
    /// weights are not known, so every object counts as equally dense.
    pub mass: f32,
    restitution: f32,
    /// It loses speed along a surface, and keeps its spin (the disc).
    friction: bool,
}

impl Shape {
    fn new(name: u64, points: Vec<V3>) -> Self {
        let mut faces: Vec<(V3, f32)> = Vec::new();
        for (i, &a) in points.iter().enumerate() {
            for (j, &b) in points.iter().enumerate().skip(i + 1) {
                for &c in &points[j + 1..] {
                    let n = cross(sub(b, a), sub(c, a));
                    let l = len(n);
                    if l < 1e-7 {
                        continue;
                    }
                    let mut n = n.map(|x| x / l);
                    let mut h = dot(n, a);
                    if h < 0.0 {
                        (n, h) = (n.map(|x| -x), -h);
                    }
                    if points.iter().all(|&p| dot(p, n) <= h + 5e-4) && !faces.iter().any(|f| dot(f.0, n) > 0.999) {
                        faces.push((n, h));
                    }
                }
            }
        }
        let reach = points.iter().map(|&p| len(p)).fold(0.0, f32::max);
        let inner = faces.iter().map(|f| f.1).fold(reach, f32::min).max(0.012);
        let friction = name == DISC;
        let restitution = if friction { RESTITUTION } else if ROUND.contains(&name) { 0.3 } else { 0.6 };
        let mass = faces.iter().map(|&(n, h)| face_area(&points, n, h) * h / 3.0).sum::<f32>().max(MASS_MIN);
        Self { points, faces, reach, inner, mass, restitution, friction }
    }

    /// The velocity after a bounce off a surface with unit normal `n` (facing
    /// the object).
    fn bounce(&self, v: V3, n: V3) -> V3 {
        let vn = dot(v, n);
        if vn >= 0.0 {
            return v;
        }
        let tangent = add(v, n, -vn);
        let t = len(tangent);
        let keep = if self.friction && t > 1e-6 { (1.0 - FRICTION * (1.0 + self.restitution) * -vn / t).max(MIN_TANGENT_KEEP) } else { 1.0 };
        std::array::from_fn(|k| tangent[k] * keep - self.restitution * vn * n[k])
    }

    /// What a hit at `v` against a surface with normal `n`, `r` from the
    /// centre, adds to its spin `w`: never more than would roll it along.
    pub fn tumble(&self, v: V3, w: V3, n: V3, r: f32) -> V3 {
        let into = (-dot(v, n)).max(0.0);
        let along = add(v, n, into);
        let t = len(along);
        if t < 1e-3 {
            return [0.0; 3];
        }
        let axis = cross(n, along).map(|x| x / t);
        let most = (t / r.max(0.02) - dot(w, axis)).max(0.0);
        let more = if self.friction { 0.24 * into + 0.2 * t } else { 1.6 * into + 0.5 * t };
        axis.map(|x| x * more.min(most))
    }
}

struct Shapes {
    shapes: HashMap<u64, Shape>,
    objects: HashMap<(bool, u32, u8), u64>,
}

fn shapes() -> &'static Shapes {
    static ALL: OnceLock<Shapes> = OnceLock::new();
    ALL.get_or_init(|| {
        let (mut shapes, mut objects) = (HashMap::new(), HashMap::new());
        for line in include_str!("data/prop_shapes.txt").lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            let hex = |s: &str| u64::from_str_radix(s, 16).unwrap_or(0);
            match f.as_slice() {
                ["shape", name, points @ ..] => {
                    let x: Vec<f32> = points.iter().filter_map(|s| s.parse().ok()).collect();
                    shapes.insert(hex(name), Shape::new(hex(name), x.chunks_exact(3).map(|c| [c[0], c[1], c[2]]).collect()));
                }
                ["object", christmas, set, entry, name] => {
                    objects.insert((*christmas == "1", hex(set) as u32, entry.parse().unwrap_or(0)), hex(name));
                }
                _ => {}
            }
        }
        Shapes { shapes, objects }
    })
}

pub fn disc() -> &'static Shape {
    &shapes().shapes[&DISC]
}

/// The shape of a loose lobby object (one not known: a round prop's).
pub fn shape(christmas: bool, set: u32, entry: u8) -> &'static Shape {
    let s = shapes();
    // The christmas lobby has its own objects in one set only.
    let name = s.objects.get(&(christmas, set, entry)).or_else(|| s.objects.get(&(false, set, entry)));
    &s.shapes[name.unwrap_or(&ROUND[0])]
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub struct Body {
    /// Centre (m) and velocity (m/s).
    pub p: V3,
    pub v: V3,
    /// Rotation (x, y, z, w) and world spin (rad/s).
    pub q: [f32; 4],
    pub w: V3,
}

/// Where a body meets a surface: how deep, the way out, the point of the
/// body there (from its centre).
struct Contact {
    deep: f32,
    n: V3,
    at: V3,
}

impl Body {
    /// How far the body reaches from its centre towards `n` (unit).
    pub fn extent(&self, shape: &Shape, n: V3) -> f32 {
        let own = turned([-self.q[0], -self.q[1], -self.q[2], self.q[3]], n);
        shape.points.iter().map(|&p| dot(p, own)).fold(0.0, f32::max)
    }

    pub fn moving(&self) -> bool {
        self.v != [0.0; 3] || self.w != [0.0; 3]
    }

    /// How fast the point `at` (from its centre) of it moves.
    pub fn speed_at(&self, at: V3) -> V3 {
        add(self.v, cross(self.w, at), 1.0)
    }

    /// Its corner furthest towards `n`, from its centre.
    pub fn corner(&self, shape: &Shape, n: V3) -> V3 {
        shape.points.iter().map(|&p| turned(self.q, p)).max_by(|a, b| dot(*a, n).total_cmp(&dot(*b, n))).unwrap_or_default()
    }

    /// How deep it is in `walls` (m).
    pub fn depth(&self, walls: Option<&Walls>, shape: &Shape) -> f32 {
        let tris = walls.map(|w| w.around(self.p, shape.reach + 0.05)).unwrap_or_default();
        self.contact(shape, &tris).map_or(0.0, |c| c.deep)
    }

    /// Whether the two objects are inside each other: how deep, and the
    /// shortest way out for `other` (unit).
    pub fn overlap(&self, shape: &Shape, other: &Body, theirs: &Shape) -> Option<(f32, V3)> {
        let apart = sub(other.p, self.p);
        let d = len(apart);
        if d >= shape.reach + theirs.reach {
            return None;
        }
        let a: Vec<V3> = shape.points.iter().map(|&p| turned(self.q, p)).collect();
        let b: Vec<V3> = theirs.points.iter().map(|&p| add(apart, turned(other.q, p), 1.0)).collect();
        let far = |of: &[V3], n: V3| of.iter().copied().max_by(|x, y| dot(*x, n).total_cmp(&dot(*y, n))).unwrap_or_default();
        let mut best = (f32::MAX, [0.0, 1.0, 0.0]);
        // How deep along `n`; false: apart that way, so not touching at all.
        let mut along = |n: V3| {
            let deep = dot(far(&a, n), n) - dot(far(&b, n.map(|x| -x)), n);
            if deep < best.0 {
                best = (deep, n);
            }
            deep > 0.0
        };
        if d > 1e-4 && !along(apart.map(|x| x / d)) {
            return None;
        }
        let faces = shape.faces.iter().map(|f| turned(self.q, f.0)).chain(theirs.faces.iter().map(|f| turned(other.q, f.0).map(|x| -x)));
        for n in faces {
            if !along(n) {
                return None;
            }
        }
        // Edge past edge: towards the nearest points of the two.
        let mut x = sub(b[0], a[0]);
        for _ in 0..32 {
            let l = len(x);
            if l < 1e-4 {
                break;
            }
            let n = x.map(|c| c / l);
            if !along(n) {
                return None;
            }
            let go = sub(sub(far(&b, n.map(|c| -c)), far(&a, n)), x);
            let t = (-dot(x, go) / dot(go, go).max(1e-12)).clamp(0.0, 1.0);
            x = add(x, go, t);
        }
        Some(best)
    }

    /// The deepest contact with `tris`: a corner of the body through a
    /// surface, else a surface's edge or corner inside the body.
    fn contact(&self, shape: &Shape, tris: &[Tri]) -> Option<Contact> {
        let mut best: Option<Contact> = None;
        let mut edge: Option<Contact> = None;
        let points: Vec<V3> = shape.points.iter().map(|&x| turned(self.q, x)).collect();
        for t in tris {
            let (e1, e2) = (sub(t[1], t[0]), sub(t[2], t[0]));
            let n = cross(e1, e2);
            let l = len(n);
            if l < 1e-9 {
                continue;
            }
            let from = sub(self.p, t[0]);
            let mut n = n.map(|x| x / l);
            let mut off = dot(from, n);
            if off < 0.0 {
                (n, off) = (n.map(|x| -x), -off);
            }
            if off > shape.reach {
                continue;
            }
            for &x in &points {
                let deep = -(off + dot(x, n));
                if deep <= best.as_ref().map_or(0.0, |b| b.deep) {
                    continue;
                }
                // Through the surface itself, not past its edge.
                let y = add(from, x, 1.0);
                let (d11, d12, d22, y1, y2) = (dot(e1, e1), dot(e1, e2), dot(e2, e2), dot(y, e1), dot(y, e2));
                let f = 1.0 / (d11 * d22 - d12 * d12).max(1e-12);
                let (a, b) = (f * (d22 * y1 - d12 * y2), f * (d11 * y2 - d12 * y1));
                if a >= -1e-3 && b >= -1e-3 && a + b <= 1.001 {
                    best = Some(Contact { deep, n, at: x });
                }
            }
            let at = sub(super::walls::closest(t, self.p), self.p);
            if len(at) < shape.reach && len(at) > 1e-5 {
                let own = turned([-self.q[0], -self.q[1], -self.q[2], self.q[3]], at);
                let least = shape.faces.iter().map(|f| (f.1 - dot(f.0, own), f.0)).min_by(|a, b| a.0.total_cmp(&b.0));
                if let Some((deep, face)) = least
                    && deep > edge.as_ref().map_or(0.0, |b| b.deep)
                {
                    edge = Some(Contact { deep, n: turned(self.q, face).map(|x| -x), at });
                }
            }
        }
        best.or(edge)
    }

    /// Move on by `dt` seconds, turning, off `walls`, until it rests.
    pub fn fly(&mut self, walls: Option<&Walls>, shape: &Shape, dt: f32) {
        let touched = self.glide(walls, shape, dt);
        if len(self.v) < if touched { REST_SPEED } else { STILL } {
            self.v = [0.0; 3];
            if touched || len(self.w) < STILL_SPIN {
                self.w = [0.0; 3];
            }
        }
    }

    /// The same without coming to rest (something still drives it). Whether
    /// it touched a surface.
    pub fn glide(&mut self, walls: Option<&Walls>, shape: &Shape, dt: f32) -> bool {
        let dt = dt.clamp(0.0, MAX_STEP);
        let start = self.p;
        let tris = walls.map(|w| w.around(self.p, shape.reach + len(self.v) * dt + 0.05)).unwrap_or_default();
        let mut touched = false;
        if tris.is_empty() {
            self.p = add(self.p, self.v, dt);
            self.q = spun(self.q, self.w, dt);
        } else {
            // Steps too short to pass through anything, or turn far.
            let steps = (len(self.v) * dt / (shape.inner * 0.5)).max(len(self.w) * dt / 0.15).ceil().clamp(1.0, 400.0);
            let h = dt / steps;
            for _ in 0..steps as usize {
                self.p = add(self.p, self.v, h);
                self.q = spun(self.q, self.w, h);
                for _ in 0..4 {
                    let Some(c) = self.contact(shape, &tris) else { break };
                    touched = true;
                    self.hit(walls, shape, &c, h);
                }
            }
            // Pushed through something thin after all: back out.
            if walls.is_some_and(|w| w.blocked(start, self.p, 0.0)) {
                self.p = start;
                self.v = self.v.map(|x| -x * shape.restitution);
            }
        }
        if !shape.friction {
            let k = 1.0 / (1.0 + SPIN_DRAG * len(self.w) * dt);
            self.w = self.w.map(|x| x * k);
        }
        self.w = self.w.map(|x| x.clamp(-SPIN_MAX, SPIN_MAX));
        touched
    }

    fn hit(&mut self, walls: Option<&Walls>, shape: &Shape, c: &Contact, h: f32) {
        let into = -dot(self.v, c.n);
        let mut deep = c.deep;
        if into >= REST_SPEED {
            // Back to when it touched, and off from there.
            let back = (deep / into).min(h);
            self.p = add(self.p, self.v, -back);
            let spin = shape.tumble(self.v, self.w, c.n, self.extent(shape, c.n.map(|x| -x)));
            self.v = shape.bounce(self.v, c.n);
            self.w = add(self.w, spin, 1.0);
            self.p = add(self.p, self.v, back);
            deep -= back * (into + dot(self.v, c.n));
        } else {
            if into > 0.0 {
                self.v = add(self.v, c.n, into);
            }
            // A corner turning into the wall pushes it off, and is slowed.
            let arm = cross(c.at, c.n);
            let turn = -(dot(self.v, c.n) + dot(self.w, arm));
            let a2 = dot(arm, arm);
            if turn > REST_SPEED && a2 > 1e-6 {
                self.v = add(self.v, c.n, turn * 0.5);
                self.w = add(self.w, arm, turn * 0.5 / a2);
            }
        }
        if deep > 0.0 {
            let out = c.n.map(|x| x * (deep + 1e-4));
            // Between two surfaces closer than it is wide: it stays.
            if walls.is_none_or(|w| w.first_hit(self.p, out).is_none()) {
                self.p = add(self.p, out, 1.0);
            }
        }
    }
}

/// `dw/dt = -SPIN_DRAG * w^2`.
const SPIN_DRAG: f32 = 0.06;

#[cfg(test)]
mod tests {
    use super::super::msg::{LEVEL_ARENA, LEVEL_SOCIAL};
    use super::super::walls;
    use super::*;

    const LEVEL: [f32; 4] = [0.0, 0.0, 0.0, 1.0];

    #[test]
    fn a_bounce_keeps_half_the_speed_into_the_wall_and_some_along_it() {
        // Into a floor (normal +y) at 6 m/s, along it at 8 m/s.
        let v = disc().bounce([8.0, -6.0, 0.0], [0.0, 1.0, 0.0]);
        assert!((v[1] - 3.0).abs() < 1e-4, "half of 6 back out: {v:?}");
        // Friction: 0.24 * 1.5 * 6 = 2.16 off 8.
        assert!((v[0] - 5.84).abs() < 1e-3, "{v:?}");
        // A glancing hit loses no more than half along the wall.
        let v = disc().bounce([1.0, -20.0, 0.0], [0.0, 1.0, 0.0]);
        assert!((v[0] - 0.5).abs() < 1e-4 && (v[1] - 10.0).abs() < 1e-4, "{v:?}");
        // Moving away from the surface: untouched.
        assert_eq!(disc().bounce([1.0, 2.0, 0.0], [0.0, 1.0, 0.0]), [1.0, 2.0, 0.0]);
    }

    /// Weight goes by size: a box is its volume, the snowballs weigh about a
    /// tenth of the cube sat, and nothing in the lobby weighs nothing.
    #[test]
    fn weight_goes_by_size() {
        let corners = (0..8).map(|i| std::array::from_fn(|k| [0.1f32, 0.2, 0.05][k] * if i >> k & 1 == 1 { 1.0 } else { -1.0 })).collect();
        let b = Shape::new(1, corners);
        assert!((b.mass - 0.2 * 0.4 * 0.1).abs() < 1e-5, "{}", b.mass);
        for (o, name) in &shapes().objects {
            println!("{o:?} {:.6} m3, reach {:.3}", shapes().shapes[name].mass, shapes().shapes[name].reach);
        }
        let (sat, ball) = (shape(true, 0xb1c7_5c04, 10), shape(true, 0xb1c7_5c04, 14));
        assert!((4.0..40.0).contains(&(sat.mass / ball.mass)), "{} {}", sat.mass, ball.mass);
        for s in shapes().shapes.values() {
            // Inside the ball around it, and more than the one within.
            assert!(s.mass <= 4.19 * s.reach.powi(3) * 1.02 + MASS_MIN, "{} for {} m", s.mass, s.reach);
        }
    }

    #[test]
    fn in_the_air_it_keeps_its_speed_and_turns() {
        let go = |v: V3, w: V3| {
            let mut b = Body { p: [1.0; 3], v, q: LEVEL, w };
            b.fly(None, disc(), 0.05);
            b
        };
        let b = go([3.0, 0.0, -4.0], [0.0, 10.0, 0.0]);
        assert_eq!((b.v, b.w), ([3.0, 0.0, -4.0], [0.0, 10.0, 0.0]));
        assert!((b.p[0] - 1.15).abs() < 1e-6 && (b.p[2] - 0.8).abs() < 1e-6);
        assert!((b.q[1] - 0.25f32.sin()).abs() < 1e-5, "half a radian about y: {:?}", b.q);
        // A slow drift (a hand letting go) goes on, as native's.
        assert_eq!(go([0.1, 0.0, 0.0], [0.0; 3]).v, [0.1, 0.0, 0.0]);
        assert_eq!(go([0.01, 0.0, 0.0], [0.0; 3]).v, [0.0; 3], "below the wire's step: still");
    }

    #[test]
    fn slow_off_a_wall_it_comes_to_rest() {
        let w = walls::solid(LEVEL_ARENA).expect("arena walls");
        // Drifting at 0.3 m/s at a wall: it reaches it and rests there.
        let mut b = Body { p: [0.0; 3], v: [0.3, 0.0, 0.0], q: LEVEL, w: [0.0; 3] };
        for _ in 0..(200 * 90) {
            b.fly(Some(w), disc(), 1.0 / 90.0);
            if !b.moving() {
                break;
            }
        }
        assert!(!b.moving(), "at rest by {b:?}");
        assert!(b.p[0] > 1.0, "it drifted to the wall first: {b:?}");
    }

    #[test]
    fn every_map_with_a_loose_object_has_walls() {
        assert!(walls::solid(LEVEL_ARENA).is_some_and(|w| w.triangles() < walls::of(LEVEL_ARENA).expect("arena").triangles()), "the arena's solid set leaves out the bodies the disc flies through");
        // The lobby with both its sections: well over the main level's 171k.
        assert!(walls::solid(LEVEL_SOCIAL).expect("lobby").triangles() > 250_000);
    }

    /// Thrown about for 12 s, no object goes through a wall, and its own
    /// shape is never left inside one, which every client would push it out
    /// of (the shaking players saw).
    #[test]
    fn no_shape_is_ever_left_inside_a_wall() {
        let (arena, lobby) = (walls::solid(LEVEL_ARENA).unwrap(), walls::solid(LEVEL_SOCIAL).unwrap());
        let jobs = [(arena, disc(), [0.0; 3]), (lobby, disc(), [-8.0, 1.5, 1.0]), (lobby, shape(false, 0xb1c7_5c04, 4), [-8.0, 1.5, 1.0]), (lobby, shape(false, 0xb1c7_5c04, 2), [-8.0, 1.5, 1.0]), (walls::christmas(), shape(true, 0xb1c7_5c04, 13), [-8.0, 1.5, 1.0])];
        std::thread::scope(|s| {
            for (w, shape, from) in jobs {
                s.spawn(move || {
                    let (mut frames, mut inside, mut worst) = (0, 0, 0.0f32);
                    for d in [[1.0f32, 0.2, 0.1], [-0.6, -0.7, 0.4], [0.1, -1.0, 0.0], [0.3, 0.5, -0.9]] {
                        let mut b = Body { p: from, v: d.map(|x| x * 12.0), q: LEVEL, w: [3.0, 9.0, -6.0] };
                        for _ in 0..(12 * 120) {
                            let was = b.p;
                            b.fly(Some(w), shape, 1.0 / 120.0);
                            assert!(!w.blocked(was, b.p, 0.0), "through a wall: {was:?} -> {b:?}");
                            assert!(w.contains(b.p), "left the level: {b:?}");
                            let deep = b.contact(shape, &w.around(b.p, shape.reach)).map_or(0.0, |c| c.deep);
                            frames += 1;
                            inside += i32::from(deep > 0.005);
                            worst = worst.max(deep);
                        }
                    }
                    println!("{} points: {inside} of {frames} frames inside, worst {worst}", shape.points.len());
                    assert!(inside * 200 < frames, "{inside} of {frames} frames inside a wall, worst {worst} m");
                });
            }
        });
    }

    /// Native's own bounces in the lobby (NetRecorder): from the state before
    /// one, this gets to the state after it. The place within a step of
    /// native's physics (8 ms), which is all it says when one touched.
    #[test]
    fn it_bounces_as_natives_do() {
        type Case = (&'static str, f32, V3, V3, [f32; 4], V3, V3, V3, [f32; 4], V3);
        #[rustfmt::skip]
        let cases: &[Case] = &[
            ("disc", 0.0222, [-31.157, 0.613, -22.74], [3.4062, 4.3438, 0.0312], [0.7511, 0.1334, 0.3947, 0.5122], [-3.0, -6.0, 10.0], [-31.083, 0.708, -22.74], [-0.9062, 3.125, -1.625], [0.6869, 0.1956, 0.4914, 0.4984], [-3.0, -6.0, 10.0]),
            ("disc", 0.0222, [-45.857, 3.663, -26.465], [-12.4062, -0.8438, -7.0312], [0.4942, 0.1182, 0.5924, 0.6252], [-17.0, -5.0, 21.0], [-45.922, 3.577, -26.517], [1.9062, -7.5312, -0.9688], [0.3947, 0.0159, 0.573, 0.7181], [-6.0, -12.0, -9.0]),
            ("disc", 0.0222, [-32.267, 7.141, -33.39], [8.9375, 1.9688, -0.6875], [0.4749, -0.2799, -0.2039, 0.8091], [-1.0, -11.0, -21.0], [-32.111, 7.184, -33.404], [-2.0, -3.9688, 1.4688], [0.4099, -0.4057, -0.2924, 0.7628], [-4.0, 1.0, -8.0]),
            ("disc", 0.0222, [-50.951, 2.015, -38.526], [5.3438, 0.0312, -15.3438], [-0.5716, 0.2924, 0.4403, 0.6276], [-24.0, -1.0, -13.0], [-50.836, 2.018, -38.856], [8.7188, 2.5312, 2.125], [0.682, -0.4638, -0.2426, -0.5108], [-25.0, -2.0, -12.0]),
            ("disc", 0.0222, [-56.847, -3.047, -31.943], [-13.6875, -9.9062, 0.6562], [-0.6905, 0.1431, 0.0657, 0.706], [9.0, -1.0, 31.0], [-57.15, -3.266, -31.928], [-3.4375, 7.8125, 3.1562], [-0.6242, -0.1154, 0.3048, 0.7101], [9.0, -1.0, 31.0]),
            ("disc", 0.0222, [-24.895, -0.139, -4.603], [4.0312, -1.1875, 7.0625], [-0.1403, 0.6048, 0.633, 0.4624], [1.0, 0.0, -1.0], [-24.808, -0.165, -4.447], [0.8125, -1.5625, 6.7812], [-0.132, 0.5937, 0.6381, 0.4721], [1.0, -1.0, 0.0]),
            ("disc", 0.0222, [-4.272, -1.743, 6.255], [-7.1875, -9.7812, -0.2812], [0.703, -0.1928, 0.0353, 0.6836], [-11.0, 0.0, 30.0], [-4.418, -1.919, 6.246], [-4.3125, 4.9062, -0.1875], [0.6736, 0.085, 0.3214, 0.6601], [-2.0, 0.0, 43.0]),
            ("disc", 0.025, [-1.193, 0.21, 2.328], [-13.6875, -5.6875, 3.6562], [0.5171, 0.4956, 0.4679, 0.5177], [1.0, 1.0, 24.0], [-1.366, 0.094, 2.345], [5.0625, -3.4375, -4.8125], [0.3684, 0.5855, 0.5983, 0.4044], [1.0, -4.0, 18.0]),
            ("disc", 0.025, [-3.708, 4.547, -10.262], [-0.125, 5.8438, -3.5625], [-0.0048, -0.0062, -0.0588, 0.9982], [3.0, 24.0, -1.0], [-3.676, 4.55, -10.321], [1.9062, -2.4688, -1.7812], [0.0062, 0.2869, 0.0173, 0.9578], [4.0, 24.0, 5.0]),
            ("disc", 0.0222, [21.792, -0.916, 20.605], [7.75, -6.0938, 4.5938], [-0.4389, 0.6186, 0.6516, -0.0104], [16.0, 7.0, -25.0], [21.954, -1.04, 20.702], [-3.9375, -3.5625, -2.1875], [-0.226, 0.5965, 0.7528, 0.1624], [12.0, 7.0, -18.0]),
            ("p1", 0.025, [51.187, 2.418, -16.425], [9.0312, 1.3125, 6.125], [-0.0007, -0.515, -0.0007, 0.8572], [0.0, 0.0, 0.0], [51.347, 2.511, -16.292], [2.1562, 8.5, 4.2812], [0.0076, -0.4251, -0.2689, 0.8643], [17.0, 9.0, -26.0]),
            ("p1", 0.025, [52.015, 5.133, -14.972], [2.1562, 8.5, 4.2812], [-0.0104, -0.4818, 0.1693, 0.8597], [6.0, 4.0, -10.0], [52.069, 5.344, -14.865], [2.1562, -5.0938, 4.2812], [-0.0021, -0.45, 0.0311, 0.8925], [4.0, 3.0, -9.0]),
            ("p1", 0.025, [66.911, 7.728, -14.61], [-0.7188, 1.0938, -3.1562], [-0.1721, 0.9061, -0.0021, -0.3864], [-2.0, -2.0, 0.0], [66.894, 7.754, -14.685], [-1.5312, -2.0938, -0.0938], [-0.1611, 0.9283, 0.0021, -0.3352], [6.0, -9.0, -4.0]),
            ("p1", 0.0167, [71.175, 0.894, 5.314], [2.625, -2.3125, -2.2812], [0.0864, -0.3242, 0.0878, 0.9379], [-2.0, -4.0, 3.0], [71.216, 0.858, 5.278], [-0.6562, 1.0938, -3.1562], [0.038, -0.3836, 0.1265, 0.914], [-11.0, -13.0, 1.0]),
            ("p1", 0.025, [58.636, -3.525, -15.171], [-1.5312, -2.0938, -0.0938], [-0.2468, 0.8843, 0.0753, 0.3892], [2.0, -3.0, -1.0], [58.623, -3.558, -15.167], [1.5, 0.25, 0.7188], [-0.2302, 0.873, 0.0809, 0.4223], [2.0, -2.0, -1.0]),
            ("p0", 0.025, [31.606, 4.158, -21.285], [-1.5, -1.1875, 1.5938], [0.5822, 0.526, -0.5343, 0.3145], [-6.0, 1.0, -6.0], [31.594, 4.138, -21.265], [1.25, -0.125, -0.5312], [0.613, 0.4362, -0.5841, 0.3048], [-4.0, -2.0, -9.0]),
            ("p0", 0.0167, [41.123, 7.096, -31.585], [-5.5312, -1.5, 0.625], [0.7882, 0.5702, 0.0228, 0.2302], [-2.0, -1.0, -9.0], [41.035, 7.072, -31.575], [-1.5938, -4.4062, 1.7188], [0.8423, 0.4762, 0.0021, 0.2523], [-2.0, -3.0, -18.0]),
            ("p0", 0.025, [37.485, -2.713, -27.741], [-1.5938, -4.4062, 1.7188], [0.2385, 0.9002, -0.0048, 0.3643], [0.0, -1.0, -5.0], [37.45, -2.756, -27.702], [-1.5312, 2.25, 1.6875], [0.2233, 0.9064, 0.1376, 0.3311], [16.0, 0.0, 11.0]),
            ("p0", 0.025, [32.397, 4.717, -22.139], [-1.5312, 2.25, 1.6875], [-0.6338, 0.0601, 0.7385, -0.2219], [3.0, 0.0, 2.0], [32.362, 4.769, -22.1], [-1.5312, -1.125, 1.6562], [-0.6311, 0.0698, 0.7425, -0.2136], [-7.0, 1.0, -8.0]),
            ("p0", 0.025, [50.761, 4.585, -32.555], [7.875, 2.7812, -7.1875], [-0.0048, -0.4942, 0.0021, 0.8693], [0.0, 0.0, 0.0], [50.838, 4.653, -32.663], [-5.6562, 2.7812, 0.625], [-0.0629, -0.5481, -0.0325, 0.8334], [-4.0, -8.0, -7.0]),
            ("p2", 0.025, [45.978, 1.848, -38.399], [10.875, 0.5938, 0.7812], [-0.0422, 0.806, 0.0297, 0.5896], [-1.0, 10.0, 0.0], [46.234, 1.862, -38.336], [9.9688, 0.5625, 3.4062], [-0.0477, 0.8847, 0.0339, 0.4624], [-1.0, 13.0, 1.0]),
            ("p2", 0.025, [40.37, 1.536, -38.522], [-1.0625, 0.6875, -21.9688], [-0.0007, -0.4997, -0.0007, 0.8662], [0.0, 0.0, 0.0], [40.451, 1.55, -38.804], [10.875, 0.5938, 0.8125], [-0.009, -0.0781, 0.0228, 0.9966], [-2.0, 51.0, 2.0]),
            ("l16", 0.0222, [6.103, -1.854, 6.774], [-2.3125, -2.4062, -3.2188], [-0.4707, 0.8684, 0.0131, 0.1555], [-5.0, 2.0, 4.0], [6.052, -1.874, 6.704], [-2.3125, 0.5938, -3.2188], [-0.5163, 0.8488, -0.0242, 0.1113], [-6.0, 2.0, 4.0]),
            ("l16", 0.0222, [1.197, 3.085, -1.512], [-0.7812, 2.8125, -2.1875], [-0.385, 0.5607, -0.544, -0.4914], [-3.0, 1.0, 2.0], [1.18, 3.129, -1.52], [-0.7812, 1.3438, 1.375], [0.367, -0.5219, 0.5847, 0.5011], [-5.0, 0.0, 2.0]),
            ("l16", 0.0222, [2.319, 2.968, -1.871], [0.7812, 2.0938, 14.5], [-0.4984, 0.8252, 0.1832, 0.1928], [3.0, -6.0, -2.0], [2.394, 2.955, -1.588], [5.875, -3.0938, 11.5625], [-0.5053, 0.8112, 0.1168, 0.2703], [-1.0, -9.0, -1.0]),
            ("l16", 0.0222, [7.879, 0.08, 9.216], [5.875, -3.0938, 11.5625], [-0.4901, 0.7558, 0.1749, 0.3974], [-1.0, -5.0, -1.0], [7.902, 0.028, 9.274], [-2.3125, -2.4062, -3.2188], [-0.5675, 0.7496, 0.1376, 0.3117], [-11.0, 3.0, 7.0]),
            ("l16", 0.0222, [2.174, -0.337, 1.165], [-1.5, 2.1875, -2.625], [0.5122, 0.121, 0.7427, 0.414], [-3.0, 0.0, 3.0], [2.149, -0.281, 1.112], [-0.7812, 2.8125, -2.1875], [0.4984, 0.168, 0.746, 0.4085], [-3.0, 1.0, 3.0]),
        ];
        let w = walls::solid(LEVEL_SOCIAL).unwrap();
        let (mut place, mut speed, mut turn) = (Vec::new(), Vec::new(), Vec::new());
        for &(what, dt, p, v, q, spin, p1, v1, q1, w1) in cases {
            let shape = match what {
                "p0" => shape(false, 0xfc2b_4526, 0),
                "p1" => shape(false, 0xfc2b_4526, 1),
                "p2" => shape(false, 0xfc2b_4526, 2),
                "l16" => shape(false, 0xb1c7_5c04, 16),
                _ => disc(),
            };
            let mut b = Body { p, v, q, w: spin };
            b.fly(Some(w), shape, dt);
            place.push(len(sub(b.p, p1)));
            speed.push(len(sub(b.v, v1)) / len(v));
            turn.push(2.0 * b.q.iter().zip(&q1).map(|(a, b)| a * b).sum::<f32>().abs().min(1.0).acos());
            println!("{what}: {:.3} m off, {:.2} of its speed, {:.2} rad; spin {:?} for {w1:?}", place.last().unwrap(), speed.last().unwrap(), turn.last().unwrap(), b.w);
        }
        let mid = |mut x: Vec<f32>| {
            x.sort_by(f32::total_cmp);
            x[x.len() / 2]
        };
        let (place, speed, turn) = (mid(place), mid(speed), mid(turn));
        println!("half within {place} m, {speed} of the speed, {turn} rad");
        assert!(place < 0.04 && speed < 0.08 && turn < 0.15, "{place} m, {speed}, {turn} rad");
    }
}
