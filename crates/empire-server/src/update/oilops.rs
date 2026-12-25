// Empire - A multi-player, client/server Internet based war game.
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
// Empire 5 addition; no 4.4.1 counterpart.

// Oil ferry: the update phase that runs ships on the ferry mission
// ('mission s <ships> f <harbor> <platform>').
//
// The mission keeps its harbor in the ship's op sector and the oil
// platform's uid in its mission radius.  Each update, after the platform
// has drilled, every ferry ship spends the mobility it has:
//
//   - A tanker (a ship that can carry oil) at the harbor unloads its oil,
//     then heads for the platform.  At the platform it takes on the
//     platform's oil; once it is FULL_PCT full it heads home, otherwise it
//     waits there for the next update's drilling.  A tanker in between
//     heads home if it is that full, out to the platform if not.
//   - Tankers also carry food out to the platform: at the harbor a tanker
//     fills its food hold from what the harbor can spare, and at the
//     platform it hands over all but what its own crew will need.
//   - A ship with no crew (no civilians and no military) doesn't sail;
//     4.4.1's rule for navigate.
//   - Any other ship on the mission is an escort: it follows the lowest-
//     numbered tanker in its fleet serving the same platform, or, with no
//     such tanker, stands guard at the platform.
//
// Ships move as 'navigate' moves them: open sea, own harbors and bridge
// spans, one sector at a time at the ship's own mobility cost, sweeping
// and hitting mines and running the fort gauntlet at each step.  A ship
// that is hit stops for this update.  Oil unloaded at the harbor is
// there for this update's deliveries and distribution.

use std::collections::{BTreeMap, HashMap};

use rand::SeedableRng;

use empire_types::commodity::Item;
use empire_types::coords::{Coord, NatId};
use empire_types::land::LandUnit;
use empire_types::nation::Nation;
use empire_types::plane::Plane;
use empire_types::sector::{Sector, SectorType};
use empire_types::ship::Ship;
use empire_types::ship_chr::{ShipChr, ShipChrFlags};

use crate::subs::geo::{format_xy, x_norm, y_norm, DIROFF};
use crate::subs::interdict;
use crate::subs::pathfind::find_path_costed;
use crate::subs::shpsub::{shp_mobcost, shp_sweep_and_check_mines};
use crate::update::food_needed;
use empire_config::UpdateRates;

/// Mission code for the oil ferry.  Clear of 4.4.1's M_* codes.
pub const MI_FERRY: i16 = 20;

/// A tanker heads home once it is this full (percent of its oil hold),
/// rather than waiting a whole update at the platform for the last few.
pub const FULL_PCT: i32 = 90;

/// Legs a ship may start in one update (out, home, out again...).
const MAX_LEGS: usize = 4;

/// What a ferry ship is: a tanker carries the oil, an escort rides along.
fn is_tanker(chr: &ShipChr) -> bool {
    chr.cargo_cap(Item::Oil) > 0 && !chr.flags.contains(ShipChrFlags::PLATFORM)
}

fn is_full(ship: &Ship, chr: &ShipChr) -> bool {
    let cap = chr.cargo_cap(Item::Oil) as i32;
    cap > 0 && ship.items.get(Item::Oil) as i32 * 100 >= cap * FULL_PCT
}

/// Can a ship of `own` sail into this sector?  Sea; its own harbors, once
/// working (2%); bridge spans at 60%.  ref: navigate's nav_block()
fn navigable(s: &Sector, own: NatId) -> bool {
    match s.sector_type {
        SectorType::Sea => true,
        SectorType::Harbor => s.own == own && s.effic >= 2,
        SectorType::BridgeSpan => s.effic >= 60,
        _ => false,
    }
}

/// Is (x, y) a working harbor of `own`?
fn own_harbor(sectors: &[Sector], coord_map: &HashMap<(Coord, Coord), usize>, x: Coord, y: Coord, own: NatId) -> bool {
    coord_map.get(&(x, y)).is_some_and(|&si| {
        let s = &sectors[si];
        s.sector_type == SectorType::Harbor && s.own == own && s.effic >= 2
    })
}

/// Everything the ferry needs from the update, borrowed in one place.
pub struct FerryWorld<'a> {
    pub db: &'a empire_db::Db,
    pub sectors: &'a mut [Sector],
    pub coord_map: &'a HashMap<(Coord, Coord), usize>,
    pub ships: &'a mut [Ship],
    pub planes: &'a mut [Plane],
    pub land_units: &'a mut [LandUnit],
    pub nations: &'a [Nation],
    pub world_x: i32,
    pub world_y: i32,
    /// ETUs per update and the rates, for what crews eat.
    pub etu: i32,
    pub rates: &'a UpdateRates,
}

/// Updates of food a tanker keeps for its own crew when it hands food
/// to the platform, and a harbor keeps for its own people.
const FOOD_UPDATES_KEPT: f64 = 4.0;

/// Whether a ship has the crew to sail.  ref: shp_may_nav() in shpsub.c
pub fn has_crew(ship: &Ship) -> bool {
    ship.items.get(Item::Civil) > 0 || ship.items.get(Item::Milit) > 0
}

/// Run every ferry ship.  Returns one report line list per nation.
pub async fn run_ferries(w: &mut FerryWorld<'_>) -> BTreeMap<NatId, Vec<String>> {
    let mut report: BTreeMap<NatId, Vec<String>> = BTreeMap::new();

    let mut ferry: Vec<usize> = (0..w.ships.len())
        .filter(|&i| {
            let s = &w.ships[i];
            s.own != 0 && s.mission == MI_FERRY && s.effic > 0
        })
        .collect();
    // Tankers first, so the escorts know where their tanker ended up.
    ferry.sort_by_key(|&i| {
        let s = &w.ships[i];
        let tanker = ShipChr::for_type(s.ship_type as usize).is_some_and(is_tanker);
        (!tanker, s.uid)
    });

    for i in ferry {
        let lines = run_one(w, i).await;
        if !lines.is_empty() {
            report.entry(w.ships[i].own).or_default().extend(lines);
        }
    }
    report
}

/// Where the platform a ferry ship serves is, if it still has it.
fn platform_at(ships: &[Ship], uid: i32, own: NatId) -> Option<(usize, Coord, Coord)> {
    ships.iter().position(|p| {
        p.uid == uid
            && p.own == own
            && p.effic > 0
            && ShipChr::for_type(p.ship_type as usize)
                .is_some_and(|c| c.flags.contains(ShipChrFlags::PLATFORM))
    }).map(|pi| (pi, ships[pi].x, ships[pi].y))
}

async fn run_one(w: &mut FerryWorld<'_>, i: usize) -> Vec<String> {
    let mut lines = Vec::new();
    let Some(chr) = ShipChr::for_type(w.ships[i].ship_type as usize) else { return lines };
    let own = w.ships[i].own;
    let uid = w.ships[i].uid;
    let (hx, hy) = (w.ships[i].opx, w.ships[i].opy);
    let plat_uid = w.ships[i].mission_radius as i32;
    let nations: &[Nation] = w.nations;
    let (wx, wy) = (w.world_x, w.world_y);
    let nat = nations.iter().find(|n| n.cnum == own);
    let xy = move |x: Coord, y: Coord| match nat {
        Some(n) => format_xy(n, x, y, wx, wy),
        None => format!("{x},{y}"),
    };

    let Some((_, px, py)) = platform_at(w.ships, plat_uid, own) else {
        lines.push(format!("{} #{uid}: no platform #{plat_uid} to serve; ferry mission ended", chr.sname));
        w.ships[i].mission = 0;
        return lines;
    };
    let tanker = is_tanker(chr);
    if tanker && !own_harbor(w.sectors, w.coord_map, hx, hy, own) {
        lines.push(format!("{} #{uid}: {} is no longer a working harbor of ours; ferry mission ended",
            chr.sname, xy(hx, hy)));
        w.ships[i].mission = 0;
        return lines;
    }

    if !has_crew(&w.ships[i]) {
        lines.push(format!("{} #{uid} is crewless and can't sail; load civilians or military", chr.sname));
        return lines;
    }

    let mut legs = 0;
    loop {
        let (sx, sy) = (w.ships[i].x, w.ships[i].y);

        // Work done where the ship is, then where it goes next.
        let dest = if tanker {
            if (sx, sy) == (hx, hy) {
                let carried = w.ships[i].items.get(Item::Oil);
                if carried > 0 {
                    let si = w.coord_map[&(hx, hy)];
                    let room = w.sectors[si].item_max() - w.sectors[si].items.get(Item::Oil);
                    let amt = carried.min(room.max(0));
                    if amt > 0 {
                        w.sectors[si].items.add(Item::Oil, amt);
                        w.ships[i].items.set(Item::Oil, carried - amt);
                        lines.push(format!("{} #{uid} unloaded {amt} oil at {}", chr.sname, xy(hx, hy)));
                    }
                    if w.ships[i].items.get(Item::Oil) > 0 {
                        lines.push(format!("{} #{uid}: harbor {} is full; waiting with {} oil",
                            chr.sname, xy(hx, hy), w.ships[i].items.get(Item::Oil)));
                        break;
                    }
                }
                let amt = load_food(w, i, chr);
                if amt > 0 {
                    lines.push(format!("{} #{uid} loaded {amt} food at {}", chr.sname, xy(hx, hy)));
                }
                (px, py)
            } else if (sx, sy) == (px, py) {
                let Some((pi, _, _)) = platform_at(w.ships, plat_uid, own) else { break };
                let cap = chr.cargo_cap(Item::Oil);
                let amt = w.ships[pi].items.get(Item::Oil)
                    .min(cap - w.ships[i].items.get(Item::Oil)).max(0);
                if amt > 0 {
                    let left = w.ships[pi].items.get(Item::Oil) - amt;
                    w.ships[pi].items.set(Item::Oil, left);
                    w.ships[i].items.add(Item::Oil, amt);
                    lines.push(format!("{} #{uid} took on {amt} oil from platform #{plat_uid}", chr.sname));
                }
                let food = give_food(w, i, pi);
                if food > 0 {
                    lines.push(format!("{} #{uid} gave {food} food to platform #{plat_uid}", chr.sname));
                }
                if !is_full(&w.ships[i], chr) {
                    break; // wait for the next update's drilling
                }
                (hx, hy)
            } else if is_full(&w.ships[i], chr) {
                (hx, hy)
            } else {
                (px, py)
            }
        } else {
            escort_target(w.ships, i).unwrap_or((px, py))
        };

        // Work where the ship ends up is always done; only new legs stop.
        if (sx, sy) == dest || legs == MAX_LEGS {
            break;
        }
        legs += 1;
        match sail(w, i, chr, dest).await {
            Sailed::Arrived(steps) => {
                lines.push(format!("{} #{uid} sailed {steps} sector(s) to {}", chr.sname, xy(dest.0, dest.1)));
                if !tanker {
                    break;
                }
            }
            Sailed::Short(steps) => {
                if steps > 0 {
                    lines.push(format!("{} #{uid} sailed {steps} sector(s) toward {}, now at {}",
                        chr.sname, xy(dest.0, dest.1), xy(w.ships[i].x, w.ships[i].y)));
                }
                break;
            }
            Sailed::NoRoute => {
                lines.push(format!("{} #{uid}: no sea route from {} to {}",
                    chr.sname, xy(sx, sy), xy(dest.0, dest.1)));
                break;
            }
            Sailed::Hit(steps, what) => {
                lines.push(format!("{} #{uid} sailed {steps} sector(s) and {what} at {}",
                    chr.sname, xy(w.ships[i].x, w.ships[i].y)));
                break;
            }
        }
    }
    lines
}

/// Fill tanker `i`'s food hold at its harbor, from what the harbor can
/// spare: it keeps its food threshold, and food for its own people.
fn load_food(w: &mut FerryWorld<'_>, i: usize, chr: &ShipChr) -> i16 {
    let si = w.coord_map[&(w.ships[i].x, w.ships[i].y)];
    let s = &w.sectors[si];
    let keep = (s.del[Item::Food as usize].threshold as f64)
        .max((food_needed(&s.items, w.etu, w.rates) * FOOD_UPDATES_KEPT).ceil()) as i16;
    let spare = (s.items.get(Item::Food) - keep).max(0);
    let room = (chr.cargo_cap(Item::Food) - w.ships[i].items.get(Item::Food)).max(0);
    let amt = spare.min(room);
    if amt > 0 {
        w.sectors[si].items.add(Item::Food, -amt);
        w.ships[i].items.add(Item::Food, amt);
    }
    amt
}

/// Tanker `i` hands platform `pi` all the food it doesn't need itself,
/// up to the platform's food capacity.
fn give_food(w: &mut FerryWorld<'_>, i: usize, pi: usize) -> i16 {
    let keep = (food_needed(&w.ships[i].items, w.etu, w.rates) * FOOD_UPDATES_KEPT).ceil() as i16;
    let spare = (w.ships[i].items.get(Item::Food) - keep).max(0);
    let room = ShipChr::for_type(w.ships[pi].ship_type as usize)
        .map_or(0, |c| c.cargo_cap(Item::Food) - w.ships[pi].items.get(Item::Food))
        .max(0);
    let amt = spare.min(room);
    if amt > 0 {
        w.ships[i].items.add(Item::Food, -amt);
        w.ships[pi].items.add(Item::Food, amt);
    }
    amt
}

/// Where an escort goes: the lowest-numbered tanker on the same ferry
/// (same fleet, same platform).  None when it has no such tanker.
fn escort_target(ships: &[Ship], i: usize) -> Option<(Coord, Coord)> {
    let me = &ships[i];
    if me.fleet == ' ' || me.fleet == '\0' {
        return None;
    }
    ships.iter()
        .filter(|t| {
            t.uid != me.uid
                && t.own == me.own
                && t.fleet == me.fleet
                && t.mission == MI_FERRY
                && t.mission_radius == me.mission_radius
                && t.effic > 0
                && ShipChr::for_type(t.ship_type as usize).is_some_and(is_tanker)
        })
        .min_by_key(|t| t.uid)
        .map(|t| (t.x, t.y))
}

enum Sailed {
    Arrived(usize),
    Short(usize),
    NoRoute,
    Hit(usize, String),
}

/// Sail ship `i` toward `dest` while its mobility lasts.
async fn sail(w: &mut FerryWorld<'_>, i: usize, chr: &ShipChr, dest: (Coord, Coord)) -> Sailed {
    let own = w.ships[i].own;
    let (sx, sy) = (w.ships[i].x, w.ships[i].y);
    let cost = shp_mobcost(&w.ships[i], chr);
    let sectors: &[Sector] = w.sectors;
    let coord_map = w.coord_map;
    let path = find_path_costed(sx, sy, dest.0, dest.1, w.world_x, w.world_y, |x, y| {
        let si = *coord_map.get(&(x, y))?;
        navigable(&sectors[si], own).then_some(cost)
    });
    if path.is_empty() {
        return Sailed::NoRoute;
    }

    let mut rng = rand::rngs::StdRng::from_entropy();
    let mut mob = w.ships[i].mobil as f64;
    let mut steps = 0;
    for dir in path {
        if mob <= 0.0 {
            return Sailed::Short(steps);
        }
        let (dx, dy) = DIROFF[dir as usize];
        let nx = x_norm(w.ships[i].x + dx, w.world_x);
        let ny = y_norm(w.ships[i].y + dy, w.world_y);
        // The last step may take mobility negative.  ref: shp_nav_one_sector()
        mob = (mob - cost).max(-127.0);
        w.ships[i].mobil = mob as i8;
        move_ship(w, i, nx, ny);
        steps += 1;

        let si = w.coord_map[&(nx, ny)];
        if w.sectors[si].sector_type == SectorType::Sea && w.sectors[si].mines > 0 {
            let mut mines = w.sectors[si].mines;
            let o = shp_sweep_and_check_mines(&mut w.ships[i], chr, &mut mines, &mut rng);
            w.sectors[si].mines = mines;
            if o.hit {
                let _ = empire_db::news::add_news(w.db, own,
                    empire_types::news::NewsVerb::HitMine as u8, 0, 1).await;
                return Sailed::Hit(steps, format!("hit a mine ({} damage, now {}%)", o.damage, w.ships[i].effic));
            }
        }
        let outcome = interdict::run(w.db, w.sectors, &mut w.ships[i], w.world_x, w.world_y).await;
        if outcome.total_dam > 0 {
            let what = if outcome.sunk {
                "was sunk by fort fire".to_string()
            } else {
                format!("came under fort fire ({} damage, now {}%)", outcome.total_dam, w.ships[i].effic)
            };
            return Sailed::Hit(steps, what);
        }
    }
    if (w.ships[i].x, w.ships[i].y) == dest {
        Sailed::Arrived(steps)
    } else {
        Sailed::Short(steps)
    }
}

/// Move ship `i`, and the planes and land units aboard it, to (x, y).
fn move_ship(w: &mut FerryWorld<'_>, i: usize, x: Coord, y: Coord) {
    let uid = w.ships[i].uid;
    w.ships[i].x = x;
    w.ships[i].y = y;
    for p in w.planes.iter_mut().filter(|p| p.ship == uid) {
        p.x = x;
        p.y = y;
    }
    for l in w.land_units.iter_mut().filter(|l| l.ship == uid) {
        l.x = x;
        l.y = y;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tanker_and_escort_kinds() {
        let tk = ShipChr::for_type(15).unwrap();
        let dd = ShipChr::for_type(17).unwrap();
        let op = ShipChr::for_type(7).unwrap();
        assert!(is_tanker(tk));
        assert!(!is_tanker(dd));
        assert!(!is_tanker(op), "a platform never ferries");
    }

    fn sea(x: Coord, y: Coord, oil: u8) -> Sector {
        use empire_types::sector::DistEntry;
        Sector { seqno: Default::default(),
            uid: 0, own: 0, x, y,
            sector_type: SectorType::Sea, effic: 0, mobil: 0,
            off: false, loyal: 0, terr: [0; 4], dterr: 0,
            dist_x: 0, dist_y: 0, avail: 0, flags: 0, elev: 0,
            work: 100, coastal: false, new_type: SectorType::Sea,
            min: 0, gmin: 0, fertil: 0, oil, uran: 0,
            old_own: 0, che: 0, che_target: 0,
            road: 0, rail: 0, defense: 0,
            items: empire_types::commodity::Inventory::zero(),
            del: [DistEntry::default(); 26],
            mines: 0, pstage: 0, ptime: 0, fallout: 0,
        }
    }

    fn ship(uid: i32, ship_type: i8, x: Coord, y: Coord) -> Ship {
        Ship { seqno: Default::default(),
            uid, own: 1, x, y, ship_type,
            effic: 100, mobil: 127, off: false, tech: 200,
            fleet: ' ', opx: 0, opy: 0, mission: 0, mission_radius: 0,
            items: {
                let mut it = empire_types::commodity::Inventory::zero();
                it.set(Item::Milit, 5);
                it
            },
            pstage: 0, ptime: 0, access: 0,
            name: String::new(),
            orig_x: x, orig_y: y, orig_own: 1,
            retreat_flags: empire_types::ship::RetreatFlags::empty(), retreat_path: String::new(),
        }
    }

    /// A 20x10 ocean with oil `oil` everywhere and our harbor at 0,0.
    fn ocean(oil: u8) -> (Vec<Sector>, HashMap<(Coord, Coord), usize>) {
        let mut v = Vec::new();
        for y in 0..10 {
            for x in 0..20 {
                if (x + y) % 2 == 0 {
                    v.push(sea(x, y, oil));
                }
            }
        }
        let map: HashMap<_, _> = v.iter().enumerate().map(|(i, s)| ((s.x, s.y), i)).collect();
        let h = map[&(0, 0)];
        v[h].sector_type = SectorType::Harbor;
        v[h].own = 1;
        v[h].effic = 100;
        v[h].oil = 0;
        (v, map)
    }

    #[test]
    fn platform_drills_richest_first_and_depletes_by_yield() {
        use crate::update::{platform_drill, platform_field, platform_field_oil};
        let (mut sectors, map) = ocean(10);
        sectors[map[&(10, 4)]].oil = 50;
        let field = platform_field(10, 4, &sectors, &map, 20, 10);
        assert_eq!(sectors[field[0]].oil, 50, "richest sector first");
        let before = platform_field_oil(&sectors, &field);
        // 500 work at 50 oil and p_e 1 = 250 oil, all from the rich sector,
        // which loses 250 / 20 = 12 or 13 points.
        let got = platform_drill(&mut sectors, &field, 500.0, 1.0, 3000);
        assert_eq!(got, 250);
        let left = sectors[map[&(10, 4)]].oil;
        assert!(left == 37 || left == 38, "left {left}");
        assert!(platform_field_oil(&sectors, &field) < before);
    }

    #[test]
    fn platform_drill_spills_over_and_respects_room() {
        use crate::update::{platform_drill, platform_field};
        let (mut sectors, map) = ocean(1);
        let field = platform_field(10, 4, &sectors, &map, 20, 10);
        // A field of 37 sectors at 1 point each: 20 oil apiece at most.
        let got = platform_drill(&mut sectors, &field, 1.0e6, 1.0, 100_000);
        assert_eq!(got, 37 * 20);
        assert!(field.iter().all(|&si| sectors[si].oil == 0));
        let (mut sectors, map) = ocean(80);
        let field = platform_field(10, 4, &sectors, &map, 20, 10);
        assert_eq!(platform_drill(&mut sectors, &field, 1.0e6, 1.0, 900), 900, "tank room caps it");
    }

    #[tokio::test]
    async fn tanker_and_escort_run_the_ferry() {
        let path = std::env::temp_dir().join(format!("oilops-test-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = empire_db::Db::open(&path).await.unwrap();
        let (mut sectors, map) = ocean(0);

        let mut plat = ship(1, 7, 8, 0);
        plat.items.set(Item::Oil, 2500);
        let mut tk = ship(2, 15, 0, 0);
        tk.mission = MI_FERRY;
        tk.mission_radius = 1;
        tk.fleet = 'a';
        let mut dd = ship(3, 17, 0, 0);
        dd.mission = MI_FERRY;
        dd.mission_radius = 1;
        dd.fleet = 'a';
        let mut guard = ship(4, 17, 2, 4);
        guard.mission = MI_FERRY;
        guard.mission_radius = 1;
        let mut ships = vec![plat, tk, dd, guard];
        sectors[map[&(0, 0)]].items.set(Item::Food, 500);
        let rates = UpdateRates::default();

        let report = {
            let mut w = FerryWorld {
                db: &db, sectors: &mut sectors, coord_map: &map, ships: &mut ships,
                planes: &mut [], land_units: &mut [], nations: &[], world_x: 20, world_y: 10,
                etu: 60, rates: &rates,
            };
            run_ferries(&mut w).await
        };
        let _ = std::fs::remove_file(&path);

        let harbor_oil = sectors[map[&(0, 0)]].items.get(Item::Oil);
        let plat_oil = ships[0].items.get(Item::Oil);
        let tk_oil = ships[1].items.get(Item::Oil);
        assert_eq!(harbor_oil, 1980, "two loads home on one update's mobility: {report:?}");
        assert_eq!(harbor_oil + plat_oil + tk_oil, 2500, "no oil made or lost");
        assert_eq!((ships[2].x, ships[2].y), (ships[1].x, ships[1].y), "escort stays with its tanker");
        assert_eq!((ships[3].x, ships[3].y), (8, 0), "a fleetless escort guards the platform");
        assert!(ships[1].mobil < 127);
        // Food: the harbor has no people to keep food for.  The tanker
        // filled up (200) at each of its three harbor stops while the
        // harbor lasted, and twice gave the platform all but the 1 food
        // its crew of 5 needs.
        assert_eq!(ships[0].items.get(Item::Food), 398, "platform fed: {report:?}");
        assert_eq!(ships[1].items.get(Item::Food), 102);
        assert_eq!(sectors[map[&(0, 0)]].items.get(Item::Food), 0);
    }

    #[tokio::test]
    async fn crewless_tanker_stays_put() {
        let path = std::env::temp_dir().join(format!("oilops-crew-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let db = empire_db::Db::open(&path).await.unwrap();
        let (mut sectors, map) = ocean(0);
        let plat = ship(1, 7, 8, 0);
        let mut tk = ship(2, 15, 0, 0);
        tk.items.set(Item::Milit, 0);
        tk.mission = MI_FERRY;
        tk.mission_radius = 1;
        let mut ships = vec![plat, tk];
        let rates = UpdateRates::default();
        let report = {
            let mut w = FerryWorld {
                db: &db, sectors: &mut sectors, coord_map: &map, ships: &mut ships,
                planes: &mut [], land_units: &mut [], nations: &[], world_x: 20, world_y: 10,
                etu: 60, rates: &rates,
            };
            run_ferries(&mut w).await
        };
        let _ = std::fs::remove_file(&path);
        assert_eq!((ships[1].x, ships[1].y), (0, 0));
        assert_eq!(ships[1].mobil, 127);
        assert_eq!(ships[1].mission, MI_FERRY, "the mission waits for a crew");
        assert!(report[&1][0].contains("crewless"), "{report:?}");
    }

    #[test]
    fn full_at_ninety_percent() {
        let tk = ShipChr::for_type(15).unwrap();
        let mut s = Ship { seqno: Default::default(),
            uid: 1, own: 1, x: 0, y: 0, ship_type: 15,
            effic: 100, mobil: 60, off: false, tech: 200,
            fleet: ' ', opx: 0, opy: 0, mission: MI_FERRY, mission_radius: 0,
            items: empire_types::commodity::Inventory::zero(), pstage: 0, ptime: 0, access: 0,
            name: String::new(),
            orig_x: 0, orig_y: 0, orig_own: 1,
            retreat_flags: empire_types::ship::RetreatFlags::empty(), retreat_path: String::new(),
        };
        s.items.set(Item::Oil, 890);
        assert!(!is_full(&s, tk));
        s.items.set(Item::Oil, 891);
        assert!(is_full(&s, tk));
    }
}
