// Empire - A multi-player, client/server Internet based war game.
// Copyright (C) 1986-2021, Dave Pare, Jeff Bailey, Thomas Ruschak,
//               Ken Stevens, Steve McClure, Markus Armbruster
// Copyright (C) 2024-2026, Dave Nye
//
// Empire is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// See files COPYING and CREDITS in the root of the source tree for
// related information and legal notices.
//
// Ported from: src/lib/subs/pathfind.c
// Known contributors to the original:
//    Dave Pare, 1989

// BFS pathfinder on the Empire toroidal hex grid.
//
// The Empire map is a toroidal hex grid where neighbors are reached
// via the six direction offsets (DIR_FIRST..=DIR_LAST) from geo.rs.
//
// This module provides `find_path`, which performs a BFS from source to
// destination and returns the sequence of direction indices (1-6 matching
// DIR_UR..=DIR_UL) that form the shortest passable path.

use std::collections::{HashMap, VecDeque};
use empire_types::coords::Coord;
use super::geo::{DIROFF, DIR_FIRST, DIR_LAST, x_norm, y_norm};

/// Find the shortest path from `(sx, sy)` to `(dx, dy)` on the toroidal hex
/// grid, returning the sequence of direction indices (1–6) corresponding to
/// `DIR_UR..=DIR_UL` in geo.rs.
///
/// The `passable` closure returns `true` for sectors the moving unit can enter.
/// The source sector is never checked for passability; the destination is.
///
/// Returns an empty `Vec` if no path exists.
pub fn find_path(
    sx: Coord,
    sy: Coord,
    dx: Coord,
    dy: Coord,
    world_x: i32,
    world_y: i32,
    passable: impl Fn(Coord, Coord) -> bool,
) -> Vec<u8> {
    // Trivial case: already at destination
    if sx == dx && sy == dy {
        return Vec::new();
    }

    // BFS state: map from (x, y) -> (direction taken to arrive here, parent coords)
    // We pack (x, y) as a single i32 key for efficiency.
    let pack = |x: Coord, y: Coord| -> i32 { (x as i32) * 10_000 + (y as i32) };

    let src_key = pack(sx, sy);
    let dst_key = pack(dx, dy);

    // parent[(x,y)] = (prev_x, prev_y, dir_index that moved from prev to (x,y))
    let mut parent: HashMap<i32, (Coord, Coord, u8)> = HashMap::new();
    let mut queue: VecDeque<(Coord, Coord)> = VecDeque::new();

    parent.insert(src_key, (sx, sy, 0)); // sentinel — source has no parent
    queue.push_back((sx, sy));

    while let Some((cx, cy)) = queue.pop_front() {
        if pack(cx, cy) == dst_key {
            // Reconstruct path by walking parent chain from dst back to src
            let mut path: Vec<u8> = Vec::new();
            let mut cur_key = dst_key;
            loop {
                let &(px, py, dir) = parent.get(&cur_key).expect("BFS parent invariant");
                if pack(px, py) == src_key && dir == 0 {
                    break; // reached the source sentinel
                }
                path.push(dir);
                cur_key = pack(px, py);
                if cur_key == src_key {
                    break;
                }
            }
            path.reverse();
            return path;
        }

        for dir_idx in DIR_FIRST..=DIR_LAST {
            let (ddx, ddy) = DIROFF[dir_idx];
            let nx = x_norm(cx + ddx, world_x);
            let ny = y_norm(cy + ddy, world_y);
            let nk = pack(nx, ny);

            if parent.contains_key(&nk) {
                continue; // already visited
            }
            if !passable(nx, ny) {
                continue;
            }

            parent.insert(nk, (cx, cy, dir_idx as u8));
            queue.push_back((nx, ny));
        }
    }

    // No path found
    Vec::new()
}

/// A cost that can live in a binary heap: total order over finite doubles.
#[derive(Clone, Copy, PartialEq)]
struct Cost(f64);
impl Eq for Cost {}
impl PartialOrd for Cost {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}
impl std::cmp::Ord for Cost {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.0.partial_cmp(&other.0).unwrap_or(std::cmp::Ordering::Equal)
    }
}

/// Find the *cheapest* path rather than the shortest one, using Dijkstra over
/// per-sector movement costs.
///
/// `cost` returns the mobility price of entering a sector, or `None` when the
/// sector cannot be entered (impassable, unexplored, enemy ground).  Because
/// roads and rails lower that price, this prefers a longer route over good
/// ground to a shorter one over mountains — which BFS could never do.
///
/// Returns the direction indices, or an empty `Vec` if no path exists.
pub fn find_path_costed(
    sx: Coord,
    sy: Coord,
    dx: Coord,
    dy: Coord,
    world_x: i32,
    world_y: i32,
    cost: impl Fn(Coord, Coord) -> Option<f64>,
) -> Vec<u8> {
    use std::collections::BinaryHeap;

    if sx == dx && sy == dy {
        return Vec::new();
    }

    let pack = |x: Coord, y: Coord| -> i64 { ((x as i64) << 32) | (y as u32 as i64) };
    let src = pack(sx, sy);
    let dst = pack(dx, dy);

    let mut best: HashMap<i64, f64> = HashMap::new();
    let mut parent: HashMap<i64, (i64, u8)> = HashMap::new();
    // Reverse so the BinaryHeap (a max-heap) pops the cheapest frontier first.
    let mut frontier: BinaryHeap<std::cmp::Reverse<(Cost, i64)>> = BinaryHeap::new();

    best.insert(src, 0.0);
    frontier.push(std::cmp::Reverse((Cost(0.0), src)));

    while let Some(std::cmp::Reverse((Cost(c), cur))) = frontier.pop() {
        if cur == dst {
            break;
        }
        if c > *best.get(&cur).unwrap_or(&f64::INFINITY) {
            continue; // stale queue entry
        }
        let (cx, cy) = ((cur >> 32) as Coord, (cur as u32) as Coord);

        for dir in DIR_FIRST..=DIR_LAST {
            let (ddx, ddy) = DIROFF[dir];
            let nx = x_norm(cx + ddx, world_x);
            let ny = y_norm(cy + ddy, world_y);
            let nk = pack(nx, ny);

            let Some(step) = cost(nx, ny) else { continue };
            if step < 0.0 {
                continue; // sector_mcost's "impassable" sentinel
            }
            let total = c + step;
            if total < *best.get(&nk).unwrap_or(&f64::INFINITY) {
                best.insert(nk, total);
                parent.insert(nk, (cur, dir as u8));
                frontier.push(std::cmp::Reverse((Cost(total), nk)));
            }
        }
    }

    if !best.contains_key(&dst) {
        return Vec::new();
    }

    let mut path: Vec<u8> = Vec::new();
    let mut cur = dst;
    while cur != src {
        let &(prev, dir) = parent.get(&cur).expect("Dijkstra parent invariant");
        path.push(dir);
        cur = prev;
    }
    path.reverse();
    path
}

#[cfg(test)]
mod tests {
    use super::*;

    // Tiny 8x8 open ocean world — everything passable.
    fn open(_x: Coord, _y: Coord) -> bool { true }

    #[test]
    fn trivial_same_sector() {
        let path = find_path(0, 0, 0, 0, 64, 32, open);
        assert!(path.is_empty());
    }

    #[test]
    fn single_step_ur() {
        // DIR_UR = index 1, offset (1, -1) → from (0,0) goes to (1, 31) on 64x32 world
        let path = find_path(0, 0, 1, 31, 64, 32, open);
        assert_eq!(path.len(), 1);
        assert_eq!(path[0], 1); // DIR_UR
    }

    #[test]
    fn blocked_path_returns_empty() {
        // Block all neighbors of source
        let blocked = |x: Coord, y: Coord| -> bool { x == 0 && y == 0 };
        let path = find_path(0, 0, 2, 0, 64, 32, blocked);
        assert!(path.is_empty());
    }

    /// Walk a direction list and total the per-sector cost, so tests can
    /// compare routes without hard-coding hex geometry.
    fn total_cost(dirs: &[u8], sx: Coord, sy: Coord, wx: i32, wy: i32,
                  cost: impl Fn(Coord, Coord) -> Option<f64>) -> f64 {
        let (mut x, mut y) = (sx, sy);
        let mut sum = 0.0;
        for &d in dirs {
            let (dx, dy) = DIROFF[d as usize];
            x = x_norm(x + dx, wx);
            y = y_norm(y + dy, wy);
            sum += cost(x, y).unwrap_or(f64::INFINITY);
        }
        sum
    }

    #[test]
    fn costed_prefers_cheap_ground_over_short_distance() {
        // The y=0 row is mountainous; everything else is open plains.  A route
        // that steps off the row must beat one that grinds along it.
        let wx = 64;
        let wy = 32;
        let cost = |x: Coord, y: Coord| -> Option<f64> {
            if y == 0 && x != 0 && x != 16 { Some(2.4) } else { Some(0.4) }
        };

        let straight = find_path(0, 0, 16, 0, wx, wy, |_, _| true);
        let cheap = find_path_costed(0, 0, 16, 0, wx, wy, cost);

        assert!(!cheap.is_empty());
        let c_bfs = total_cost(&straight, 0, 0, wx, wy, cost);
        let c_dij = total_cost(&cheap, 0, 0, wx, wy, cost);
        assert!(c_dij < c_bfs, "costed {c_dij} should beat shortest-hop {c_bfs}");

        // With uniform costs there is nothing to optimise: same hop count.
        let flat = find_path_costed(0, 0, 16, 0, wx, wy, |_, _| Some(1.0));
        assert_eq!(flat.len(), straight.len());
    }

    #[test]
    fn costed_treats_negative_cost_as_impassable() {
        // sector_mcost returns -1.0 for ground a unit cannot enter; passing it
        // straight through must block the route just like None does.
        let walled = find_path_costed(0, 0, 1, 0, 3, 3, |x, y| {
            if x == 1 && y == 0 { Some(-1.0) } else { Some(1.0) }
        });
        let none = find_path_costed(0, 0, 1, 0, 3, 3, |x, y| {
            if x == 1 && y == 0 { None } else { Some(1.0) }
        });
        assert_eq!(walled, none);

        // On a tiny world with that one neighbour blocked and no way round,
        // there is genuinely no path.
        let stuck = find_path_costed(0, 0, 1, 0, 2, 1, |_, _| Some(-1.0));
        assert!(stuck.is_empty());
    }

    #[test]
    fn costed_returns_empty_when_nothing_is_passable() {
        let p = find_path_costed(0, 0, 3, 3, 64, 32, |_, _| None);
        assert!(p.is_empty());
    }

    #[test]
    fn costed_matches_bfs_on_uniform_cost() {
        let open = |x: Coord, y: Coord| -> Option<f64> {
            if x == 5 && y == 5 { None } else { Some(1.0) }
        };
        let a = find_path_costed(0, 0, 4, 2, 64, 32, open);
        let b = find_path(0, 0, 4, 2, 64, 32, |x, y| !(x == 5 && y == 5));
        assert_eq!(a.len(), b.len());
    }
}
