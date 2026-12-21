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
// Ported from: src/lib/commands/nav.c
// Known contributors to the original:
//    Dave Pare, 1986
//    Thomas Ruschak, 1992
//    Ken Stevens, 1995

// "navigate" command — navigate ships along a route.
//
// Usage: navigate SHIP-SPEC ROUTE
//
// SHIP-SPEC: a ship uid ("5"), a uid range ("0-5"), a comma list, "*" for
//   all owned ships, "~" for ships with no fleet assigned, or a single
//   letter naming a fleet (see 'info fleetadd').
// ROUTE: a direction string (e.g. "uujnb") or a destination "X,Y"
//        (player-relative) which triggers pathfinding.
//
// Ships can move through sea, harbor, and naval base sectors.
// Mobility cost per step: 1 mob unit (simplified).
//
// Any planes aboard (see 'info load') travel with the ship — their
// x/y is synced to the ship's final position once the route
// completes, matching the ship itself only persisting once at the
// end rather than per intermediate step.

use empire_db::{bmap, planes, sectors, ships};
use empire_types::coords::Coord;
use empire_types::sector::SectorType;
use empire_types::sector_chr::SectorChr;
use empire_types::ship_chr::{ShipChr, ShipChrFlags};
use crate::subs::geo::{DIROFF, DIRCH, DIR_FIRST, DIR_LAST, x_norm, y_norm, dir_from_char};
use crate::subs::interdict;
use crate::subs::lookout::{look_neighbors, look_ship_contacts};
use crate::subs::pathfind::find_path;
use crate::subs::shpsub::{ship_spec_matches, shp_mobcost, shp_sweep_and_check_mines};
use empire_db::news;
use empire_types::news::NewsVerb;
use rand::SeedableRng;
use super::ctx::CmdCtx;
use super::radar_cmd::{build_coord_map, render_radar_sweep, sweep_bmap};
use super::sector_sel::parse_rel_xy;
use super::sonar_cmd::{is_sonar_eligible, sonar_sweep_one};

/// Sentinels pushed into the direction sequence for non-directional route
/// tokens — inline sensing/status checks that don't move the ship or cost
/// mobility, matching 4.4.1's `unit_move_non_dir()`. All outside the 1-6
/// direction range. 4.4.1 also has `M`/`B` (map/bmap), `i` (list units),
/// `f` (switch flagship), and `d`/`m` (mine drop/sweep) — not ported here:
/// `navigate` moves each matching ship independently rather than as a
/// convoy behind one leader, so there's no flagship/list-the-convoy concept
/// to hook `i`/`f` into, and no mine-laying/sweeping mechanic exists at all
/// yet for `d`/`m` to call. `M`/`B` are just the standalone `map`/`bmap`
/// commands, already reachable outside a navigate route.
const VIEW_MARKER: u8 = 255;
const RADAR_MARKER: u8 = 254;
const LOOK_MARKER: u8 = 253;
const SONAR_MARKER: u8 = 252;

pub async fn run(args: &str, ctx: &CmdCtx<'_>) -> String {
    let parts: Vec<&str> = args.splitn(2, ' ').collect();
    if parts.len() < 2 {
        return "a Usage: navigate SHIP-SPEC ROUTE\n".to_string();
    }
    let ship_spec = parts[0].trim();
    let route_str = parts[1].trim();

    let all_ships = match ships::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a database error: {e}\n"),
    };
    // Read-only snapshot for the inline 'l'/'s' contact scans below, which
    // need to see every ship (including ones already advanced this same
    // command) while `all_ships` itself is consumed by the owned loop.
    let ships_snapshot = all_ships.clone();
    let mut all_sectors = match sectors::get_all(ctx.db).await {
        Ok(v) => v,
        Err(e) => return format!("a database error: {e}\n"),
    };
    let coord_map = build_coord_map(&all_sectors);

    let mut out = String::new();
    let mut processed = 0u32;

    for mut ship in all_ships {
        if ship.own != ctx.cnum && !ctx.is_deity {
            continue;
        }
        if ship.own == 0 {
            continue;
        }
        if !ship_spec_matches(ship_spec, &ship) {
            continue;
        }

        processed += 1;

        // ref: shp_may_nav() in 4.4.1 shpsub.c
        if !crate::update::oilops::has_crew(&ship) {
            out.push_str(&format!("1 Ship {} is crewless\n", ship.uid));
            continue;
        }

        let directions = match build_route(route_str, ship.x, ship.y, ctx).await {
            Ok(d) => d,
            Err(msg) => {
                out.push_str(&format!("1 Ship {}: {}\n", ship.uid, msg));
                continue;
            }
        };

        if directions.is_empty() {
            out.push_str(&format!(
                "1 Ship {} already at {}\n",
                ship.uid,
                ctx.format_xy(ship.x, ship.y),
            ));
            continue;
        }

        // Passive terrain reveal: every ship sweeps from its own position
        // using its type's visual range, mirroring 4.4.1's unit_rad_map_set()
        // (called both before movement and after each step in unit_move()).
        // No radar sector required — see sweep_bmap() in radar_cmd.rs.
        let spy = ShipChr::for_type(ship.ship_type as usize)
            .map(|c| c.vrnge as f64)
            .unwrap_or(0.0);
        let mut bm = bmap::get_bmap(ctx.db, ship.own, ctx.world_x as usize, ctx.world_y as usize)
            .await
            .ok();
        if let Some(b) = bm.as_mut() {
            sweep_bmap(&coord_map, &all_sectors, ship.x, ship.y,
                ship.effic, ship.tech as f64, spy, ship.own,
                ctx.world_x, ctx.world_y, b);
        }

        let mut mob = ship.mobil as f64;
        let mut path_taken: Vec<char> = Vec::new();
        for dir_idx in directions {
            if dir_idx == VIEW_MARKER {
                out.push_str(&view_line(ctx, &ship).await);
                continue;
            }
            if dir_idx == RADAR_MARKER {
                if let Some(b) = bm.as_mut() {
                    // Foreign ships only: our own ships' snapshot positions
                    // go stale as this command moves them.
                    let foreign: Vec<_> = ships_snapshot.iter()
                        .filter(|s| s.own != ctx.cnum).cloned().collect();
                    let seesub = if ShipChr::for_type(ship.ship_type as usize)
                        .is_some_and(|c| c.flags.contains(ShipChrFlags::SONAR))
                    {
                        crate::subs::tech::techfact(1.0, ship.tech as f64)
                    } else { 0.0 };
                    render_radar_sweep(ctx, &all_sectors, &coord_map,
                        ship.x, ship.y, ship.effic, ship.tech as f64, spy,
                        &foreign, seesub, &mut out, b);
                }
                continue;
            }
            if dir_idx == LOOK_MARKER {
                out.push_str(&format!(
                    "1 Lookout from ship {} @ {}\n", ship.uid, ctx.format_xy(ship.x, ship.y)
                ));
                if let Some(b) = bm.as_mut() {
                    for line in look_neighbors(ctx, &all_sectors, &coord_map, ship.x, ship.y, b) {
                        out.push_str(&format!("1 {line}\n"));
                    }
                }
                if let Some(chr) = ShipChr::for_type(ship.ship_type as usize) {
                    for line in look_ship_contacts(ctx, &ships_snapshot, &all_sectors, &coord_map, &ship, chr) {
                        out.push_str(&format!("1 {line}\n"));
                    }
                }
                continue;
            }
            if dir_idx == SONAR_MARKER {
                match ShipChr::for_type(ship.ship_type as usize) {
                    Some(chr) if is_sonar_eligible(&ship, chr, &all_sectors, &coord_map) => {
                        if let Some(b) = bm.as_mut() {
                            sonar_sweep_one(ctx, &ships_snapshot, &all_sectors, &coord_map,
                                &ship, chr, &mut out, b).await;
                        }
                    }
                    _ => out.push_str(&format!(
                        "1 Ship {} can't use sonar here (needs sonar capability and open water)\n",
                        ship.uid
                    )),
                }
                continue;
            }
            if mob <= 0.0 {
                out.push_str(&format!(
                    "1 Ship {} ran out of mobility at {}\n",
                    ship.uid,
                    ctx.format_xy(ship.x, ship.y),
                ));
                break;
            }

            let (ddx, ddy) = DIROFF[dir_idx as usize];
            let nx = x_norm(ship.x + ddx, ctx.world_x);
            let ny = y_norm(ship.y + ddy, ctx.world_y);

            let dest_sect = match sectors::get_at(ctx.db, nx, ny).await {
                Ok(Some(s)) => s,
                Ok(None) => {
                    out.push_str(&format!(
                        "1 Ship {}: sector {} does not exist\n",
                        ship.uid,
                        ctx.format_xy(nx, ny),
                    ));
                    break;
                }
                Err(e) => {
                    out.push_str(&format!("1 Ship {}: db error: {e}\n", ship.uid));
                    break;
                }
            };

            // Ships can navigate sea, harbor, and bridge-span sectors —
            // the latter two gate on efficiency (NAV_02/NAV_60 in 4.4.1).
            match nav_block(dest_sect.sector_type, dest_sect.effic) {
                NavBlock::Impassable => {
                    out.push_str(&format!(
                        "1 Ship {}: {} is not navigable\n",
                        ship.uid,
                        ctx.format_xy(nx, ny),
                    ));
                    break;
                }
                NavBlock::Construction(need) => {
                    out.push_str(&format!(
                        "1 Ship {}: {} is under construction (needs {need}% effic, has {}%)\n",
                        ship.uid,
                        ctx.format_xy(nx, ny),
                        dest_sect.effic,
                    ));
                    break;
                }
                NavBlock::None => {}
            }

            // Each sector costs the ship's own speed-based amount; the
            // last step may take it negative.  ref: shp_nav_one_sector()
            if let Some(mchr) = ShipChr::for_type(ship.ship_type as usize) {
                mob = (mob - shp_mobcost(&ship, mchr)).max(-127.0);
            }
            ship.mobil = mob as i8;
            ship.x = nx;
            ship.y = ny;
            path_taken.push(DIRCH[dir_idx as usize]);

            if let Some(b) = bm.as_mut() {
                sweep_bmap(&coord_map, &all_sectors, ship.x, ship.y,
                    ship.effic, ship.tech as f64, spy, ship.own,
                    ctx.world_x, ctx.world_y, b);
            }

            // Minesweepers sweep, then any ship may hit a mine.  Stops
            // the ship if it hits one.  ref: shp_nav_gauntlet()
            if dest_sect.sector_type == SectorType::Sea && dest_sect.mines > 0 {
                if let (Some(mchr), Some(&si)) =
                    (ShipChr::for_type(ship.ship_type as usize), coord_map.get(&(nx, ny)))
                {
                    let mut rng = rand::rngs::StdRng::from_entropy();
                    let mut mines = dest_sect.mines;
                    let o = shp_sweep_and_check_mines(&mut ship, mchr, &mut mines, &mut rng);
                    let at = ctx.format_xy(nx, ny);
                    for line in &o.log {
                        out.push_str(&format!("1 Ship {} at {at}: {line}\n", ship.uid));
                    }
                    if o.sect_changed {
                        all_sectors[si].mines = mines;
                        let mut fresh = dest_sect.clone();
                        fresh.mines = mines;
                        let _ = sectors::put(ctx.db, &fresh).await;
                    }
                    if o.hit {
                        let _ = news::add_news(ctx.db, ship.own, NewsVerb::HitMine as u8, 0, 1).await;
                        out.push_str(&format!(
                            "1 Ship {} takes {} damage, now {}%\n",
                            ship.uid, o.damage, ship.effic
                        ));
                        if ship.effic <= 0 {
                            out.push_str(&format!("1 Ship {} sinks!\n", ship.uid));
                        }
                        break;
                    }
                }
            }

            // Passive coastal-defense gauntlet: any Hostile fort in range
            // auto-fires (no attack command needed), and any coastwatching
            // nation with a sector in vision range gets a sighting telegram.
            // Mirrors 4.4.1's shp_interdict(), run after every step.
            let outcome = interdict::run(ctx.db, &mut all_sectors, &mut ship, ctx.world_x, ctx.world_y).await;
            if outcome.total_dam > 0 {
                out.push_str(&format!(
                    "1 Incoming fire does {} damage! Ship {} now {}%\n",
                    outcome.total_dam, ship.uid, ship.effic,
                ));
                if outcome.sunk {
                    out.push_str(&format!("1 Ship {} sinks!\n", ship.uid));
                }
                break;
            }
        }

        if let Some(b) = bm.as_ref() {
            let _ = bmap::put_bmap(ctx.db, ship.own, b).await;
        }

        if !path_taken.is_empty() {
            let at_xy = ctx.format_xy(ship.x, ship.y);
            let path_str: String = path_taken.iter().collect();
            out.push_str(&format!(
                "1 Ship {} navigated {}: now at {}\n",
                ship.uid, path_str, at_xy,
            ));

            if let Err(e) = ships::put(ctx.db, &ship).await {
                out.push_str(&format!("1 Ship {}: save error: {e}\n", ship.uid));
            } else {
                // Planes aboard travel with the ship — sync their
                // position to wherever it ended up (only the final
                // position, matching the ship itself only persisting
                // once at the end of the route, not per intermediate step).
                match planes::get_on_ship(ctx.db, ship.uid).await {
                    Ok(aboard) => {
                        for mut plane in aboard {
                            plane.x = ship.x;
                            plane.y = ship.y;
                            if let Err(e) = planes::put(ctx.db, &plane).await {
                                out.push_str(&format!(
                                    "1 Plane #{} (aboard ship {}): save error: {e}\n",
                                    plane.uid, ship.uid
                                ));
                            }
                        }
                    }
                    Err(e) => out.push_str(&format!(
                        "1 Warning: could not load planes aboard ship {}: {e}\n", ship.uid
                    )),
                }
                // Land units aboard (and their planes) sail along too.
                out.push_str(&crate::subs::lndsub::carry_cargo_units(
                    ctx.db, Some(ship.uid), None, ship.x, ship.y,
                ).await);
            }
        }
    }

    if processed == 0 {
        out.push_str("1 No matching ships.\n");
    }
    out.push_str("0 navigate\n");
    out
}

/// Why (if at all) a ship can't enter this sector — mirrors 4.4.1's
/// `shp_check_nav()`/`enum d_navigation` (NAV_NONE/NAV_02/NAV_60): sea is
/// always open, harbor needs ≥2% efficiency, and a bridge span (which is
/// sea underneath, ownership-agnostic — any nation's ships may cross once
/// it's built up) needs ≥60%. Below threshold a ship is stuck in
/// "construction," not permanently blocked.
enum NavBlock {
    None,
    Construction(i8),
    Impassable,
}

fn nav_block(st: SectorType, effic: i8) -> NavBlock {
    match st {
        SectorType::Sea => NavBlock::None,
        SectorType::Harbor => {
            if effic >= 2 { NavBlock::None } else { NavBlock::Construction(2) }
        }
        SectorType::BridgeSpan => {
            if effic >= 60 { NavBlock::None } else { NavBlock::Construction(60) }
        }
        _ => NavBlock::Impassable,
    }
}

/// True if ships can navigate through this sector type at this efficiency.
fn is_navigable(st: SectorType, effic: i8) -> bool {
    matches!(nav_block(st, effic), NavBlock::None)
}

/// Determine if a ship uid matches the spec.
/// Parse the route string into a sequence of direction indices (1–6).
/// If the route looks like "X,Y" coordinates, use pathfinding.
async fn build_route(
    route_str: &str,
    from_x: Coord,
    from_y: Coord,
    ctx: &CmdCtx<'_>,
) -> Result<Vec<u8>, String> {
    if let Some((rx, ry)) = parse_rel_xy(route_str) {
        let dx = ctx.x_abs(rx);
        let dy = ctx.y_abs(ry);

        let all_sects = sectors::get_all(ctx.db)
            .await
            .map_err(|e| format!("db error: {e}"))?;

        use std::collections::HashMap;
        let sect_map: HashMap<(Coord, Coord), (SectorType, i8)> = all_sects
            .iter()
            .map(|s| ((s.x, s.y), (s.sector_type, s.effic)))
            .collect();

        let dirs = find_path(from_x, from_y, dx, dy, ctx.world_x, ctx.world_y, |nx, ny| {
            match sect_map.get(&(nx, ny)) {
                Some(&(st, effic)) => is_navigable(st, effic),
                None => false,
            }
        });

        if dirs.is_empty() && (from_x != dx || from_y != dy) {
            return Err(format!(
                "no navigable path to {}",
                ctx.format_xy(dx, dy),
            ));
        }
        return Ok(dirs);
    }

    let mut dirs = Vec::new();
    for ch in route_str.chars() {
        match dir_from_char(ch) {
            Some(d) if d >= DIR_FIRST && d <= DIR_LAST => dirs.push(d as u8),
            Some(0) => break, // DIR_STOP ('h')
            _ if ch == 'v' => dirs.push(VIEW_MARKER),
            _ if ch == 'r' => dirs.push(RADAR_MARKER),
            _ if ch == 'l' => dirs.push(LOOK_MARKER),
            _ if ch == 's' => dirs.push(SONAR_MARKER),
            _ => return Err(format!("unknown direction character '{ch}'")),
        }
    }
    Ok(dirs)
}

/// Report the ship's current sector: oil content (if it can drill) and
/// fertility (if it can fish), plus efficiency and sector type.
/// Mirrors unit_view() in src/lib/subs/unitsub.c — triggered by 'v' in the
/// route string, doesn't move the ship or cost mobility.
async fn view_line(ctx: &CmdCtx<'_>, ship: &empire_types::ship::Ship) -> String {
    let Ok(Some(sect)) = sectors::get_at(ctx.db, ship.x, ship.y).await else {
        return format!("1 Ship {}: sector vanished\n", ship.uid);
    };
    let mut prefix = String::new();
    if let Some(shpchr) = ShipChr::for_type(ship.ship_type as usize) {
        if shpchr.flags.contains(ShipChrFlags::FISH) {
            prefix.push_str(&format!("[fert:{}] ", sect.fertil));
        }
        if shpchr.flags.contains(ShipChrFlags::PLATFORM) {
            // A platform drills its whole field, so report that.
            use empire_types::ship_chr::{OIL_PLATFORM_RADIUS, OIL_PLATFORM_YIELD};
            let mut n = 0;
            let mut oil: i64 = 0;
            for (x, y) in crate::subs::geo::sectors_within(
                ship.x, ship.y, OIL_PLATFORM_RADIUS, ctx.world_x, ctx.world_y)
            {
                if let Ok(Some(s)) = sectors::get_at(ctx.db, x, y).await {
                    if s.oil > 0 {
                        n += 1;
                        oil += s.oil as i64 * OIL_PLATFORM_YIELD as i64;
                    }
                }
            }
            prefix.push_str(&format!("[oil:{}] [field: {n} sectors, {oil} oil] ", sect.oil));
        } else if shpchr.flags.contains(ShipChrFlags::OIL) {
            prefix.push_str(&format!("[oil:{}] ", sect.oil));
        }
    }
    format!(
        "1 {}Ship {} @ {} {}% {}\n",
        prefix, ship.uid, ctx.format_xy(ship.x, ship.y),
        sect.effic, SectorChr::for_type(sect.sector_type).name,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sea_always_navigable() {
        assert!(matches!(nav_block(SectorType::Sea, 0), NavBlock::None));
        assert!(matches!(nav_block(SectorType::Sea, 100), NavBlock::None));
    }

    #[test]
    fn harbor_needs_2_percent() {
        assert!(matches!(nav_block(SectorType::Harbor, 1), NavBlock::Construction(2)));
        assert!(matches!(nav_block(SectorType::Harbor, 2), NavBlock::None));
        assert!(matches!(nav_block(SectorType::Harbor, 100), NavBlock::None));
    }

    #[test]
    fn bridge_span_needs_60_percent() {
        assert!(matches!(nav_block(SectorType::BridgeSpan, 59), NavBlock::Construction(60)));
        assert!(matches!(nav_block(SectorType::BridgeSpan, 60), NavBlock::None));
        assert!(matches!(nav_block(SectorType::BridgeSpan, 100), NavBlock::None));
    }

    #[test]
    fn bridge_head_and_tower_always_impassable() {
        assert!(matches!(nav_block(SectorType::BridgeHead, 100), NavBlock::Impassable));
        assert!(matches!(nav_block(SectorType::BridgeTower, 100), NavBlock::Impassable));
    }

    #[test]
    fn land_is_impassable() {
        assert!(matches!(nav_block(SectorType::Wilderness, 100), NavBlock::Impassable));
    }
}
