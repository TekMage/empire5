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
// Ported from: src/lib/subs/supply.c
// Known contributors to the original:
//    Dave Pare, 1986
//    Steve McClure, 1997-2000
//    Markus Armbruster, 2004-2021

// Supply: a ship or land unit that needs shells (or food) draws them
// from, in order,
//   1. the sector it is in, if its owner's,
//   2. its owner's warehouses, headquarters and harbors within range,
//   3. its owner's supply ships sitting in a harbor within range,
//   4. its owner's supply units within range,
// paying the source's mobility for carrying it over land.  Range is 10
// sectors scaled by the owner's tech (about 4 at tech 0, 7 at tech 200).

use std::collections::HashMap;

use rand::Rng;

use empire_db::{land_units, nations, sectors, ships};
use empire_types::commodity::Item;
use empire_types::coords::Coord;
use empire_types::land::LandUnit;
use empire_types::land_chr::{LandChr, LandChrFlags};
use empire_types::sector::{MobType, Sector, SectorType};
use empire_types::sector_chr::{Packing, SectorChr};
use empire_types::ship::Ship;
use empire_types::ship_chr::{ShipChr, ShipChrFlags};

use crate::commands::ctx::CmdCtx;
use crate::subs::geo::{map_dist, x_norm, y_norm, DIROFF};
use crate::subs::pathfind::find_path_costed;

/// Who is asking, so it isn't asked to supply itself.
#[derive(Clone, Copy, PartialEq)]
pub enum Sink {
    Ship(i32),
    Land(i32),
}

/// Food a stock of people eats in one update.  ref: food_needed()
fn food_needed(items: &empire_types::commodity::Inventory, ctx: &CmdCtx<'_>) -> i32 {
    let people = items.get(Item::Civil) as f64 + items.get(Item::Milit) as f64 + items.get(Item::Uw) as f64;
    (people * ctx.config.rates.eatrate * ctx.etu as f64).ceil() as i32
}

/// What a supply unit keeps for itself: one shot of shells, one
/// update's food.  ref: get_minimum()
pub fn lnd_minimum(u: &LandUnit, item: Item, ctx: &CmdCtx<'_>) -> i32 {
    let Some(lc) = LandChr::for_type(u.land_type as usize) else { return 0 };
    let want = match item {
        // 4.4.1's default opt_NOFOOD: units don't eat, so need no food.
        Item::Food => 0,
        Item::Shell => lc.ammo,
        _ => 0,
    };
    want.min(lc.cargo_cap(item) as i32)
}

/// Units per pound for this sector type: warehouses pack shells and food
/// tenfold, if at least 60% efficient.  ref: i_pkg / d_pkg
fn packing(sect: &Sector, item: Item) -> f64 {
    let ware = SectorChr::for_type(sect.sector_type).pkg == Packing::Ware;
    if ware && sect.effic >= 60 && matches!(item, Item::Shell | Item::Food | Item::Petrol) {
        10.0
    } else {
        1.0
    }
}

fn roundavg(v: f64, rng: &mut impl Rng) -> i32 {
    let f = v.floor();
    f as i32 + i32::from(rng.gen::<f64>() < v - f)
}

/// Supply search state for one request: the owner's sectors (for path
/// costs) and range.
struct Net {
    cost: HashMap<(Coord, Coord), f64>,
    range: i32,
    wx: i32,
    wy: i32,
}

impl Net {
    async fn new(ctx: &CmdCtx<'_>, own: u8) -> Self {
        let sects = sectors::get_all(ctx.db).await.unwrap_or_default();
        let cost = sects
            .iter()
            .filter(|s| s.own == own)
            .filter_map(|s| {
                let c = s.mcost(MobType::Move);
                (c >= 0.0).then_some(((s.x, s.y), c))
            })
            .collect();
        let tlev = nations::get(ctx.db, own as i32).await.ok().flatten().map_or(0.0, |n| n.tech);
        let range = (10.0 * (50.0 + tlev) / (200.0 + tlev)) as i32;
        Net { cost, range, wx: ctx.world_x, wy: ctx.world_y }
    }

    /// Mobility cost of moving one pound from (sx, sy) to (dx, dy) over
    /// the owner's land, or None if there is no way.  ref: path_find()
    fn path_cost(&self, sx: Coord, sy: Coord, dx: Coord, dy: Coord) -> Option<f64> {
        if sx == dx && sy == dy {
            return Some(0.0);
        }
        // The sink may be at sea next to the coast (a ship): end the
        // path at the last land step.
        let dirs = find_path_costed(sx, sy, dx, dy, self.wx, self.wy, |x, y| {
            if x == dx && y == dy {
                return Some(0.0);
            }
            self.cost.get(&(x, y)).copied()
        });
        if dirs.is_empty() {
            return None;
        }
        let (mut x, mut y) = (sx, sy);
        let mut total = 0.0;
        for d in dirs {
            let (ddx, ddy) = DIROFF[d as usize];
            x = x_norm(x + ddx, self.wx);
            y = y_norm(y + ddy, self.wy);
            if x != dx || y != dy {
                total += self.cost.get(&(x, y)).copied().unwrap_or(0.0);
            }
        }
        Some(total)
    }

    fn near(&self, x: Coord, y: Coord, tx: Coord, ty: Coord) -> bool {
        map_dist(x, y, tx, ty, self.wx, self.wy) <= self.range
    }
}

/// Get up to `wanted` of `item` for `sink` (owned by `own`, at x, y)
/// from the supply network; returns how much it got.  Sources are
/// updated in the database; the caller adds the result to the sink.
/// ref: s_commod()
pub async fn supply_commod(
    ctx: &CmdCtx<'_>,
    own: u8,
    x: Coord,
    y: Coord,
    sink: Sink,
    item: Item,
    wanted: i32,
    rng: &mut impl Rng,
) -> i32 {
    if wanted <= 0 {
        return 0;
    }
    let mut need = wanted;
    let mut got = 0;
    let food_min = |items: &empire_types::commodity::Inventory| {
        if item == Item::Food { 1 + food_needed(items, ctx) } else { 0 }
    };

    // 1. The sector it is in.
    if let Ok(Some(mut s)) = sectors::get_at(ctx.db, x, y).await {
        if s.own == own {
            let spare = s.items.get(item) as i32 - food_min(&s.items);
            let take = spare.min(need).max(0);
            if take > 0 {
                s.items.add(item, -(take as i16));
                let _ = sectors::put(ctx.db, &s).await;
                need -= take;
                got += take;
            }
        }
    }
    if need == 0 {
        return got;
    }

    let net = Net::new(ctx, own).await;

    // 2. Warehouses, headquarters and harbors, nearest first.
    let d = |sx: Coord, sy: Coord| map_dist(sx, sy, x, y, net.wx, net.wy);
    let mut depots = sectors::get_all(ctx.db).await.unwrap_or_default();
    depots.sort_by_key(|s| d(s.x, s.y));
    for mut s in depots {
        if need == 0 {
            break;
        }
        if s.own != own || (s.x == x && s.y == y) || !net.near(s.x, s.y, x, y) || s.effic < 60 {
            continue;
        }
        if !matches!(s.sector_type, SectorType::Warehouse | SectorType::Headquarters | SectorType::Harbor) {
            continue;
        }
        let Some(mc) = net.path_cost(s.x, s.y, x, y) else { continue };
        let spare = s.items.get(item) as i32 - food_min(&s.items);
        if spare <= 0 {
            continue;
        }
        let weight = 1.0 / packing(&s, item);
        let per = mc * weight;
        let can = if per > 0.0 { ((s.mobil.max(0) as f64) / per) as i32 } else { spare };
        let take = can.min(spare).min(need);
        if take <= 0 {
            continue;
        }
        s.items.add(item, -(take as i16));
        let n = roundavg(take as f64 * per, rng).clamp(0, s.mobil.max(0) as i32);
        s.mobil -= n as i8;
        let _ = sectors::put(ctx.db, &s).await;
        need -= take;
        got += take;
    }

    // 3. Supply ships in harbor.
    if need > 0 {
        let mut fleet = ships::get_all(ctx.db).await.unwrap_or_default();
        fleet.sort_by_key(|s| d(s.x, s.y));
        for mut sh in fleet {
            if need == 0 {
                break;
            }
            if sh.own != own || sink == Sink::Ship(sh.uid) || !net.near(sh.x, sh.y, x, y) {
                continue;
            }
            if !ShipChr::for_type(sh.ship_type as usize).is_some_and(|c| c.flags.contains(ShipChrFlags::SUPPLY)) {
                continue;
            }
            let Ok(Some(mut harbor)) = sectors::get_at(ctx.db, sh.x, sh.y).await else { continue };
            if harbor.sector_type != SectorType::Harbor || harbor.effic < 2 {
                continue;
            }
            let Some(mc) = net.path_cost(sh.x, sh.y, x, y) else { continue };
            let spare = sh.items.get(item) as i32 - food_min(&sh.items);
            if spare <= 0 {
                continue;
            }
            let per = mc / packing(&harbor, item);
            let can = if per > 0.0 { ((harbor.mobil.max(0) as f64) / per) as i32 } else { spare };
            let take = can.min(spare).min(need);
            if take <= 0 {
                continue;
            }
            sh.items.add(item, -(take as i16));
            let n = roundavg(take as f64 * per, rng).clamp(0, harbor.mobil.max(0) as i32);
            if n > 0 {
                harbor.mobil -= n as i8;
                let _ = sectors::put(ctx.db, &harbor).await;
            }
            let _ = ships::put(ctx.db, &sh).await;
            need -= take;
            got += take;
        }
    }

    // 4. Supply units.
    if need > 0 {
        let mut units = land_units::get_all(ctx.db).await.unwrap_or_default();
        units.sort_by_key(|u| d(u.x, u.y));
        for mut u in units {
            if need == 0 {
                break;
            }
            if u.own != own || sink == Sink::Land(u.uid) || !net.near(u.x, u.y, x, y) {
                continue;
            }
            if !LandChr::for_type(u.land_type as usize).is_some_and(|c| c.flags.contains(LandChrFlags::SUPPLY)) {
                continue;
            }
            if u.ship >= 0 {
                match sectors::get_at(ctx.db, u.x, u.y).await {
                    Ok(Some(h)) if h.sector_type == SectorType::Harbor && h.effic >= 2 => {}
                    _ => continue,
                }
            }
            let min = lnd_minimum(&u, item, ctx);
            let spare = u.items.get(item) as i32 - min;
            if spare <= 0 {
                continue;
            }
            let Some(mc) = net.path_cost(u.x, u.y, x, y) else { continue };
            let can = if mc > 0.0 { ((u.mobil.max(0) as f64) / mc) as i32 } else { spare };
            let take = can.min(spare).min(need);
            if take <= 0 {
                continue;
            }
            u.items.add(item, -(take as i16));
            u.mobil -= roundavg(take as f64 * mc, rng) as i8;
            let _ = land_units::put(ctx.db, &u).await;
            need -= take;
            got += take;
        }
    }
    got
}

/// Top a ship up to `wanted` of `item` (capped by its hold).  Saves the
/// ship.  Returns true if it now has enough.  ref: shp_supply()
pub async fn shp_supply(ctx: &CmdCtx<'_>, ship: &mut Ship, item: Item, wanted: i32, rng: &mut impl Rng) -> bool {
    let cap = ShipChr::for_type(ship.ship_type as usize).map_or(0, |c| c.cargo_cap(item) as i32);
    let wanted = wanted.min(cap);
    let have = ship.items.get(item) as i32;
    if have >= wanted {
        return true;
    }
    let got = supply_commod(ctx, ship.own, ship.x, ship.y, Sink::Ship(ship.uid), item, wanted - have, rng).await;
    if got > 0 {
        ship.items.add(item, got as i16);
        let _ = ships::put(ctx.db, ship).await;
    }
    have + got >= wanted
}

/// Top a land unit up to `wanted` of `item`.  Saves the unit.
/// ref: lnd_supply()
pub async fn lnd_supply(ctx: &CmdCtx<'_>, u: &mut LandUnit, item: Item, wanted: i32, rng: &mut impl Rng) -> bool {
    let cap = LandChr::for_type(u.land_type as usize).map_or(0, |c| c.cargo_cap(item) as i32);
    let wanted = wanted.min(cap);
    let have = u.items.get(item) as i32;
    if have >= wanted {
        return true;
    }
    let got = supply_commod(ctx, u.own, u.x, u.y, Sink::Land(u.uid), item, wanted - have, rng).await;
    if got > 0 {
        u.items.add(item, got as i16);
        let _ = land_units::put(ctx.db, u).await;
    }
    have + got >= wanted
}

/// Give a unit one update's food and one shot's shells.  ref: lnd_supply_all()
pub async fn lnd_supply_all(ctx: &CmdCtx<'_>, u: &mut LandUnit, rng: &mut impl Rng) -> bool {
    let food = lnd_minimum(u, Item::Food, ctx);
    let shells = lnd_minimum(u, Item::Shell, ctx);
    let a = lnd_supply(ctx, u, Item::Food, food, rng).await;
    let b = lnd_supply(ctx, u, Item::Shell, shells, rng).await;
    a && b
}

/// The defending units of a fight, each drawing its supplies first;
/// those that can't get them defend at half strength.
/// ref: get_dlist() llp->supplied = lnd_supply_all()
pub async fn supplied_defenders(
    ctx: &CmdCtx<'_>,
    units: impl Iterator<Item = &LandUnit>,
    rng: &mut impl Rng,
) -> Vec<crate::subs::combat::Fighter> {
    let mut out = Vec::new();
    for u in units {
        let mut u = u.clone();
        let ok = lnd_supply_all(ctx, &mut u, rng).await;
        let mut f = crate::subs::combat::Fighter::new(u, 1.0, 0.0);
        f.supplied = ok;
        out.push(f);
    }
    out
}
