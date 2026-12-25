//! Each Combat map's solid level collision (`tools/gen_combat_collision.py`,
//! from the level's `CPhysicsResource`): what stands between an explosion and
//! a player. Native's blasts stop at walls; the server needs the same to keep
//! a DETONATOR from hurting players on the other side of one.
//!
//! The triangles go in a grid of `CELL`-metre cells (each triangle in every
//! cell its bounds touch); a segment is tested against the triangles of the
//! cells its own bounds touch. Blasts reach a few metres, so that is a handful
//! of cells. A map is loaded the first time one of its matches asks.

use std::collections::HashMap;
use std::sync::OnceLock;

use super::combat::{LEVEL_COMBUSTION, LEVEL_DYSON, LEVEL_FISSION, LEVEL_GAUSS};

const CELL: f32 = 2.0;

pub type Tri = [[f32; 3]; 3];

pub struct Walls {
    tris: Vec<Tri>,
    grid: HashMap<(i32, i32, i32), Vec<u32>>,
    /// The corners of the box around every triangle.
    lo: [f32; 3],
    hi: [f32; 3],
}

/// `level`'s walls, if it is a Combat map, the social lobby or the arena
/// (every surface there, for telling a disc's bounce from a turn in the
/// air). Each with the sections it loads (see `tools/gen_combat_collision.py`).
pub fn of(level: u64) -> Option<&'static Walls> {
    static DYSON: OnceLock<Walls> = OnceLock::new();
    static COMBUSTION: OnceLock<Walls> = OnceLock::new();
    static FISSION: OnceLock<Walls> = OnceLock::new();
    static GAUSS: OnceLock<Walls> = OnceLock::new();
    static ARENA: OnceLock<Walls> = OnceLock::new();
    static LOBBY: OnceLock<Walls> = OnceLock::new();
    let (cell, bytes): (&OnceLock<Walls>, &[u8]) = match level {
        LEVEL_DYSON => (&DYSON, include_bytes!("data/combat_dyson_collision.bin")),
        LEVEL_COMBUSTION => (&COMBUSTION, include_bytes!("data/combat_combustion_collision.bin")),
        LEVEL_FISSION => (&FISSION, include_bytes!("data/combat_fission_collision.bin")),
        LEVEL_GAUSS => (&GAUSS, include_bytes!("data/combat_gauss_collision.bin")),
        super::msg::LEVEL_ARENA => (&ARENA, include_bytes!("data/arena_collision.bin")),
        super::msg::LEVEL_SOCIAL => (&LOBBY, include_bytes!("data/lobby_collision.bin")),
        _ => return None,
    };
    Some(cell.get_or_init(|| Walls::parse(bytes)))
}

/// What a loose object bounces off on `level`: its solid surfaces only.
/// The arena's file for `of` also has bodies the disc flies through.
pub fn solid(level: u64) -> Option<&'static Walls> {
    static ARENA_SOLID: OnceLock<Walls> = OnceLock::new();
    if level == super::msg::LEVEL_ARENA {
        return Some(ARENA_SOLID.get_or_init(|| Walls::parse(include_bytes!("data/arena_solid_collision.bin"))));
    }
    of(level)
}

/// The christmas lobby's solid surfaces (its own main room, the stock wings).
pub fn christmas() -> &'static Walls {
    static XMAS: OnceLock<Walls> = OnceLock::new();
    XMAS.get_or_init(|| Walls::parse(include_bytes!("data/lobby_xmas_collision.bin")))
}

fn key(p: [f32; 3]) -> (i32, i32, i32) {
    ((p[0] / CELL).floor() as i32, (p[1] / CELL).floor() as i32, (p[2] / CELL).floor() as i32)
}

impl Walls {
    /// `u32 bodies`, then per body `u32 vertices, u32 triangles`, the vertices
    /// (3 x i16 centimetres) and the triangles (3 x u16 indices).
    fn parse(b: &[u8]) -> Self {
        let u32_at = |o: usize| b.get(o..o + 4).map_or(0, |s| u32::from_le_bytes(s.try_into().expect("4"))) as usize;
        let i16_at = |o: usize| i16::from_le_bytes([b[o], b[o + 1]]);
        let u16_at = |o: usize| usize::from(u16::from_le_bytes([b[o], b[o + 1]]));
        let mut tris = Vec::new();
        let mut o = 4;
        for _ in 0..u32_at(0) {
            let (nv, nt) = (u32_at(o), u32_at(o + 4));
            o += 8;
            if o + 6 * (nv + nt) > b.len() {
                break;
            }
            let verts: Vec<[f32; 3]> = (0..nv).map(|i| std::array::from_fn(|k| f32::from(i16_at(o + 6 * i + 2 * k)) / 100.0)).collect();
            o += 6 * nv;
            for i in 0..nt {
                let ix: [usize; 3] = std::array::from_fn(|k| u16_at(o + 6 * i + 2 * k));
                if ix.iter().all(|&v| v < verts.len()) {
                    tris.push(ix.map(|v| verts[v]));
                }
            }
            o += 6 * nt;
        }
        let mut grid: HashMap<(i32, i32, i32), Vec<u32>> = HashMap::new();
        for (i, t) in tris.iter().enumerate() {
            let lo = key(std::array::from_fn(|k| t[0][k].min(t[1][k]).min(t[2][k])));
            let hi = key(std::array::from_fn(|k| t[0][k].max(t[1][k]).max(t[2][k])));
            for x in lo.0..=hi.0 {
                for y in lo.1..=hi.1 {
                    for z in lo.2..=hi.2 {
                        grid.entry((x, y, z)).or_default().push(i as u32);
                    }
                }
            }
        }
        let (mut lo, mut hi) = ([f32::MAX; 3], [f32::MIN; 3]);
        for v in tris.iter().flatten() {
            for k in 0..3 {
                lo[k] = lo[k].min(v[k]);
                hi[k] = hi[k].max(v[k]);
            }
        }
        Self { tris, grid, lo, hi }
    }

    /// `p` is inside the box around the level's surfaces: anything beyond it
    /// has left the level through a gap in its collision.
    pub fn contains(&self, p: [f32; 3]) -> bool {
        (0..3).all(|k| p[k] >= self.lo[k] && p[k] <= self.hi[k])
    }

    pub fn triangles(&self) -> usize {
        self.tris.len()
    }

    /// Triangle `i`'s centre and unit normal (for tests).
    #[cfg(test)]
    pub fn face(&self, i: usize) -> ([f32; 3], [f32; 3]) {
        let t = self.tris[i];
        let c = std::array::from_fn(|k| (t[0][k] + t[1][k] + t[2][k]) / 3.0);
        let (e1, e2) = ([t[1][0] - t[0][0], t[1][1] - t[0][1], t[1][2] - t[0][2]], [t[2][0] - t[0][0], t[2][1] - t[0][1], t[2][2] - t[0][2]]);
        let n = [e1[1] * e2[2] - e1[2] * e2[1], e1[2] * e2[0] - e1[0] * e2[2], e1[0] * e2[1] - e1[1] * e2[0]];
        let l = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt().max(1e-9);
        (c, n.map(|x| x / l))
    }

    /// Whether a wall crosses the segment from `a` to `b`, leaving out `skip`
    /// metres at each end (a blast on a surface, or a mine on one, touches
    /// that surface itself).
    pub fn blocked(&self, a: [f32; 3], b: [f32; 3], skip: f32) -> bool {
        let d = [b[0] - a[0], b[1] - a[1], b[2] - a[2]];
        let len = (d[0] * d[0] + d[1] * d[1] + d[2] * d[2]).sqrt();
        if len <= skip + skip {
            return false;
        }
        let from = skip / len;
        let to = 1.0 - from;
        let lo = key(std::array::from_fn(|k| a[k].min(b[k])));
        let hi = key(std::array::from_fn(|k| a[k].max(b[k])));
        let mut seen: Vec<u32> = Vec::new();
        for x in lo.0..=hi.0 {
            for y in lo.1..=hi.1 {
                for z in lo.2..=hi.2 {
                    let Some(cell) = self.grid.get(&(x, y, z)) else { continue };
                    for &i in cell {
                        if seen.contains(&i) {
                            continue;
                        }
                        seen.push(i);
                        if hit(&self.tris[i as usize], a, d).is_some_and(|t| t > from && t < to) {
                            return true;
                        }
                    }
                }
            }
        }
        false
    }
}

impl Walls {
    /// The first surface along `a + t d` (t in 0..=1): its `t` and unit
    /// normal, turned to face against `d`.
    pub fn first_hit(&self, a: [f32; 3], d: [f32; 3]) -> Option<(f32, [f32; 3])> {
        let b = [a[0] + d[0], a[1] + d[1], a[2] + d[2]];
        let lo = key(std::array::from_fn(|k| a[k].min(b[k])));
        let hi = key(std::array::from_fn(|k| a[k].max(b[k])));
        let mut seen: Vec<u32> = Vec::new();
        let mut best: Option<(f32, u32)> = None;
        for x in lo.0..=hi.0 {
            for y in lo.1..=hi.1 {
                for z in lo.2..=hi.2 {
                    let Some(cell) = self.grid.get(&(x, y, z)) else { continue };
                    for &i in cell {
                        if seen.contains(&i) {
                            continue;
                        }
                        seen.push(i);
                        if let Some(t) = hit(&self.tris[i as usize], a, d).filter(|t| (0.0..=1.0).contains(t))
                            && best.is_none_or(|(bt, _)| t < bt)
                        {
                            best = Some((t, i));
                        }
                    }
                }
            }
        }
        let (t, i) = best?;
        let tri = self.tris[i as usize];
        let (e1, e2) = ([tri[1][0] - tri[0][0], tri[1][1] - tri[0][1], tri[1][2] - tri[0][2]], [tri[2][0] - tri[0][0], tri[2][1] - tri[0][1], tri[2][2] - tri[0][2]]);
        let n = [e1[1] * e2[2] - e1[2] * e2[1], e1[2] * e2[0] - e1[0] * e2[2], e1[0] * e2[1] - e1[1] * e2[0]];
        let l = (n[0] * n[0] + n[1] * n[1] + n[2] * n[2]).sqrt();
        if l < 1e-9 {
            return None;
        }
        let mut n = n.map(|x| x / l);
        if n[0] * d[0] + n[1] * d[1] + n[2] * d[2] > 0.0 {
            n = n.map(|x| -x);
        }
        Some((t, n))
    }
}

impl Walls {
    /// Every surface that comes within `r` of `p`.
    pub fn around(&self, p: [f32; 3], r: f32) -> Vec<Tri> {
        let (lo, hi) = (key(p.map(|x| x - r)), key(p.map(|x| x + r)));
        let mut near: Vec<u32> = Vec::new();
        for x in lo.0..=hi.0 {
            for y in lo.1..=hi.1 {
                for z in lo.2..=hi.2 {
                    near.extend(self.grid.get(&(x, y, z)).into_iter().flatten().filter(|&&i| {
                        let c = closest(&self.tris[i as usize], p);
                        (0..3).map(|k| (p[k] - c[k]).powi(2)).sum::<f32>() < r * r
                    }));
                }
            }
        }
        near.sort_unstable();
        near.dedup();
        near.into_iter().map(|i| self.tris[i as usize]).collect()
    }
}

/// The point of triangle `t` nearest to `p` (Ericson, Real-Time Collision
/// Detection, 5.1.5).
pub fn closest(t: &Tri, p: [f32; 3]) -> [f32; 3] {
    let sub = |p: [f32; 3], q: [f32; 3]| [p[0] - q[0], p[1] - q[1], p[2] - q[2]];
    let dot = |p: [f32; 3], q: [f32; 3]| p[0] * q[0] + p[1] * q[1] + p[2] * q[2];
    let at = |o: [f32; 3], d: [f32; 3], k: f32| [o[0] + d[0] * k, o[1] + d[1] * k, o[2] + d[2] * k];
    let [a, b, c] = *t;
    let (ab, ac, ap) = (sub(b, a), sub(c, a), sub(p, a));
    let (d1, d2) = (dot(ab, ap), dot(ac, ap));
    if d1 <= 0.0 && d2 <= 0.0 {
        return a;
    }
    let bp = sub(p, b);
    let (d3, d4) = (dot(ab, bp), dot(ac, bp));
    if d3 >= 0.0 && d4 <= d3 {
        return b;
    }
    let vc = d1 * d4 - d3 * d2;
    if vc <= 0.0 && d1 >= 0.0 && d3 <= 0.0 {
        return at(a, ab, d1 / (d1 - d3).max(1e-12));
    }
    let cp = sub(p, c);
    let (d5, d6) = (dot(ab, cp), dot(ac, cp));
    if d6 >= 0.0 && d5 <= d6 {
        return c;
    }
    let vb = d5 * d2 - d1 * d6;
    if vb <= 0.0 && d2 >= 0.0 && d6 <= 0.0 {
        return at(a, ac, d2 / (d2 - d6).max(1e-12));
    }
    let va = d3 * d6 - d5 * d4;
    if va <= 0.0 && d4 - d3 >= 0.0 && d5 - d6 >= 0.0 {
        return at(b, sub(c, b), (d4 - d3) / ((d4 - d3) + (d5 - d6)).max(1e-12));
    }
    let n = (va + vb + vc).max(1e-12);
    at(at(a, ab, vb / n), ac, vc / n)
}

/// Möller–Trumbore: where along `a + t d` the ray meets the triangle.
fn hit(t: &Tri, a: [f32; 3], d: [f32; 3]) -> Option<f32> {
    let sub = |p: [f32; 3], q: [f32; 3]| [p[0] - q[0], p[1] - q[1], p[2] - q[2]];
    let cross = |p: [f32; 3], q: [f32; 3]| [p[1] * q[2] - p[2] * q[1], p[2] * q[0] - p[0] * q[2], p[0] * q[1] - p[1] * q[0]];
    let dot = |p: [f32; 3], q: [f32; 3]| p[0] * q[0] + p[1] * q[1] + p[2] * q[2];
    let (e1, e2) = (sub(t[1], t[0]), sub(t[2], t[0]));
    let h = cross(d, e2);
    let det = dot(e1, h);
    if det.abs() < 1e-9 {
        return None;
    }
    let f = 1.0 / det;
    let s = sub(a, t[0]);
    let u = f * dot(s, h);
    if !(0.0..=1.0).contains(&u) {
        return None;
    }
    let q = cross(s, e1);
    let v = f * dot(d, q);
    if v < 0.0 || u + v > 1.0 {
        return None;
    }
    Some(f * dot(e2, q))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_map_has_walls() {
        for l in [LEVEL_DYSON, LEVEL_COMBUSTION, LEVEL_FISSION, LEVEL_GAUSS] {
            assert!(of(l).expect("a combat map").triangles() > 50_000);
        }
        assert!(of(0).is_none());
    }

    /// The christmas lobby is the map's whole main room and both stock wings.
    #[test]
    fn the_christmas_lobby_has_its_room_and_the_wings() {
        let (w, stock) = (christmas(), of(super::super::msg::LEVEL_SOCIAL).expect("lobby"));
        assert_eq!(w.triangles(), 369_379);
        for (k, (lo, hi)) in [(-59.78, 78.75), (-9.74, 12.54), (-79.61, 22.61)].into_iter().enumerate() {
            assert!((w.lo[k] - lo).abs() < 0.01 && (w.hi[k] - hi).abs() < 0.01, "axis {k}: {} to {}", w.lo[k], w.hi[k]);
        }
        // The wings (beyond the main room) are the stock lobby's.
        let wing = |w: &Walls| w.tris.iter().filter(|t| t.iter().all(|v| v[0] < -34.0 || v[0] > 35.0 || v[2] < -39.0)).filter(|t| t.iter().all(|v| v[2] < 23.0)).count();
        assert_eq!(wing(w), wing(stock));
        assert!(wing(w) > 20_000);
    }

    #[test]
    fn a_triangle_between_blocks_and_one_behind_does_not() {
        let tri = [[0.0, -1.0, -1.0], [0.0, 1.0, -1.0], [0.0, 0.0, 2.0]];
        let mut w = Walls { tris: vec![tri], grid: HashMap::new(), lo: [f32::MIN; 3], hi: [f32::MAX; 3] };
        w.grid.insert((0, 0, 0), vec![0]);
        w.grid.insert((-1, 0, 0), vec![0]);
        w.grid.insert((-1, -1, -1), vec![0]);
        w.grid.insert((0, -1, -1), vec![0]);
        w.grid.insert((0, 0, -1), vec![0]);
        w.grid.insert((-1, 0, -1), vec![0]);
        assert!(w.blocked([-1.0, 0.0, 0.0], [1.0, 0.0, 0.0], 0.1));
        assert!(!w.blocked([-1.0, 0.0, 0.0], [-0.5, 0.0, 0.0], 0.1), "stops short");
        assert!(!w.blocked([0.0, 0.0, 0.0], [1.0, 0.0, 0.0], 0.1), "on the surface itself");
    }

    /// Players can't pass through solid walls: their recorded paths (the user's
    /// Combustion match, 2026-11-19) should almost never cross the mesh. A
    /// mirrored or shifted mesh crosses all the time. Needs the capture.
    #[test]
    #[ignore]
    fn recorded_paths_stay_out_of_the_walls() {
        let Ok(csv) = std::fs::read_to_string("captures/netrec-20261119_200601_5640/msgs.csv") else { return };
        let w = of(LEVEL_COMBUSTION).expect("walls");
        let field = |d: &[u8], bit: usize| {
            let mut v = 0u32;
            for k in 0..19 {
                let i = bit + k;
                v |= u32::from((d[i >> 3] >> (i & 7)) & 1) << k;
            }
            (v as i32 - 250_000) as f32 / 1000.0
        };
        let (mut last, mut moves, mut crossed): (Option<[f32; 3]>, u32, u32) = (None, 0, 0);
        for line in csv.lines() {
            let c: Vec<&str> = line.split(',').collect();
            if c.len() < 8 || c[0] != "c2s" || c[6] != "64" || !c[4].contains("Physics") {
                continue;
            }
            let t: f32 = c[1].parse().unwrap_or(0.0);
            if !(380.0..1190.0).contains(&t) {
                continue;
            }
            let d: Vec<u8> = (0..c[7].len() / 2).map(|i| u8::from_str_radix(&c[7][2 * i..2 * i + 2], 16).unwrap_or(0)).collect();
            if d.len() != 64 || d[4..8] != [0x8e, 0xc2, 0x1d, 0x00] {
                continue;
            }
            let p = [field(&d, 267), field(&d, 286), field(&d, 305)];
            if let Some(l) = last {
                let step = ((p[0] - l[0]).powi(2) + (p[1] - l[1]).powi(2) + (p[2] - l[2]).powi(2)).sqrt();
                if step > 0.05 && step < 1.0 {
                    moves += 1;
                    if w.blocked(l, p, 0.0) {
                        crossed += 1;
                    }
                }
            }
            last = Some(p);
        }
        println!("{moves} moves, {crossed} through a wall");
        assert!(moves > 1000 && crossed * 100 < moves, "{crossed} of {moves}");
    }
}

#[cfg(test)]
mod orientation_probe {
    /// Real players' paths (a NetRecorder `msgs.csv`, `PROBE_CSV`) against
    /// `PROBE_LEVEL`'s walls (`xmas`: the christmas lobby's) as they are, mirrored and turned: the right
    /// orientation is the one the paths almost never cross.
    #[test]
    #[ignore]
    fn paths_against_turned_walls() {
        let csv = std::fs::read_to_string(std::env::var("PROBE_CSV").expect("PROBE_CSV")).expect("csv");
        let level = std::env::var("PROBE_LEVEL").expect("PROBE_LEVEL");
        let w = if level == "xmas" { super::christmas() } else { super::of(u64::from_str_radix(level.trim_start_matches("0x"), 16).expect("level")).expect("walls") };
        let field = |d: &[u8], bit: usize| {
            let mut v = 0u32;
            for k in 0..19 {
                let i = bit + k;
                v |= u32::from((d[i >> 3] >> (i & 7)) & 1) << k;
            }
            (v as i32 - 250_000) as f32 / 1000.0
        };
        let mut last: std::collections::HashMap<String, [f32; 3]> = Default::default();
        let mut segs = Vec::new();
        for line in csv.lines() {
            let c: Vec<&str> = line.split(',').collect();
            // A server's recording has the bodies coming in, a client's going out too.
            if c.len() < 8 || c[6] != "64" || !c[4].contains("Physics") {
                continue;
            }
            let d: Vec<u8> = (0..c[7].len() / 2).map(|i| u8::from_str_radix(&c[7][2 * i..2 * i + 2], 16).unwrap_or(0)).collect();
            if d.len() != 64 || d[4..8] != [0x8e, 0xc2, 0x1d, 0x00] {
                continue;
            }
            let p = [field(&d, 267), field(&d, 286), field(&d, 305)];
            let who = format!("{}{}{:?}", c[0], c.get(8).copied().unwrap_or(""), &d[..4]);
            if let Some(l) = last.insert(who, p) {
                let step = ((p[0] - l[0]).powi(2) + (p[1] - l[1]).powi(2) + (p[2] - l[2]).powi(2)).sqrt();
                if step > 0.05 && step < 1.0 {
                    segs.push((l, p));
                }
            }
        }
        let turns: [(&str, fn([f32; 3]) -> [f32; 3]); 9] = [
            ("z up", |p| [p[0], -p[2], p[1]]),
            ("z up -y", |p| [p[0], p[2], -p[1]]),
            ("swap yz", |p| [p[0], p[2], p[1]]),
            ("as is", |p| p),
            ("mirror x", |p| [-p[0], p[1], p[2]]),
            ("mirror z", |p| [p[0], p[1], -p[2]]),
            ("turn 180", |p| [-p[0], p[1], -p[2]]),
            ("turn 90", |p| [p[2], p[1], -p[0]]),
            ("turn 270", |p| [-p[2], p[1], p[0]]),
        ];
        for (name, f) in turns {
            let n = segs.iter().filter(|(a, b)| w.blocked(f(*a), f(*b), 0.0)).count();
            println!("{level:>16} {name:9} {n:6} of {} moves through a wall", segs.len());
        }
    }
}
