//! World model: floors, walls, zones; collision, path finding and zone detection.
//! Tile centres sit at odd multiples of G; tile pitch T = 2G. Walls are tile-edge segments.
use crate::mapobj::{Kind, MapObj, SetObj};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

pub const G: f32 = 105.468_75;
pub const T: f32 = 2.0 * G;
pub const N: u8 = 1;
pub const E: u8 = 2;
pub const S: u8 = 4;
pub const W: u8 = 8;
/// Zone half-extent = ZK x stored size, centred on x,y (fitted on the recording, docs/FINDINGS.md).
pub const ZK: f32 = 1.1;
/// Half the avatar's width: how far it stays from walls and from where the floor ends.
const MARGIN: f32 = 28.0;
const DIRS: [(i32, i32); 8] = [(-1, -1), (-1, 0), (-1, 1), (0, -1), (0, 1), (1, -1), (1, 0), (1, 1)];

#[derive(Clone, Debug)]
pub struct Zone {
    pub id: String,
    pub x: f32,
    pub y: f32,
    pub sx: f32,
    pub sy: f32,
    pub meeting: bool,
    pub name: Option<String>,
}

#[derive(Default)]
pub struct World {
    objects: HashMap<String, MapObj>,
    pub floors: HashSet<(i32, i32)>,
    pub walls: HashMap<(i32, i32), u8>,
    pub soft: HashMap<(i32, i32), u8>,
    pub zones: Vec<Zone>,
    dirty: bool,
    /// Counts the rebuilds that changed something, so a frontend can tell the map changed since it last looked.
    pub generation: u64,
}

pub fn tile(v: f32) -> i32 {
    (v / T).floor() as i32
}

/// Walls that do not block walking: "NoCollider" variants and flat borders (<= 0.15 m).
/// The catalog has no collider flag; unknown wall ids block.
fn wall_table() -> &'static HashMap<String, (String, String)> {
    use std::sync::OnceLock;
    static TABLE: OnceLock<HashMap<String, (String, String)>> = OnceLock::new();
    TABLE.get_or_init(|| {
        let raw: serde_json::Value = serde_json::from_str(include_str!("../data/walls.json")).unwrap_or_default();
        raw.as_object()
            .map(|m| {
                m.iter()
                    .map(|(k, v)| {
                        let s = |f: &str| v.get(f).and_then(|x| x.as_str()).unwrap_or("").to_string();
                        (k.clone(), (s("name"), s("height")))
                    })
                    .collect()
            })
            .unwrap_or_default()
    })
}

pub fn wall_blocks(asset_id: &str) -> bool {
    let Some((name, height)) = wall_table().get(asset_id) else { return true };
    if name.to_lowercase().replace(' ', "").contains("nocollider") {
        return false;
    }
    let h: String = height.chars().take_while(|c| c.is_ascii_digit() || *c == '.').collect();
    !h.parse::<f32>().map_or(false, |h| h <= 0.15)
}

impl World {
    pub fn apply(&mut self, o: SetObj) {
        match o.data {
            Some(d) => self.objects.insert(o.id, d),
            None => self.objects.remove(&o.id),
        };
        self.dirty = true;
    }

    /// Recompute the derived tile sets after a batch of object changes. Returns true if anything changed.
    pub fn rebuild_if_dirty(&mut self) -> bool {
        if !self.dirty {
            return false;
        }
        self.dirty = false;
        self.generation += 1;
        self.floors.clear();
        self.walls.clear();
        self.soft.clear();
        self.zones.clear();
        for (id, o) in &self.objects {
            let key = (tile(o.x), tile(o.y));
            match o.kind {
                Kind::Floor => {
                    self.floors.insert(key);
                }
                Kind::Wall => {
                    let bit = match o.orientation {
                        0 => N,
                        2 => E,
                        4 => S,
                        6 => W,
                        _ => 0,
                    };
                    let m = if wall_blocks(&o.asset_id) { &mut self.walls } else { &mut self.soft };
                    *m.entry(key).or_insert(0) |= bit;
                }
                Kind::Zone => self.zones.push(Zone {
                    id: id.clone(),
                    x: o.x,
                    y: o.y,
                    sx: o.sx,
                    sy: o.sy,
                    meeting: o.interaction.as_deref() == Some("meeting"),
                    name: o.meeting_name.clone(),
                }),
                Kind::Asset => {} // furniture and decor: not drawn
            }
        }
        self.zones.sort_by(|a, b| a.id.cmp(&b.id));
        true
    }

    fn wall(&self, i: i32, j: i32) -> u8 {
        self.walls.get(&(i, j)).copied().unwrap_or(0)
    }

    /// How far a point is from the nearest obstacle (a solid wall, or where the floor ends), up to MARGIN; negative off
    /// the floor. Counts the walls that only touch a corner of the tile too: the avatar has a width, so it may not
    /// brush past the end of one.
    fn clearance(&self, x: f32, y: f32) -> f32 {
        let (i, j) = (tile(x), tile(y));
        if !self.floors.contains(&(i, j)) {
            return -1.0;
        }
        let (u, v) = (x - i as f32 * T, y - j as f32 * T);
        // distance to the tile's side in that direction
        let side = |p: f32, d: i32| match d {
            -1 => p,
            1 => T - p,
            _ => 0.0,
        };
        let mut c = MARGIN;
        for (di, dj) in DIRS {
            let d = side(u, di).max(side(v, dj));
            if d < c && !self.can_step(i, j, di, dj) {
                c = d;
            }
        }
        c
    }

    /// True if a point may not be occupied: off the floor, or within MARGIN of an obstacle.
    pub fn blocked(&self, x: f32, y: f32) -> bool {
        self.clearance(x, y) < MARGIN
    }

    /// Off the floor altogether.
    pub fn void(&self, x: f32, y: f32) -> bool {
        !self.floors.contains(&(tile(x), tile(y)))
    }

    /// A sub-step along one axis is fine if it ends clear of obstacles. From a spot already too close to one (the
    /// server put us there) it may also lead away from it, but not through a wall.
    fn may_move(&self, from: (f32, f32), to: (f32, f32)) -> bool {
        let (a, b) = ((tile(from.0), tile(from.1)), (tile(to.0), tile(to.1)));
        if a != b && !self.can_step(a.0, a.1, b.0 - a.0, b.1 - a.1) {
            return false;
        }
        let c = self.clearance(to.0, to.1);
        c >= MARGIN || (c >= 0.0 && c >= self.clearance(from.0, from.1))
    }

    /// Move by (dx, dy) in small sub-steps, sliding along obstacles axis by axis.
    pub fn step(&self, pos: (f32, f32), dx: f32, dy: f32) -> (f32, f32) {
        let n = ((dx.hypot(dy) / 8.0).ceil() as i32).max(1);
        let (mut x, mut y) = pos;
        for _ in 0..n {
            if self.may_move((x, y), (x + dx / n as f32, y)) {
                x += dx / n as f32;
            }
            if self.may_move((x, y), (x, y + dy / n as f32)) {
                y += dy / n as f32;
            }
        }
        (x, y)
    }

    /// Is the way to a neighbouring tile open? Diagonally only if no wall touches the corner the way goes through and
    /// all four tiles around it are floor: two walls that meet there leave no gap.
    fn can_step(&self, i: i32, j: i32, di: i32, dj: i32) -> bool {
        let (ni, nj) = (i + di, j + dj);
        if !self.floors.contains(&(ni, nj)) {
            return false;
        }
        let (out, back) = match (di, dj) {
            (0, -1) => (N, S),
            (1, 0) => (E, W),
            (0, 1) => (S, N),
            (-1, 0) => (W, E),
            _ => {
                return self.can_step(i, j, di, 0) && self.can_step(i, j, 0, dj) && self.can_step(ni, j, 0, dj) && self.can_step(i, nj, di, 0);
            }
        };
        self.wall(i, j) & out == 0 && self.wall(ni, nj) & back == 0
    }

    fn tile_path(&self, start: (i32, i32), goal: (i32, i32)) -> Option<Vec<(i32, i32)>> {
        let h = |p: (i32, i32)| (((p.0 - goal.0) as f32).hypot((p.1 - goal.1) as f32) * 1000.0) as u32;
        let mut open = BinaryHeap::new();
        let mut g: HashMap<(i32, i32), u32> = HashMap::from([(start, 0)]);
        let mut from: HashMap<(i32, i32), (i32, i32)> = HashMap::new();
        open.push(Reverse((h(start), start)));
        let mut guard = 0;
        while let Some(Reverse((_, cur))) = open.pop() {
            guard += 1;
            if guard > 40_000 {
                return None;
            }
            if cur == goal {
                let mut out = vec![cur];
                let mut k = cur;
                while let Some(&p) = from.get(&k) {
                    out.push(p);
                    k = p;
                }
                out.reverse();
                return Some(out);
            }
            for (di, dj) in DIRS {
                if !self.can_step(cur.0, cur.1, di, dj) {
                    continue;
                }
                let nxt = (cur.0 + di, cur.1 + dj);
                let cost = g[&cur] + (((di * di + dj * dj) as f32).sqrt() * 1000.0) as u32;
                if cost < g.get(&nxt).copied().unwrap_or(u32::MAX) {
                    g.insert(nxt, cost);
                    from.insert(nxt, cur);
                    open.push(Reverse((cost + h(nxt), nxt)));
                }
            }
        }
        None
    }

    /// The centre of the tile closest to `from` on foot for which `ok` says yes.
    pub fn nearest(&self, from: (f32, f32), ok: impl Fn((f32, f32)) -> bool) -> Option<(f32, f32)> {
        let start = (tile(from.0), tile(from.1));
        let mut open = BinaryHeap::from([Reverse((0u32, start))]);
        let mut seen = HashSet::new();
        while let Some(Reverse((cost, cur))) = open.pop() {
            if !seen.insert(cur) {
                continue;
            }
            let centre = ((cur.0 as f32 + 0.5) * T, (cur.1 as f32 + 0.5) * T);
            if self.floors.contains(&cur) && ok(centre) {
                return Some(centre);
            }
            for (di, dj) in DIRS {
                let nxt = (cur.0 + di, cur.1 + dj);
                if !seen.contains(&nxt) && self.can_step(cur.0, cur.1, di, dj) {
                    open.push(Reverse((cost + if di != 0 && dj != 0 { 1414 } else { 1000 }, nxt)));
                }
            }
        }
        None
    }

    fn clear(&self, a: (f32, f32), b: (f32, f32)) -> bool {
        let n = ((b.0 - a.0).hypot(b.1 - a.1) / 10.0).ceil() as i32;
        (1..=n).all(|k| {
            let t = k as f32 / n as f32;
            !self.blocked(a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t)
        })
    }

    /// A* over tiles, then string pulling so the route is a few straight segments.
    /// Returns the waypoints and the (possibly adjusted) goal.
    pub fn find_path(&self, from: (f32, f32), goal: (f32, f32)) -> Option<(Vec<(f32, f32)>, (f32, f32))> {
        let gt = (tile(goal.0), tile(goal.1));
        if !self.floors.contains(&gt) {
            return None;
        }
        let goal = if self.blocked(goal.0, goal.1) {
            ((gt.0 as f32 + 0.5) * T, (gt.1 as f32 + 0.5) * T)
        } else {
            goal
        };
        let tiles = self.tile_path((tile(from.0), tile(from.1)), gt)?;
        // every tile's centre, the first and last included: from any spot in a tile the way to its centre is free, so
        // each leg can be walked even where no shortcut is
        let mut pts: Vec<(f32, f32)> = tiles.iter().map(|&(i, j)| ((i as f32 + 0.5) * T, (j as f32 + 0.5) * T)).collect();
        pts.push(goal);
        let (mut out, mut a, mut idx) = (Vec::new(), from, 0usize);
        while idx < pts.len() {
            let far = (idx + 1..pts.len()).rev().find(|&k| self.clear(a, pts[k])).unwrap_or(idx);
            out.push(pts[far]);
            a = pts[far];
            idx = far + 1;
        }
        Some((out, goal))
    }

    pub fn zone_at(&self, x: f32, y: f32) -> Option<&Zone> {
        let mut best: Option<(&Zone, f32)> = None;
        for z in self.zones.iter().filter(|z| z.meeting) {
            let (dx, dy) = ((x - z.x).abs() / (z.sx * ZK), (y - z.y).abs() / (z.sy * ZK));
            let d = dx.max(dy);
            if d <= 1.0 && best.map_or(true, |(_, bd)| d < bd) {
                best = Some((z, d));
            }
        }
        best.map(|(z, _)| z)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(i: i32, j: i32) -> (f32, f32) {
        ((i as f32 + 0.5) * T, (j as f32 + 0.5) * T)
    }

    fn floor(n: i32) -> World {
        World { floors: (0..n).flat_map(|i| (0..n).map(move |j| (i, j))).collect(), ..World::default() }
    }

    /// Walk a route the way `State::update` does, at 60 fps or so; true if it ends at the goal.
    fn walk(w: &World, from: (f32, f32), path: &[(f32, f32)]) -> bool {
        let mut p = from;
        for &(x, y) in path {
            let mut slow = 0;
            while (x - p.0).hypot(y - p.1) >= 12.0 {
                let l = (x - p.0).hypot(y - p.1);
                let len = l.min(13.0);
                let q = w.step(p, (x - p.0) / l * len, (y - p.1) / l * len);
                slow = if (q.0 - p.0).hypot(q.1 - p.1) < len * 0.2 { slow + 1 } else { 0 };
                if slow > 25 {
                    return false;
                }
                p = q;
            }
        }
        true
    }

    #[test]
    fn no_way_through_the_corner_where_two_walls_meet() {
        // tile (2,2) has a wall on its north and west side; they meet in its corner, towards (1,1)
        let mut w = floor(5);
        w.walls.insert((2, 2), N | W);
        assert!(!w.can_step(1, 1, 1, 1) && !w.can_step(2, 2, -1, -1));
        let (path, _) = w.find_path(c(1, 1), c(2, 2)).unwrap();
        assert!(path.len() > 1, "around the walls, not through the corner: {path:?}");
        assert!(walk(&w, c(1, 1), &path));
        // the same corner, with the walls of the tiles on the other side
        let mut w = floor(5);
        w.walls.insert((2, 1), S);
        w.walls.insert((1, 2), E);
        assert!(!w.can_step(1, 1, 1, 1));
        // floor tiles that only touch at a corner are not connected either
        let mut w = floor(2);
        w.floors.remove(&(0, 1));
        w.floors.remove(&(1, 0));
        assert!(w.find_path(c(0, 0), c(1, 1)).is_none());
    }

    #[test]
    fn keeps_its_width_from_the_end_of_a_wall() {
        // a wall between (1,1) and (2,1) that ends at the corner (2T, 2T)
        let mut w = floor(5);
        w.walls.insert((1, 1), E);
        assert!(w.blocked(2.0 * T - 5.0, 2.0 * T + 5.0), "just below the wall's end");
        assert!(!w.blocked(2.0 * T, 2.0 * T + MARGIN + 1.0));
    }

    #[test]
    fn walks_out_of_a_spot_too_close_to_a_wall_but_not_through_it() {
        let mut w = floor(5);
        w.walls.insert((1, 1), E);
        let at = (2.0 * T - 3.0, 1.5 * T);
        assert!(w.blocked(at.0, at.1));
        assert_eq!(w.step(at, 50.0, 0.0), at);
        assert!(w.step(at, -50.0, 0.0).0 < at.0 - 40.0);
    }

    #[test]
    fn every_route_can_be_walked() {
        // a fixed pseudo-random mess of walls and holes, from and to anywhere in the tiles
        let mut seed = 7u32;
        let mut rnd = |n: u32| {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            (seed >> 16) % n
        };
        let mut walked = 0;
        for _ in 0..200 {
            let mut w = floor(9);
            for _ in 0..22 {
                w.walls.insert((rnd(9) as i32, rnd(9) as i32), [N, E, S, W, N | W, S | E][rnd(6) as usize]);
            }
            for _ in 0..5 {
                w.floors.remove(&(rnd(9) as i32, rnd(9) as i32));
            }
            for _ in 0..20 {
                let mut at = || (rnd((9.0 * T) as u32) as f32, rnd((9.0 * T) as u32) as f32);
                let (from, to) = (at(), at());
                if w.void(from.0, from.1) {
                    continue;
                }
                if let Some((path, _)) = w.find_path(from, to) {
                    assert!(walk(&w, from, &path), "stuck from {from:?} to {to:?} along {path:?}, walls {:?}", w.walls);
                    walked += 1;
                }
            }
        }
        assert!(walked > 1000, "{walked}");
    }
}
